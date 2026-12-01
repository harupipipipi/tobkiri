//! Construct the legacy Full-mode Calculator Grant and provenance in Rust.
//!
//! This module owns serialization and transactional construction. The signed
//! saved-turn ingress must authenticate the prepared Broker invocation and its
//! current binding before it can supply an operation to the Authority owner.

use super::consumed::{ConsumedSelection, records};
use super::{
    AUTHORIZATION_KIND, Database, Document, Funded, OriginalAuthorityError, OriginalAuthorityOwner,
    PREFIX, Result, SELECTION_PREFIX, STAGE, Store, denied, funded_text, is_live, is_revoked, json,
    required_text, schema,
};
use crate::original_authority::lease::numeric_cmp;
use rusqlite::types::Value as SqlValue;
use std::{cell::Cell, collections::BTreeMap};
use tobkiri_canon::{CanonValue, Digest, Variant, encode, parse};
use tobkiri_gate::NativeSetupReservation;

#[path = "original_authority_policy_derived_mint_domains.rs"]
mod domains;
#[path = "original_authority_policy_derived_mint_operation.rs"]
mod operation;
#[path = "original_authority_policy_derived_mint_signed.rs"]
mod signed;
use operation::{
    RouteMatch, apply_markers, check_captured_route, check_operation, check_prepared,
    operation_digest, scope_subset,
};

const INVALID: &str = "invalid retained Calculator operation";
const PARENT_CHANGED: &str = "policy descendant ancestry changed";
const PROVIDER_CHANGED: &str = "derived signed authority binding changed";

type Object = BTreeMap<String, CanonValue>;

/// Coordinates from an independently authenticated, immutable invocation.
pub(in crate::original_authority) struct RetainedCalculator<'a> {
    pub operation_json: &'a [u8],
    pub provider: CalculatorProvider<'a>,
}

pub(in crate::original_authority) enum CalculatorProvider<'a> {
    Signed(&'a crate::OriginalSavedCalculatorAuthority),
    #[cfg(test)]
    Reference(&'a str),
}
impl CalculatorProvider<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Signed(authority) => authority.provider_id(),
            #[cfg(test)]
            Self::Reference(id) => id,
        }
    }

    fn signed(&self) -> Option<&crate::OriginalSavedCalculatorAuthority> {
        match self {
            Self::Signed(authority) => Some(authority),
            #[cfg(test)]
            Self::Reference(_) => None,
        }
    }
}

pub(in crate::original_authority) struct FullCalculatorGrant {
    pub id: String,
    pub revision: i64,
    pub grant_json: Vec<u8>,
    pub scope_json: Vec<u8>,
    pub operation_digest: Digest,
    pub selection_json: Funded<Vec<u8>>,
}

pub(in crate::original_authority) fn settle<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    expected: &super::ExpectedConsumedSelection<'_>,
    retained: RetainedCalculator<'_>,
) -> Result<Funded<FullCalculatorGrant>> {
    let consumed = super::authenticate_consumed_selection(db, expected)?;
    if let Some(authority) = retained.provider.signed() {
        signed::selection(db, expected, authority)?;
    }
    let mint = construct(db, expected.selection_id, &consumed, retained)?;
    super::apply(
        db,
        super::Commit {
            selection_id: expected.selection_id,
            expected_revision: mint.revision,
            selection_json: &mint.selection_json,
            grant_id: &mint.id,
            grant_json: &mint.grant_json,
        },
        &consumed,
    )?;
    Ok(mint)
}

fn construct<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    selection_id: &str,
    consumed: &ConsumedSelection<'_>,
    retained: RetainedCalculator<'_>,
) -> Result<Funded<FullCalculatorGrant>> {
    let store = db.transaction_store()?;
    let initial = scratch_bytes(retained.operation_json.len())?
        .checked_add(64 * 1024)
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
    let capacity = store.op.reserve(STAGE, initial)?;
    let scratch = ParseScratch {
        capacity: &capacity,
        reserved: Cell::new(initial),
    };
    let value = construct_funded(db, store, selection_id, consumed, retained, &scratch)?;
    let bytes = value
        .id
        .capacity()
        .checked_add(value.grant_json.capacity())
        .and_then(|bytes| bytes.checked_add(value.scope_json.capacity()))
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
    resize(&capacity, bytes)?;
    Ok(Funded {
        value,
        _capacity: capacity,
    })
}

fn construct_funded<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    selection_id: &str,
    consumed: &ConsumedSelection<'_>,
    retained: RetainedCalculator<'_>,
    scratch: &ParseScratch<'_>,
) -> Result<FullCalculatorGrant> {
    let (selection, _) = super::read_policy_payload(db, store, selection_id)?;
    let capture = selection
        .get(selection.root, "capture")
        .ok_or_else(|| denied("native policy capture malformed"))?;
    if super::text_at(&selection, capture, &["mode"]).is_none_or(|mode| !mode.is("full")) {
        return Err(denied(
            "native selection does not permit Full Calculator delegation",
        ));
    }
    let origin = selection_id
        .strip_prefix(SELECTION_PREFIX)
        .filter(|value| value.len() == 64 && schema::valid_digest(value))
        .ok_or_else(|| denied(INVALID))?;
    let providers = records::read_record(db, store, "provider_authority", retained.provider.id())?
        .ok_or_else(|| denied(PROVIDER_CHANGED))?;
    let provider = providers.root;
    let mut operation = parse_object(retained.operation_json)?;
    check_operation(&operation)?;
    let initial_digest = operation_digest(&operation)?;
    let id = format!("{PREFIX}{origin}-{}", initial_digest.hex());

    let prepared = get_object(&operation, "prepared_snapshot")?;
    let original = get_object(&operation, "context")?;
    let original_scope = get_object(&operation, "scope")?;
    let parent_id = get_text(original, "parent_lease_id")?;
    let parent = records::read_lease(
        db,
        store,
        parent_id,
        "dispatched",
        "policy descendant parent unavailable",
        PARENT_CHANGED,
    )?;
    let parent_root = parent.root;
    if !is_live(store, &parent, parent_root, "expires_at")? {
        return Err(denied(PARENT_CHANGED));
    }
    let caller = stored_value(store, scratch, &parent, parent_root, "target")?;
    let caller_principal = digest(&caller)?;
    let target = get_value(original, "target")?;
    let target_principal = digest(target)?;

    check_prepared(
        prepared,
        original,
        &caller_principal,
        &target_principal,
        get_text(&operation, "operation_class")?,
    )?;
    let caller_context = get_object(prepared, "context_fingerprint")?;
    domains::caller(db, store, caller_context, &parent, &caller_principal)?;
    domains::target(db, store, original, &providers, &target_principal)?;
    let mut chain = match stored_value(store, scratch, &parent, parent_root, "call_chain")? {
        CanonValue::Arr(values) => values,
        _ => return Err(denied(PARENT_CHANGED)),
    };
    let parent_caller = stored_value(store, scratch, &parent, parent_root, "caller")?;
    chain.push(text(digest(&parent_caller)?.as_str()));
    if get_value(original, "call_chain")? != &CanonValue::Arr(chain) {
        return Err(denied(PARENT_CHANGED));
    }
    let capture_context = selection
        .get(capture, "context")
        .ok_or_else(|| denied("native policy capture malformed"))?;
    for field in [
        "profile_id",
        "activation_id",
        "activation_digest",
        "plan_digest",
        "profile_authority_digest",
        "security_epoch",
        "fencing_token",
    ] {
        let expected = get_value(original, field)?;
        if &stored_value(store, scratch, &parent, parent_root, field)? != expected
            || &stored_value(store, scratch, &selection, capture_context, field)? != expected
        {
            return Err(denied("derived operation activation changed"));
        }
    }
    let provider_scope = stored_value(store, scratch, &providers, provider, "scope")?;
    if &stored_value(store, scratch, &providers, provider, "provider")? != target
        || stored_value(store, scratch, &providers, provider, "execution_domain_id")?
            != *get_value(original, "target_domain_id")?
        || stored_value(store, scratch, &providers, provider, "security_epoch")?
            != *get_value(original, "security_epoch")?
        || stored_value(store, scratch, &providers, provider, "revoked")? != CanonValue::Bool(false)
        || is_revoked(db, "provider_authority", retained.provider.id())?
    {
        return Err(denied(PROVIDER_CHANGED));
    }
    if let Some(authority) = retained.provider.signed() {
        signed::operation(
            store,
            authority,
            signed::Call {
                retained: &operation,
                caller: &caller_principal,
                target: &target_principal,
                parent: &parent,
                provider_scope: &provider_scope,
            },
        )?;
        signed::provider(db, store, authority, &providers)?;
    }
    let capture_workspace = stored_value(store, scratch, &selection, capture, "workspace")?;
    if get_value(&operation, "workspace_root")? != &capture_workspace
        || get_value(prepared, "request_digest")? != get_value(original, "request_digest")?
        || !scope_subset(original_scope, as_object(&provider_scope)?)?
    {
        return Err(denied("derived operation is outside exact captured scope"));
    }
    let caller_lineage = stored_value(
        store,
        scratch,
        &parent,
        parent_root,
        "target_publisher_lineage",
    )?;
    let target_lineage = stored_value(store, scratch, &providers, provider, "publisher_lineage")?;
    check_captured_route(
        store,
        scratch,
        &selection,
        capture,
        &operation,
        RouteMatch {
            caller: &caller_principal,
            target: &target_principal,
            caller_lineage: &caller_lineage,
            ceiling: original_scope,
        },
    )?;
    let now = CanonValue::Float(store.clock());
    let root_expiry = stored_value(store, scratch, &selection, capture, "expires_at")?;
    let provider_from = stored_value(store, scratch, &providers, provider, "valid_from")?;
    let provider_expiry = stored_value(store, scratch, &providers, provider, "expires_at")?;
    if !valid_time(&now) || !valid_time(&root_expiry) || !valid_time(&provider_from) {
        return Err(denied("grant expiry is invalid"));
    }
    let expires_at = match &provider_expiry {
        CanonValue::Null => &root_expiry,
        expiry if valid_time(expiry) && numeric_cmp(expiry, &root_expiry).is_lt() => expiry,
        expiry if valid_time(expiry) => &root_expiry,
        _ => return Err(denied(PROVIDER_CHANGED)),
    };
    if !numeric_cmp(expires_at, &now).is_gt() || numeric_cmp(&provider_from, &now).is_gt() {
        return Err(denied("grant expiry is invalid"));
    }
    let reviewer = stored_value(store, scratch, &selection, capture, "reviewer")?;
    let reviewer_digest = digest(&reviewer)?;

    apply_markers(&mut operation, &id)?;
    let marked_scope = get_object(&operation, "scope")?;
    if !scope_subset(marked_scope, as_object(&provider_scope)?)? {
        return Err(denied("derived operation exceeds current signed ceilings"));
    }
    check_captured_route(
        store,
        scratch,
        &selection,
        capture,
        &operation,
        RouteMatch {
            caller: &caller_principal,
            target: &target_principal,
            caller_lineage: &caller_lineage,
            ceiling: marked_scope,
        },
    )?;
    let operation_digest = operation_digest(&operation)?;
    let context = get_object(&operation, "context")?;
    let grant = make_grant(
        context,
        get_value(&operation, "scope")?,
        &id,
        GrantFacts {
            caller,
            caller_lineage,
            target_lineage,
            now,
            expires_at: expires_at.clone(),
        },
    )?;
    let scope_json = canonical(get_value(&operation, "scope")?)?;
    let grant_json = canonical(&grant)?;
    let grant_digest = Digest::hash(&grant_json);
    let parent_id = get_value(context, "parent_lease_id")?.clone();
    let effect = match get_object(marked_scope, "dimensions")?.get("pending_effect_id") {
        Some(CanonValue::Arr(values)) => match values.as_slice() {
            [CanonValue::Str(_)] => Some(values[0].clone()),
            _ => return Err(denied("policy effect reference is not finite")),
        },
        Some(_) => return Err(denied("policy effect reference is not finite")),
        None => None,
    };
    let root_targets = root_revocations(db, store, consumed, scratch)?;
    let mut entry = object([
        ("authorization_kind", text(AUTHORIZATION_KIND)),
        ("grant_digest", text(grant_digest.as_str())),
        ("operation_capture_digest", text(operation_digest.as_str())),
        ("parent_lease_id", parent_id),
        ("retained_operation", CanonValue::Obj(operation)),
        ("review_evidence_expires_at", CanonValue::Null),
        ("review_evidence_id", CanonValue::Null),
        ("review_evidence_provenance", CanonValue::Null),
        ("review_transport_lease_id", CanonValue::Null),
        ("review_transport_request_digest", CanonValue::Null),
        ("reviewer_boundary_digest", text(reviewer_digest.as_str())),
        ("root_expires_at", root_expiry),
        ("root_native_request", text(consumed.request_id)),
        (
            "root_receipt_digest",
            text(consumed.receipt_digest.as_str()),
        ),
        ("root_receipt_id", text(&consumed.receipt_id)),
        ("root_revocation_targets", root_targets),
        ("state", text("settled")),
    ]);
    if let Some(effect) = effect {
        mutable_object(&mut entry)?.insert("pending_effect_id".into(), effect);
    }
    let entry = canonical(&entry)?;
    let next = json::canonical_insert_map_member(
        &selection,
        "policy_derived_grants",
        &id,
        &entry,
        store.op,
    )?;
    let rows = db.query(
        "SELECT revision FROM host_pending_effects WHERE effect_id=?",
        [selection_id],
    )?;
    let Some([SqlValue::Integer(revision)]) = rows.rows.first().map(Vec::as_slice) else {
        return Err(denied("native selection capture is unavailable"));
    };
    Ok(FullCalculatorGrant {
        id,
        revision: *revision,
        grant_json,
        scope_json,
        operation_digest,
        selection_json: next,
    })
}

struct ParseScratch<'a> {
    capacity: &'a NativeSetupReservation,
    reserved: Cell<usize>,
}
impl ParseScratch<'_> {
    fn include(&self, source_len: usize) -> Result<()> {
        let next = self
            .reserved
            .get()
            .checked_add(scratch_bytes(source_len)?)
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
        resize(self.capacity, next)?;
        self.reserved.set(next);
        Ok(())
    }
}

fn scratch_bytes(source_len: usize) -> Result<usize> {
    // The legacy codec's array slots, BTree entries, key strings and
    // temporary encodings can coexist with multiple copies of the value.
    // Prepay each import plus its copies using the encoded byte count as
    // an upper bound on the number of slots, map entries and key bytes.
    let value = std::mem::size_of::<CanonValue>();
    let map_entry = std::mem::size_of::<(String, CanonValue)>();
    let bytes_per_input = (map_entry + value + 4 * std::mem::size_of::<usize>()) * 4;
    source_len
        .checked_mul(bytes_per_input)
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))
}

pub(in crate::original_authority) fn resize(
    capacity: &NativeSetupReservation,
    bytes: usize,
) -> Result<()> {
    capacity
        .resize(u64::try_from(bytes.max(1)).map_err(|_| OriginalAuthorityError::capacity(STAGE))?)
        .map_err(|_| OriginalAuthorityError::capacity(STAGE))
}

struct GrantFacts {
    caller: CanonValue,
    caller_lineage: CanonValue,
    target_lineage: CanonValue,
    now: CanonValue,
    expires_at: CanonValue,
}

fn make_grant(
    context: &Object,
    scope: &CanonValue,
    id: &str,
    facts: GrantFacts,
) -> Result<CanonValue> {
    Ok(object([
        (
            "activation_id",
            get_value(context, "activation_id")?.clone(),
        ),
        ("approval_id", CanonValue::Null),
        ("caller", facts.caller),
        ("caller_publisher_lineage", facts.caller_lineage),
        ("delegation_allowed", CanonValue::Bool(false)),
        ("expires_at", facts.expires_at),
        ("grant_id", text(id)),
        ("issued_at", facts.now),
        ("lifetime", text("one_shot")),
        ("max_delegation_depth", CanonValue::Int(0)),
        ("max_uses", CanonValue::Int(1)),
        (
            "profile_authority_digest",
            get_value(context, "profile_authority_digest")?.clone(),
        ),
        ("profile_id", get_value(context, "profile_id")?.clone()),
        ("revoked", CanonValue::Bool(false)),
        ("scope", scope.clone()),
        (
            "security_epoch",
            get_value(context, "security_epoch")?.clone(),
        ),
        (
            "session_id",
            get_value(context, "caller_session_id")?.clone(),
        ),
        ("target", get_value(context, "target")?.clone()),
        ("target_publisher_lineage", facts.target_lineage),
        ("workflow_revision_digest", CanonValue::Null),
    ]))
}

fn root_revocations<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    consumed: &ConsumedSelection<'_>,
    scratch: &ParseScratch<'_>,
) -> Result<CanonValue> {
    let (receipt, _) = super::read_policy_payload(db, store, &consumed.receipt_id)?;
    let lease_id = funded_text(
        store,
        required_text(&receipt, receipt.root, "committed_selection_lease")?,
    )?;
    let unavailable = "native policy selection authority unavailable";
    let decision = records::read_record(
        db,
        store,
        "interactive_approval_decision",
        consumed.request_id,
    )?
    .ok_or_else(|| denied(unavailable))?;
    let lease = records::read_lease(db, store, &lease_id, "committed", unavailable, unavailable)?;
    let root = lease.root;
    let caller = stored_value(store, scratch, &lease, root, "caller")?;
    let target = stored_value(store, scratch, &lease, root, "target")?;
    let fields = [
        (
            "grant",
            stored_value(store, scratch, &decision, decision.root, "grant_id")?,
        ),
        ("function_principal", text(digest(&caller)?.as_str())),
        ("function_principal", text(digest(&target)?.as_str())),
        (
            "execution_domain",
            stored_value(store, scratch, &lease, root, "caller_domain_id")?,
        ),
        (
            "execution_domain",
            stored_value(store, scratch, &lease, root, "target_domain_id")?,
        ),
        (
            "pack_artifact",
            get_value(as_object(&caller)?, "parent_artifact_digest")?.clone(),
        ),
        (
            "pack_artifact",
            get_value(as_object(&target)?, "parent_artifact_digest")?.clone(),
        ),
        (
            "profile",
            stored_value(store, scratch, &lease, root, "profile_id")?,
        ),
        (
            "activation",
            stored_value(store, scratch, &lease, root, "activation_id")?,
        ),
        (
            "provider_authority",
            stored_value(store, scratch, &lease, root, "provider_authority_id")?,
        ),
        (
            "host_extension",
            stored_value(store, scratch, &lease, root, "host_extension_id")?,
        ),
        (
            "publisher",
            stored_value(store, scratch, &lease, root, "caller_publisher_lineage")?,
        ),
        (
            "publisher",
            stored_value(store, scratch, &lease, root, "target_publisher_lineage")?,
        ),
    ];
    Ok(CanonValue::Arr(
        fields
            .into_iter()
            .map(|(kind, id)| CanonValue::Arr(vec![text(kind), id]))
            .collect(),
    ))
}

fn stored_value<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    scratch: &ParseScratch<'_>,
    doc: &Document,
    root: usize,
    field: &str,
) -> Result<CanonValue> {
    let node = doc.get(root, field).ok_or_else(|| denied(INVALID))?;
    let bytes = json::canonical_authority_value(doc, node, store.op)?;
    scratch.include(bytes.len())?;
    parse(&bytes, Variant::LegacyFloat).map_err(|_| denied(INVALID))
}

fn parse_object(source: &[u8]) -> Result<Object> {
    let value = parse(source, Variant::LegacyFloat).map_err(|_| denied(INVALID))?;
    if canonical(&value)? != source {
        return Err(denied(INVALID));
    }
    match value {
        CanonValue::Obj(values) => Ok(values),
        _ => Err(denied(INVALID)),
    }
}

fn get_value<'a>(object: &'a Object, key: &str) -> Result<&'a CanonValue> {
    object.get(key).ok_or_else(|| denied(INVALID))
}

fn get_object<'a>(object: &'a Object, key: &str) -> Result<&'a Object> {
    as_object(get_value(object, key)?)
}

fn get_text<'a>(object: &'a Object, key: &str) -> Result<&'a str> {
    match get_value(object, key)? {
        CanonValue::Str(value) => Ok(value),
        _ => Err(denied(INVALID)),
    }
}

fn as_object(value: &CanonValue) -> Result<&Object> {
    match value {
        CanonValue::Obj(fields) => Ok(fields),
        _ => Err(denied(INVALID)),
    }
}

fn mutable_object(value: &mut CanonValue) -> Result<&mut Object> {
    match value {
        CanonValue::Obj(fields) => Ok(fields),
        _ => Err(denied(INVALID)),
    }
}

fn valid_integer(value: &CanonValue) -> bool {
    match value {
        CanonValue::Int(number) => *number >= 0,
        CanonValue::BigInt(number) => !number.starts_with('-'),
        _ => false,
    }
}

fn valid_time(value: &CanonValue) -> bool {
    match value {
        CanonValue::Float(number) => number.is_finite() && *number >= 0.0,
        _ => valid_integer(value),
    }
}

fn object<const N: usize>(fields: [(&str, CanonValue); N]) -> CanonValue {
    CanonValue::Obj(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

fn text(value: &str) -> CanonValue {
    CanonValue::Str(value.to_owned())
}

fn canonical(value: &CanonValue) -> Result<Vec<u8>> {
    encode(value, Variant::LegacyFloat).map_err(|_| denied(INVALID))
}

fn digest(value: &CanonValue) -> Result<Digest> {
    Ok(Digest::hash(&canonical(value)?))
}

//! Authenticate the original committed policy selection in its Authority transaction.

use super::{
    AUTHORIZATION_KIND, Database, Digest, Document, Funded, Node, OriginalAuthorityOwner, Result,
    SELECTION_PREFIX, STAGE, Store, denied, find_policy_payload, funded_text, json, path, schema,
    text_at,
};

#[path = "original_authority_policy_consumed_records.rs"]
pub(super) mod records;
#[path = "original_authority_policy_consumed_sessions.rs"]
mod sessions;

const RECORD_KIND: &str = "action_approval_policy_selection_v1";
const RECEIPT_PREFIX: &str = "action-approval-policy-v1-";
const NATIVE_BOUNDARY: &str = "policy delegation is not covered by actual native boundary";

/// Inputs retained by the trusted caller from the exact prepared selection.
pub(in crate::original_authority) struct ExpectedConsumedSelection<'a> {
    pub selection_id: &'a str,
    pub request_id: &'a str,
    pub request_digest: &'a str,
    pub base_scope_json: &'a [u8],
    pub profile_revision: &'a str,
    pub capture_digest: &'a str,
}

pub(in crate::original_authority) struct ConsumedSelection<'a> {
    pub(super) request_id: &'a str,
    pub(super) receipt_id: Funded<String>,
    pub(super) receipt_digest: Digest,
    capture_digest: Digest,
}

impl ConsumedSelection<'_> {
    pub(in crate::original_authority) fn check_update<S: OriginalAuthorityOwner>(
        &self,
        db: &Database<'_, '_, '_, S>,
        selection: &Document,
        grant_id: &str,
    ) -> Result<()> {
        let (_, digest) = capture_digest(db.transaction_store()?, selection)?;
        let entry = selection
            .get(selection.root, "policy_derived_grants")
            .and_then(|entries| selection.get(entries, grant_id))
            .ok_or_else(|| denied(NATIVE_BOUNDARY))?;
        if digest != self.capture_digest
            || !has_text(selection, selection.root, &["record_kind"], RECORD_KIND)
            || !has_text(selection, entry, &["root_receipt_id"], &self.receipt_id)
            || !has_text(
                selection,
                entry,
                &["root_receipt_digest"],
                self.receipt_digest.as_str(),
            )
            || !has_text(selection, entry, &["root_native_request"], self.request_id)
        {
            return Err(denied(NATIVE_BOUNDARY));
        }
        Ok(())
    }
}

pub(in crate::original_authority) fn authenticate_consumed_selection<
    'a,
    S: OriginalAuthorityOwner,
>(
    db: &Database<'_, '_, '_, S>,
    expected: &ExpectedConsumedSelection<'a>,
) -> Result<ConsumedSelection<'a>> {
    let store = db.transaction_store()?;
    let selection_id = selection_id(store, expected.request_id)?;
    if selection_id.as_str() != expected.selection_id {
        return Err(denied("native policy selection capture unavailable"));
    }
    let (selection, _) = find_policy_payload(db, store, &selection_id)?
        .filter(|(doc, _)| has_text(doc, doc.root, &["record_kind"], RECORD_KIND))
        .ok_or_else(|| denied("native policy selection capture unavailable"))?;
    let (capture, digest) = capture_digest(store, &selection)?;
    let key = text_at(&selection, capture, &["key"])
        .ok_or_else(|| denied("native policy capture malformed"))?;
    let key = funded_text(store, key)?;
    let receipt_id = physical_id(store, RECEIPT_PREFIX, key.as_bytes())?;
    let (receipt, receipt_digest) =
        find_policy_payload(db, store, &receipt_id)?.ok_or_else(|| denied(NATIVE_BOUNDARY))?;
    let receipt_capture = receipt
        .get(receipt.root, "capture")
        .ok_or_else(|| denied(NATIVE_BOUNDARY))?;
    if !has_text(&receipt, receipt.root, &["state"], "committed_selection")
        || digest_value(store, &receipt, receipt_capture)? != digest
        || !has_text(
            &receipt,
            receipt.root,
            &["root_native_request"],
            expected.request_id,
        )
    {
        return Err(denied(NATIVE_BOUNDARY));
    }
    if digest.as_str() != expected.capture_digest {
        return Err(denied("invalid policy selection request"));
    }
    let mode = text_at(&selection, capture, &["mode"]).ok_or_else(|| denied(NATIVE_BOUNDARY))?;
    if text_at(&receipt, receipt.root, &["mode"]) != Some(mode)
        || !has_text(
            &selection,
            capture,
            &["delegation_boundary", "authorization_kind"],
            AUTHORIZATION_KIND,
        )
    {
        return Err(denied(NATIVE_BOUNDARY));
    }
    let permits_delegation = mode.is("full") || mode.is("agent");
    let lease_id = text_at(&receipt, receipt.root, &["committed_selection_lease"])
        .ok_or_else(|| denied("selected policy durable proof is incomplete"))?;
    let lease_id = funded_text(store, lease_id)?;
    drop(receipt);
    drop(selection);

    let request = records::read_record(
        db,
        store,
        "interactive_approval_request",
        expected.request_id,
    )?
    .ok_or_else(|| denied(NATIVE_BOUNDARY))?;
    let scope = request
        .get(request.root, "base_scope")
        .ok_or_else(|| denied(NATIVE_BOUNDARY))?;
    if !has_text(
        &request,
        request.root,
        &["redacted_metadata", "policy_capture_digest"],
        digest.as_str(),
    ) || !has_text(&request, scope, &["capability"], "operation.invoke")
        || !has_only_dimension(
            &request,
            scope,
            "contract",
            "tobkiri.action.host.approval-policy.v1",
        )
        || !has_only_dimension(
            &request,
            scope,
            "operation",
            "host.action_approval_policy.select",
        )
    {
        return Err(denied(NATIVE_BOUNDARY));
    }
    records::check_records(db, store, expected.request_id, &lease_id, &request)?;
    sessions::check_sessions(db, store, &request)?;
    if !has_text(
        &request,
        request.root,
        &["request_digest"],
        expected.request_digest,
    ) || !has_text(
        &request,
        scope,
        &["exact_request_digest"],
        expected.request_digest,
    ) || !has_text(
        &request,
        request.root,
        &["profile_revision"],
        expected.profile_revision,
    ) || json::canonical_authority_value(&request, scope, store.op)?.as_slice()
        != expected.base_scope_json
    {
        return Err(denied("selected policy request binding changed"));
    }
    if !permits_delegation {
        return Err(denied("native selection does not permit delegation"));
    }
    db.validate()?;
    Ok(ConsumedSelection {
        request_id: expected.request_id,
        receipt_id,
        receipt_digest,
        capture_digest: digest,
    })
}

fn selection_id<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    request_id: &str,
) -> Result<Funded<String>> {
    const KEY_PREFIX: &str = "policy-selection-";
    let bytes = KEY_PREFIX
        .len()
        .checked_add(request_id.len())
        .ok_or_else(|| super::OriginalAuthorityError::capacity(STAGE))?;
    let _capacity = store.op.reserve(STAGE, bytes)?;
    let mut key = String::new();
    key.try_reserve_exact(bytes)
        .map_err(|_| super::OriginalAuthorityError::capacity(STAGE))?;
    key.push_str(KEY_PREFIX);
    key.push_str(request_id);
    physical_id(store, SELECTION_PREFIX, key.as_bytes())
}

fn physical_id<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    prefix: &str,
    key: &[u8],
) -> Result<Funded<String>> {
    let digest = Digest::hash(key);
    let bytes = prefix.len() + 64;
    let capacity = store.op.reserve(STAGE, bytes)?;
    let value = format!("{prefix}{}", &digest.as_str()["sha256:".len()..]);
    Ok(Funded {
        value,
        _capacity: capacity,
    })
}

fn capture_digest<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    doc: &Document,
) -> Result<(usize, Digest)> {
    let capture = doc
        .get(doc.root, "capture")
        .filter(|&node| doc.entries(node).is_some())
        .ok_or_else(|| denied("native policy capture malformed"))?;
    Ok((capture, digest_value(store, doc, capture)?))
}

fn digest_value<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    doc: &Document,
    node: usize,
) -> Result<Digest> {
    Ok(Digest::hash(&json::canonical_authority_value(
        doc, node, store.op,
    )?))
}

fn has_text(doc: &Document, root: usize, keys: &[&str], expected: &str) -> bool {
    text_at(doc, root, keys).is_some_and(|text| text.is(expected))
}

fn has_only_dimension(doc: &Document, scope: usize, dimension: &str, expected: &str) -> bool {
    match path(doc, scope, &["dimensions", dimension]) {
        Some(Node::Array(values)) => {
            matches!(values.as_slice(), [only] if doc.string_is(*only, expected))
        }
        _ => false,
    }
}

pub(super) fn principal_field<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    document: &Document,
    field: &str,
) -> Result<Digest> {
    let node = document
        .get(document.root, field)
        .ok_or_else(|| denied("selected policy principal is unavailable"))?;
    principal_digest(store, document, node)
}

pub(super) fn principal_digest<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    document: &Document,
    node: usize,
) -> Result<Digest> {
    const FIELDS: [(&str, fn(&str) -> bool); 5] = [
        ("parent_artifact_digest", schema::valid_digest),
        ("function_implementation_digest", schema::valid_digest),
        ("function_id", schema::valid_id),
        ("contract_revision_digest", schema::valid_digest),
        ("operation_id", schema::valid_id),
    ];
    let invalid = || denied("selected policy principal is unavailable");
    if !document
        .entries(node)
        .is_some_and(|fields| fields.len() == FIELDS.len())
    {
        return Err(invalid());
    }
    for (field, validate) in FIELDS {
        let value = text_at(document, node, &[field]).ok_or_else(invalid)?;
        let value = funded_text(store, value)?;
        if !validate(value.as_str()) {
            return Err(invalid());
        }
    }
    digest_value(store, document, node)
}

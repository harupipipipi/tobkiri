//! Atomic settlement of a native policy-derived Grant.

use super::super::crypto;
use super::super::io::{Database, Store};
use super::super::{
    Funded, OriginalAuthorityError, OriginalAuthorityOwner, OriginalAuthorityStage, Result, json,
    object, schema,
};
use super::consumed::ConsumedSelection;
use super::{
    AUTHORIZATION_KIND, PolicyDerivedEntry, check_policy_derived_guard, denied, funded_text,
    grant_locator, required_text, text_at,
};
use rusqlite::{params, types::Value};
use std::fmt::Write as _;
use tobkiri_canon::{CanonValue, Digest};

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Audit;

/// Host-owned canonical inputs for one pending-effect and Grant settlement.
pub(crate) struct Commit<'a> {
    pub selection_id: &'a str,
    pub expected_revision: i64,
    pub selection_json: &'a [u8],
    pub grant_id: &'a str,
    pub grant_json: &'a [u8],
}

/// Advance the selection CAS, authenticate its signed provenance, and insert
/// the immutable Grant and both audit events into the caller's transaction.
pub(crate) fn apply<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    request: Commit<'_>,
    consumed: &ConsumedSelection<'_>,
) -> Result<()> {
    apply_in_transaction(db, request, |selection, grant_id| {
        consumed.check_update(db, selection, grant_id)
    })
}

#[cfg(test)]
pub(in crate::original_authority) fn apply_store_reference<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    request: Commit<'_>,
) -> Result<()> {
    // Replay the Python Store's own SQL boundary with its already-minted inputs.
    apply_in_transaction(db, request, |_, _| Ok(()))
}

fn apply_in_transaction<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    request: Commit<'_>,
    check_selection: impl FnOnce(&json::Document, &str) -> Result<()>,
) -> Result<()> {
    let store = db.transaction_store()?;
    if request.expected_revision <= 0 {
        return Err(denied("pending effect is unavailable"));
    }
    validate_locator(request.selection_id, request.grant_id)?;

    let selection = json::decode(request.selection_json, store.op)?;
    if selection.entries(selection.root).is_none()
        || !text_at(&selection, selection.root, &["effect_id"])
            .is_some_and(|value| value.is(request.selection_id))
    {
        return Err(denied("pending effect is unavailable"));
    }
    let state_text = text_at(&selection, selection.root, &["state"])
        .ok_or_else(|| denied("pending effect is unavailable"))?;
    let state = funded_text(store, state_text)?;
    let selection_canonical = json::canonical(&selection, None, store.op)?;
    if selection_canonical.as_slice() != request.selection_json {
        return Err(denied("pending effect is unavailable"));
    }
    let selection_digest = Digest::hash(selection_canonical.as_slice());
    drop(selection_canonical);
    check_selection(&selection, request.grant_id)?;
    drop(selection);

    let _revision_binding = store.op.reserve(
        STAGE,
        request
            .selection_id
            .len()
            .checked_add(64)
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    let revision_rows = db.query(
        "SELECT revision FROM host_pending_effects WHERE effect_id=?",
        [request.selection_id],
    )?;
    let revision = match revision_rows.rows.first().and_then(|row| row.first()) {
        Some(Value::Integer(value)) => *value,
        _ => return Err(denied("pending effect is unavailable")),
    };
    if revision != request.expected_revision {
        return Err(denied("pending effect is unavailable"));
    }
    let next_revision = request
        .expected_revision
        .checked_add(1)
        .ok_or_else(|| denied("pending effect is unavailable"))?;
    store.assert_crypto()?;
    let encrypted_selection = store.keys.encrypt(store.op, request.selection_json)?;
    let updated_at = store.clock();
    let _update_binding = store.op.reserve(
        STAGE,
        request
            .selection_id
            .len()
            .checked_add(state.len())
            .and_then(|size| size.checked_add(selection_digest.as_str().len()))
            .and_then(|size| size.checked_add(encrypted_selection.len()))
            .and_then(|size| size.checked_add(256))
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    let updated = db.execute(
        "UPDATE host_pending_effects SET revision=?, state=?, payload_digest=?, encrypted_payload=?, updated_at=? WHERE effect_id=? AND revision=?",
        params![
            next_revision,
            state.value.as_str(),
            selection_digest.as_str(),
            &encrypted_selection.value,
            updated_at,
            request.selection_id,
            request.expected_revision,
        ],
    )?;
    if updated != 1 {
        return Err(denied("pending effect is unavailable"));
    }

    let pending_event_id = random_event_id(store, "pending-effect-update-")?;
    let _pending_payload_capacity = store.op.reserve(STAGE, 1024)?;
    let pending_payload = object([
        (
            "effect_id",
            CanonValue::Str(request.selection_id.to_owned()),
        ),
        ("revision", CanonValue::Int(next_revision)),
        (
            "payload_digest",
            CanonValue::Str(selection_digest.as_str().to_owned()),
        ),
    ]);
    schema::append_audit(
        store,
        db,
        schema::AuditKind::PendingEffect,
        &pending_event_id,
        &state,
        pending_payload,
    )?;
    drop(encrypted_selection);
    drop(revision_rows);
    drop(_revision_binding);
    drop(_update_binding);
    drop(_pending_payload_capacity);
    drop(pending_event_id);
    drop(state);

    let entry = check_policy_derived_guard(db, request.grant_id, true)?
        .ok_or_else(|| denied("policy grant provenance unavailable"))?;
    let grant = json::decode(request.grant_json, store.op)?;
    if grant.entries(grant.root).is_none()
        || !text_at(&grant, grant.root, &["grant_id"])
            .is_some_and(|value| value.is(request.grant_id))
    {
        return Err(denied("policy derived grant digest changed"));
    }
    let grant_canonical = json::canonical(&grant, None, store.op)?;
    if grant_canonical.as_slice() != request.grant_json {
        return Err(denied("policy derived grant digest changed"));
    }
    let grant_digest = Digest::hash(grant_canonical.as_slice());
    let (selection_payload, entry_node) = entry.document();
    let recorded_digest = text_at(selection_payload, entry_node, &["grant_digest"])
        .ok_or_else(|| denied("policy derived grant digest changed"))?;
    let recorded_digest = funded_text(store, recorded_digest)?;
    if !schema::constant_eq(recorded_digest.as_bytes(), grant_digest.as_str().as_bytes()) {
        return Err(denied("policy derived grant digest changed"));
    }
    drop(recorded_digest);
    drop(grant);
    drop(grant_canonical);

    store.assert_crypto()?;
    let encrypted_grant = store.keys.encrypt(store.op, request.grant_json)?;
    let created_at = store.clock();
    let _grant_binding = store.op.reserve(
        STAGE,
        request
            .grant_id
            .len()
            .checked_add(grant_digest.as_str().len())
            .and_then(|size| size.checked_add(encrypted_grant.len()))
            .and_then(|size| size.checked_add(256))
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    db.execute(
        "INSERT INTO authority_records (record_type, record_id, record_digest, encrypted_payload, created_at) VALUES (?, ?, ?, ?, ?)",
        params![
            "grant",
            request.grant_id,
            grant_digest.as_str(),
            &encrypted_grant.value,
            created_at,
        ],
    )?;
    db.execute(
        "INSERT INTO grant_usage(grant_id) VALUES (?)",
        [request.grant_id],
    )?;
    drop(encrypted_grant);
    drop(_grant_binding);

    append_settled_audit(store, db, &entry, request.grant_id, &grant_digest)?;
    Ok(())
}

fn validate_locator(selection_id: &str, grant_id: &str) -> Result<()> {
    let (selection, _) = grant_locator(grant_id)?;
    if selection_id.strip_prefix(super::SELECTION_PREFIX) != Some(selection) {
        return Err(denied("pending effect is unavailable"));
    }
    Ok(())
}

fn random_event_id<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    prefix: &'static str,
) -> Result<Funded<String>> {
    let capacity = store.op.reserve(STAGE, prefix.len() + 32)?;
    let mut random = [0_u8; 16];
    crypto::random(&mut random, STAGE)?;
    let mut id = String::new();
    id.try_reserve_exact(prefix.len() + 32)
        .map_err(|_| OriginalAuthorityError::capacity(STAGE))?;
    id.push_str(prefix);
    for byte in random {
        write!(&mut id, "{byte:02x}").expect("writing into a reserved String");
    }
    Ok(Funded {
        value: id,
        _capacity: capacity,
    })
}

fn append_settled_audit<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    db: &Database<'_, '_, '_, S>,
    entry: &PolicyDerivedEntry,
    grant_id: &str,
    grant_digest: &Digest,
) -> Result<()> {
    let (document, node) = entry.document();
    let mut authorization_kind =
        funded_text(store, required_text(document, node, "authorization_kind")?)?;
    if authorization_kind.as_str() != AUTHORIZATION_KIND {
        return Err(denied("policy grant provenance unavailable"));
    }
    let mut root_request =
        funded_text(store, required_text(document, node, "root_native_request")?)?;
    let mut operation_capture = funded_text(
        store,
        required_text(document, node, "operation_capture_digest")?,
    )?;
    let evidence_node = document
        .get(node, "review_evidence_id")
        .ok_or_else(|| denied("policy grant provenance unavailable"))?;
    let mut review_evidence = match document.node(evidence_node) {
        json::Node::Scalar(CanonValue::Null) => None,
        json::Node::String(text) => Some(funded_text(store, text)?),
        _ => return Err(denied("policy grant provenance unavailable")),
    };
    let event_id = random_event_id(store, "policy-derived-")?;
    let _payload_capacity = store.op.reserve(STAGE, 2048)?;
    let review_value = review_evidence
        .as_mut()
        .map(|value| CanonValue::Str(std::mem::take(&mut value.value)))
        .unwrap_or(CanonValue::Null);
    let payload = object([
        (
            "authorization_kind",
            CanonValue::Str(std::mem::take(&mut authorization_kind.value)),
        ),
        ("grant_id", CanonValue::Str(grant_id.to_owned())),
        (
            "grant_digest",
            CanonValue::Str(grant_digest.as_str().to_owned()),
        ),
        (
            "root_native_request",
            CanonValue::Str(std::mem::take(&mut root_request.value)),
        ),
        (
            "operation_capture_digest",
            CanonValue::Str(std::mem::take(&mut operation_capture.value)),
        ),
        ("review_evidence_id", review_value),
    ]);
    schema::append_audit(
        store,
        db,
        schema::AuditKind::PolicyDerivedAuthority,
        &event_id,
        "settled",
        payload,
    )
}

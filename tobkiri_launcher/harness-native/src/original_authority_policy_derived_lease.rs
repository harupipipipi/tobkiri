//! Authenticated parent and reviewer leases for policy-derived grant checks.

use super::super::{
    OriginalAuthorityError, OriginalAuthorityOwner, OriginalAuthorityStage, Result,
    io::{Database, Store},
    json::{self, Document, Text},
};
use super::{
    authenticated_payload, denied, funded_text, is_live, is_revoked, optional_text_at,
    required_text, text_at,
};
use rusqlite::types::Value;
use tobkiri_canon::Digest;

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Audit;

/// Check any retained parent and reviewer leases from the caller's transaction.
pub(super) fn check_leases<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    document: &Document,
    entry: usize,
) -> Result<()> {
    if let Some(parent_id) = optional_text_at(document, entry, "parent_lease_id")? {
        let parent_id = funded_text(store, parent_id)?;
        check_lease(
            db,
            store,
            parent_id.as_str(),
            LeaseKind::Parent,
            document,
            entry,
        )?;
    }
    if let Some(reviewer_id) = optional_text_at(document, entry, "review_transport_lease_id")? {
        let reviewer_id = funded_text(store, reviewer_id)?;
        let request_digest = required_text(document, entry, "review_transport_request_digest")?;
        check_lease(
            db,
            store,
            reviewer_id.as_str(),
            LeaseKind::Reviewer { request_digest },
            document,
            entry,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum LeaseKind<'a> {
    Parent,
    Reviewer { request_digest: &'a Text },
}

fn check_lease<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    row_id: &str,
    kind: LeaseKind<'_>,
    entry_document: &Document,
    entry: usize,
) -> Result<()> {
    let (expected_state, unavailable, authentication_failure, expired_failure, revoked) = match kind
    {
        LeaseKind::Parent => (
            "dispatched",
            "policy parent no longer dispatched",
            "policy parent authentication failed",
            "policy parent expired",
            "policy parent revoked in transaction",
        ),
        LeaseKind::Reviewer { .. } => (
            "committed",
            "review transport is not committed",
            "review transport authentication failed",
            "review transport or evidence expired in transaction",
            "review transport authority revoked in transaction",
        ),
    };
    let rows = db.query(
        "SELECT state,lease_digest,encrypted_payload FROM invocation_leases WHERE lease_id=?",
        [row_id],
    )?;
    let row = rows.rows.first().ok_or_else(|| denied(unavailable))?;
    let [
        Value::Text(state),
        Value::Text(stored_digest),
        Value::Blob(encrypted),
    ] = row.as_slice()
    else {
        return Err(OriginalAuthorityError::new(
            STAGE,
            authentication_failure,
            None,
        ));
    };
    if state != expected_state {
        return Err(denied(unavailable));
    }
    let lease = authenticated_payload(store, encrypted, stored_digest, authentication_failure)?;
    drop(rows);
    if !text_at(&lease, lease.root, &["lease_id"]).is_some_and(|value| value.is(row_id)) {
        return Err(OriginalAuthorityError::new(
            STAGE,
            authentication_failure,
            None,
        ));
    }
    if !is_live(store, &lease, lease.root, "expires_at")? {
        return Err(denied(expired_failure));
    }
    if matches!(kind, LeaseKind::Reviewer { .. })
        && !is_live(store, entry_document, entry, "review_evidence_expires_at")?
    {
        return Err(denied(expired_failure));
    }

    if let LeaseKind::Reviewer { request_digest } = kind
        && text_at(&lease, lease.root, &["request_digest"]) != Some(request_digest)
    {
        return Err(denied("review transport exact digest changed"));
    }

    let reject_revoked = |kind: &str, id: &str| {
        if is_revoked(db, kind, id)? {
            return Err(denied(revoked));
        }
        Ok(())
    };
    for (kind, field) in [
        ("grant", "grant_id"),
        ("provider_authority", "provider_authority_id"),
        ("host_extension", "host_extension_id"),
    ] {
        let id = funded_text(store, required_text(&lease, lease.root, field)?)?;
        reject_revoked(kind, id.as_str())?;
    }
    for field in ["caller", "target"] {
        let node = lease
            .get(lease.root, field)
            .ok_or_else(|| denied(authentication_failure))?;
        let bytes = json::canonical_authority_value(&lease, node, store.op)?;
        let digest = Digest::hash(&bytes);
        reject_revoked("function_principal", digest.as_str())?;
    }
    for field in ["caller_domain_id", "target_domain_id"] {
        let id = funded_text(store, required_text(&lease, lease.root, field)?)?;
        reject_revoked("execution_domain", id.as_str())?;
    }
    Ok(())
}

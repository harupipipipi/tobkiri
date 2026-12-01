//! Authenticated durable request, decision, Grant and Lease checks.

use super::super::{
    Database, Digest, Document, Funded, OriginalAuthorityError, OriginalAuthorityOwner,
    OriginalAuthorityStage, Result, Store, json,
};
use super::super::{authenticated_payload, is_live, is_revoked, same_security_epoch};
use super::{denied, funded_text, path, text_at};
use rusqlite::{params, types::Value};
use tobkiri_canon::CanonValue;

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Audit;

/// Read one encrypted Authority record and authenticate its canonical digest.
pub(in super::super) fn read_record<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    record_type: &str,
    record_id: &str,
) -> Result<Option<Funded<Document>>> {
    let _binding = store.op.reserve(
        STAGE,
        record_type
            .len()
            .checked_add(record_id.len())
            .and_then(|size| size.checked_add(128))
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    let rows = db.query(
        "SELECT record_digest,encrypted_payload FROM authority_records WHERE record_type=? AND record_id=?",
        params![record_type, record_id],
    )?;
    let Some(row) = rows.rows.first() else {
        return Ok(None);
    };
    let [Value::Text(stored_digest), Value::Blob(encrypted)] = row.as_slice() else {
        return Err(store_error("authority record authentication failed"));
    };
    let document = authenticated_payload(
        store,
        encrypted,
        stored_digest,
        "authority record digest mismatch",
    )?;
    if !matches_row_identity(&document, record_type, record_id) {
        return Err(store_error("authority record digest mismatch"));
    }
    Ok(Some(document))
}

/// Authenticate consumed approval records before the caller checks sessions
/// and binds the prepared command to the retained request snapshot.
pub(super) fn check_records<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    request_id: &str,
    lease_id: &str,
    request: &Document,
) -> Result<()> {
    if !text_at(request, request.root, &["request_id"]).is_some_and(|value| value.is(request_id)) {
        return Err(denied("selected policy native proof is invalid or expired"));
    }
    let request_digest = Digest::hash(&json::canonical(request, None, store.op)?);
    let decision = read_record(db, store, "interactive_approval_decision", request_id)?
        .ok_or_else(|| denied("selected policy native proof is invalid or expired"))?;
    if !text_at(&decision, decision.root, &["decision"]).is_some_and(|value| value.is("approved"))
        || !text_at(&decision, decision.root, &["ui_operator_digest"])
            .is_some_and(|value| !value.0.is_empty())
        || !has_text(
            &decision,
            "request_snapshot_digest",
            request_digest.as_str(),
        )
        || !same_field(
            store,
            &decision,
            "security_epoch",
            request,
            "security_epoch",
        )?
        || !is_live(store, request, request.root, "expires_at")?
        || !same_security_epoch(db, path(request, request.root, &["security_epoch"]))?
    {
        return Err(denied("selected policy native proof is invalid or expired"));
    }
    let approval_id = required_record_id(store, &decision, "approval_id")?
        .ok_or_else(|| denied("selected policy durable proof is incomplete"))?;
    let grant_id = required_record_id(store, &decision, "grant_id")?
        .ok_or_else(|| denied("selected policy durable proof is incomplete"))?;
    let approval = read_record(db, store, "approval", approval_id.as_str())?
        .ok_or_else(|| denied("selected policy durable proof is incomplete"))?;
    let grant = read_record(db, store, "grant", grant_id.as_str())?
        .ok_or_else(|| denied("selected policy durable proof is incomplete"))?;
    let lease = read_lease(
        db,
        store,
        lease_id,
        "committed",
        "selected policy durable proof is incomplete",
        "selected policy execution proof is invalid",
    )?;

    if !has_text(&lease, "request_id", request_id)
        || !has_text(&lease, "grant_id", grant_id.as_str())
        || !same_fields(
            store,
            &lease,
            request,
            &[
                ("request_digest", "request_digest"),
                ("authorized_scope", "base_scope"),
                ("caller", "caller"),
                ("target", "target"),
                ("caller_domain_id", "caller_domain_id"),
                ("caller_boot_epoch", "caller_boot_epoch"),
                ("target_domain_id", "target_domain_id"),
                ("target_boot_epoch", "target_boot_epoch"),
            ],
        )?
        || !grant_matches_request(store, &grant, request, approval_id.as_str())?
        || !approval_matches_request(
            store,
            &approval,
            &decision,
            request,
            request_digest.as_str(),
        )?
    {
        return Err(denied("selected policy execution proof is invalid"));
    }

    let (reserved, committed) = grant_usage(db, store, grant_id.as_str())?;
    if reserved != 0 || committed != 1 {
        return Err(denied("selected policy execution proof is invalid"));
    }

    if !same_fields(
        store,
        &lease,
        request,
        &[
            ("profile_id", "profile_id"),
            ("activation_id", "activation_id"),
            ("activation_digest", "activation_digest"),
            ("plan_digest", "plan_digest"),
            ("profile_authority_digest", "profile_authority_digest"),
            ("fencing_token", "fencing_token"),
            ("security_epoch", "security_epoch"),
        ],
    )? {
        return Err(denied("selected policy lease capture changed"));
    }

    let caller_principal = super::principal_field(store, request, "caller")?;
    let target_principal = super::principal_field(store, request, "target")?;
    let profile_id = required_funded_text(store, request, "profile_id")?;
    let activation_id = required_funded_text(store, request, "activation_id")?;
    let provider_authority_id = required_funded_text(store, &lease, "provider_authority_id")?;
    let host_extension_id = required_funded_text(store, &lease, "host_extension_id")?;
    for (kind, identifier) in [
        ("grant", grant_id.as_str()),
        ("profile", profile_id.as_str()),
        ("activation", activation_id.as_str()),
        ("function_principal", caller_principal.as_str()),
        ("function_principal", target_principal.as_str()),
        ("provider_authority", provider_authority_id.as_str()),
        ("host_extension", host_extension_id.as_str()),
    ] {
        if is_revoked(db, kind, identifier)? {
            return Err(denied("selected policy authority was revoked"));
        }
    }
    Ok(())
}

pub(in super::super) fn read_lease<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    lease_id: &str,
    expected_state: &str,
    missing: &'static str,
    changed: &'static str,
) -> Result<Funded<Document>> {
    let _binding = store.op.reserve(
        STAGE,
        lease_id
            .len()
            .checked_add(64)
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    let rows = db.query(
        "SELECT state,lease_digest,encrypted_payload FROM invocation_leases WHERE lease_id=?",
        [lease_id],
    )?;
    let row = rows.rows.first().ok_or_else(|| denied(missing))?;
    let [
        Value::Text(state),
        Value::Text(stored_digest),
        Value::Blob(encrypted),
    ] = row.as_slice()
    else {
        return Err(store_error("InvocationLease digest mismatch"));
    };
    let lease = authenticated_payload(
        store,
        encrypted,
        stored_digest,
        "InvocationLease digest mismatch",
    )?;
    if !has_text(&lease, "lease_id", lease_id) {
        return Err(store_error("InvocationLease digest mismatch"));
    }
    if state != expected_state {
        return Err(denied(changed));
    }
    Ok(lease)
}

fn grant_matches_request<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    grant: &Document,
    request: &Document,
    approval_id: &str,
) -> Result<bool> {
    let expiry_matches = same_numeric_field(store, grant, "expires_at", request, "expires_at")?;
    Ok(has_text(grant, "approval_id", approval_id)
        && same_fields(
            store,
            grant,
            request,
            &[
                ("scope", "base_scope"),
                ("caller", "caller"),
                ("target", "target"),
                ("profile_id", "profile_id"),
                ("activation_id", "activation_id"),
                ("profile_authority_digest", "profile_authority_digest"),
                ("security_epoch", "security_epoch"),
                ("session_id", "caller_session_id"),
            ],
        )?
        && has_text(grant, "lifetime", "one_shot")
        && has_int(grant, "max_uses", 1)
        && expiry_matches
        && !bool_at(grant, "revoked").unwrap_or(true))
}

fn approval_matches_request<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    approval: &Document,
    decision: &Document,
    request: &Document,
    request_digest: &str,
) -> Result<bool> {
    let effect_bundle_digest = request
        .get(request.root, "base_scope")
        .map(|scope| super::digest_value(store, request, scope))
        .transpose()?;
    Ok(has_text(approval, "snapshot_digest", request_digest)
        && same_field(store, approval, "actor_id", decision, "actor_id")?
        && has_text(approval, "decision", "approved")
        && same_numeric_field(store, approval, "decided_at", decision, "decided_at")?
        && effect_bundle_digest.is_some_and(|digest| {
            text_at(approval, approval.root, &["effect_bundle_digest"])
                .is_some_and(|value| value.is(digest.as_str()))
        })
        && same_fields(
            store,
            approval,
            request,
            &[
                ("caller", "caller"),
                ("target", "target"),
                ("profile_id", "profile_id"),
                ("security_epoch", "security_epoch"),
            ],
        )?)
}

fn grant_usage<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    grant_id: &str,
) -> Result<(i64, i64)> {
    let _binding = store.op.reserve(
        STAGE,
        grant_id
            .len()
            .checked_add(32)
            .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?,
    )?;
    let rows = db.query(
        "SELECT reserved_uses,committed_uses FROM grant_usage WHERE grant_id=?",
        [grant_id],
    )?;
    let row = rows
        .rows
        .first()
        .ok_or_else(|| store_error("Grant usage is unavailable"))?;
    match row.as_slice() {
        [Value::Integer(reserved), Value::Integer(committed)] => Ok((*reserved, *committed)),
        _ => Err(store_error("Grant usage is unavailable")),
    }
}

fn required_record_id<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    document: &Document,
    key: &str,
) -> Result<Option<Funded<String>>> {
    let Some(text) = text_at(document, document.root, &[key]) else {
        return Ok(None);
    };
    if text.0.is_empty() {
        return Ok(None);
    }
    funded_text(store, text).map(Some)
}

fn required_funded_text<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    document: &Document,
    key: &str,
) -> Result<Funded<String>> {
    let text = text_at(document, document.root, &[key])
        .ok_or_else(|| denied("selected policy execution proof is invalid"))?;
    funded_text(store, text)
}

fn same_fields<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    left: &Document,
    right: &Document,
    fields: &[(&str, &str)],
) -> Result<bool> {
    for (left_key, right_key) in fields {
        if !same_field(store, left, left_key, right, right_key)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_field<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    left: &Document,
    left_key: &str,
    right: &Document,
    right_key: &str,
) -> Result<bool> {
    let (Some(left_node), Some(right_node)) = (
        left.get(left.root, left_key),
        right.get(right.root, right_key),
    ) else {
        return Ok(false);
    };
    let left = json::canonical_authority_value(left, left_node, store.op)?;
    let right = json::canonical_authority_value(right, right_node, store.op)?;
    Ok(left.as_slice() == right.as_slice())
}

fn same_numeric_field<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    left: &Document,
    left_key: &str,
    right: &Document,
    right_key: &str,
) -> Result<bool> {
    fn number<'a>(doc: &'a Document, key: &str) -> Option<(&'a CanonValue, usize)> {
        let json::Node::Scalar(value) = path(doc, doc.root, &[key])? else {
            return None;
        };
        let scratch_bytes = match value {
            CanonValue::Int(number) if *number >= 0 => 20,
            CanonValue::BigInt(digits) if !digits.starts_with('-') => digits.len(),
            CanonValue::Float(number) if number.is_finite() && *number >= 0.0 => 310,
            _ => return None,
        };
        Some((value, scratch_bytes))
    }
    let (Some((left, left_bytes)), Some((right, right_bytes))) =
        (number(left, left_key), number(right, right_key))
    else {
        return Ok(false);
    };
    // The shared comparator can format both numeric operands as decimal strings.
    let scratch = left_bytes
        .checked_add(right_bytes)
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
    let _scratch = store.op.reserve(STAGE, scratch)?;
    Ok(super::super::super::lease::numeric_cmp(left, right).is_eq())
}

fn has_text(document: &Document, key: &str, expected: &str) -> bool {
    text_at(document, document.root, &[key]).is_some_and(|value| value.is(expected))
}

fn has_int(document: &Document, key: &str, expected: i64) -> bool {
    matches!(
        path(document, document.root, &[key]),
        Some(json::Node::Scalar(CanonValue::Int(value))) if *value == expected
    )
}

fn bool_at(document: &Document, key: &str) -> Option<bool> {
    match path(document, document.root, &[key])? {
        json::Node::Scalar(CanonValue::Bool(value)) => Some(*value),
        _ => None,
    }
}

fn matches_row_identity(document: &Document, record_type: &str, record_id: &str) -> bool {
    if record_type == "interactive_approval_decision" {
        return text_at(document, document.root, &["request_id"])
            .is_some_and(|value| value.is(record_id))
            && text_at(document, document.root, &["decision_id"])
                .is_some_and(|value| value.is(record_id));
    }
    let key = match record_type {
        "interactive_approval_request" => "request_id",
        "approval" => "approval_id",
        "grant" => "grant_id",
        "execution_domain" => "domain_id",
        "provider_authority" => "record_id",
        "host_extension_trust" => "trust_id",
        _ => return false,
    };
    text_at(document, document.root, &[key]).is_some_and(|value| value.is(record_id))
}

fn store_error(message: &'static str) -> OriginalAuthorityError {
    OriginalAuthorityError::new(STAGE, message, None)
}

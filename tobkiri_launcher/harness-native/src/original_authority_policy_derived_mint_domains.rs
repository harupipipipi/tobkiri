//! Reauthenticate both domains against the exact retained Calculator call.

use super::super::{consumed::principal_digest, path, text_at};
use super::{
    Database, Digest, Document, Object, OriginalAuthorityOwner, PROVIDER_CHANGED, Result, Store,
    denied, get_text, get_value, json, records,
};
use rusqlite::types::Value as SqlValue;
use tobkiri_canon::CanonValue;

pub(super) fn caller<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    fingerprint: &Object,
    parent: &Document,
    principal: &Digest,
) -> Result<()> {
    const CHANGED: &str = "derived operation caller changed";
    let domain_id = get_text(fingerprint, "caller_domain_id")?;
    let boot = get_value(fingerprint, "caller_boot_epoch")?;
    if !same_value(
        parent,
        "target_domain_id",
        get_value(fingerprint, "caller_domain_id")?,
    ) || !same_value(parent, "target_boot_epoch", boot)
    {
        return Err(denied(CHANGED));
    }
    let rows = db.query(
        "SELECT domain_id,boot_epoch,channel_digest,principal_id,active FROM execution_sessions WHERE session_id=?",
        [get_text(fingerprint, "caller_session_id")?],
    )?;
    let Some(
        [
            SqlValue::Text(session_domain),
            SqlValue::Integer(session_boot),
            SqlValue::Text(channel),
            SqlValue::Text(session_principal),
            SqlValue::Integer(1),
        ],
    ) = rows.rows.first().map(Vec::as_slice)
    else {
        return Err(denied(CHANGED));
    };
    if session_domain != domain_id
        || boot != &CanonValue::Int(*session_boot)
        || session_principal != principal.as_str()
    {
        return Err(denied(CHANGED));
    }
    let domain = records::read_record(db, store, "execution_domain", domain_id)?
        .ok_or_else(|| denied(CHANGED))?;
    if !text_at(&domain, domain.root, &["authenticated_channel_digest"])
        .is_some_and(|value| value.is(channel))
        || !is_current(store, &domain, fingerprint, boot, principal)?
    {
        return Err(denied(CHANGED));
    }
    Ok(())
}

pub(super) fn target<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    context: &Object,
    provider: &Document,
    principal: &Digest,
) -> Result<()> {
    const STALE: &str = "target execution-domain binding is stale";
    let domain_id = get_text(context, "target_domain_id")?;
    let boot = get_value(context, "target_boot_epoch")?;
    let domain = records::read_record(db, store, "execution_domain", domain_id)?
        .ok_or_else(|| denied(STALE))?;
    if !is_current(store, &domain, context, boot, principal)? {
        return Err(denied(STALE));
    }
    let identity = Digest::hash(&json::canonical(&domain, None, store.op)?);
    if !text_at(
        provider,
        provider.root,
        &["execution_domain_identity_digest"],
    )
    .is_some_and(|value| value.is(identity.as_str()))
    {
        return Err(denied(PROVIDER_CHANGED));
    }
    Ok(())
}

fn is_current<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    domain: &Document,
    context: &Object,
    boot: &CanonValue,
    principal: &Digest,
) -> Result<bool> {
    if !text_at(domain, domain.root, &["state"]).is_some_and(|value| value.is("active"))
        || !same_value(domain, "boot_epoch", boot)
    {
        return Ok(false);
    }
    for field in [
        "profile_id",
        "activation_id",
        "security_epoch",
        "fencing_token",
    ] {
        if !same_value(domain, field, get_value(context, field)?) {
            return Ok(false);
        }
    }
    let Some(json::Node::Array(principals)) = path(domain, domain.root, &["principals"]) else {
        return Ok(false);
    };
    for &node in principals {
        if principal_digest(store, domain, node)? == *principal {
            return Ok(true);
        }
    }
    Ok(false)
}

fn same_value(doc: &Document, field: &str, expected: &CanonValue) -> bool {
    match (path(doc, doc.root, &[field]), expected) {
        (Some(json::Node::String(value)), CanonValue::Str(expected)) => value.is(expected),
        (Some(json::Node::Scalar(value)), expected) => value == expected,
        _ => false,
    }
}

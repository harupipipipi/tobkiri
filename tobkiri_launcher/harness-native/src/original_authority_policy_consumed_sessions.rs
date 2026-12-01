//! Session and domain bindings for the consumed native selection.

use super::super::super::{
    OriginalAuthorityOwner, Result,
    io::{Database, Store},
    json::{Document, Node},
    schema,
};
use super::super::{denied, funded_text, path, text_at};
use super::{principal_digest, principal_field, records::read_record};
use rusqlite::types::Value;
use tobkiri_canon::{CanonValue, Digest};

/// Recheck authenticated owner sessions and the target on the same transaction.
pub(super) fn check_sessions<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    request: &Document,
) -> Result<()> {
    let caller = principal_field(store, request, "caller")?;
    check_session(db, store, request, SessionOwner::Caller(&caller))?;
    check_session(db, store, request, SessionOwner::Presentation)?;

    const STALE_TARGET: &str = "selected policy target is stale";
    let target = principal_field(store, request, "target")?;
    let target_domain_id = text_at(request, request.root, &["target_domain_id"])
        .ok_or_else(|| denied(STALE_TARGET))?;
    let target_domain_id = funded_text(store, target_domain_id)?;
    let domain = read_record(db, store, "execution_domain", target_domain_id.as_str())?
        .ok_or_else(|| denied(STALE_TARGET))?;
    if !matches_capture(&domain, request)
        || !integer(&domain, "boot_epoch")
            .is_some_and(|epoch| integer(request, "target_boot_epoch") == Some(epoch))
        || !has_principal(store, &domain, target.as_str())?
    {
        return Err(denied(STALE_TARGET));
    }
    Ok(())
}

enum SessionOwner<'a> {
    Caller(&'a Digest),
    Presentation,
}

fn check_session<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    request: &Document,
    owner: SessionOwner<'_>,
) -> Result<()> {
    const STALE_OWNER: &str = "selected policy owner session is stale";
    let field = match owner {
        SessionOwner::Caller(_) => "caller_session_id",
        SessionOwner::Presentation => "presentation_owner_session_id",
    };
    let session_id = text_at(request, request.root, &[field]).ok_or_else(|| denied(STALE_OWNER))?;
    let session_id = funded_text(store, session_id)?;
    let rows = db.query(
        "SELECT domain_id, boot_epoch, channel_digest, principal_id, active
         FROM execution_sessions WHERE session_id=?",
        [session_id.as_str()],
    )?;
    let [
        Value::Text(domain_id),
        Value::Integer(boot_epoch),
        Value::Text(channel_digest),
        Value::Text(principal_id),
        Value::Integer(1),
    ] = rows.rows.first().map(Vec::as_slice).unwrap_or_default()
    else {
        return Err(denied("caller session is unknown or inactive"));
    };

    let domain = read_record(db, store, "execution_domain", domain_id)?
        .ok_or_else(|| denied("caller execution domain is unavailable"))?;
    if *boot_epoch <= 0
        || !matches!(integer(&domain, "boot_epoch"), Some(CanonValue::Int(value)) if value == boot_epoch)
        || !schema::valid_digest(channel_digest)
        || !text_at(&domain, domain.root, &["authenticated_channel_digest"])
            .is_some_and(|digest| digest.is(channel_digest))
        || !is_active(&domain)
        || !same_integer(&domain, request, "security_epoch")
    {
        return Err(denied("caller execution domain identity is stale"));
    }
    if !has_principal(store, &domain, principal_id)? {
        return Err(denied("caller principal binding is invalid"));
    }
    let matches_owner = match owner {
        SessionOwner::Caller(caller) => {
            caller.as_str() == principal_id.as_str()
                && text_at(request, request.root, &["caller_domain_id"])
                    .is_some_and(|expected| expected.is(domain_id))
                && matches!(integer(request, "caller_boot_epoch"), Some(CanonValue::Int(value)) if value == boot_epoch)
        }
        SessionOwner::Presentation => {
            text_at(request, request.root, &["presentation_owner_principal_id"])
                .is_some_and(|expected| expected.is(principal_id))
        }
    };
    if !matches_owner || !matches_capture(&domain, request) {
        return Err(denied(STALE_OWNER));
    }
    Ok(())
}

fn matches_capture(domain: &Document, request: &Document) -> bool {
    is_active(domain)
        && ["profile_id", "activation_id"].iter().all(|field| {
            text_at(domain, domain.root, &[*field])
                .is_some_and(|value| text_at(request, request.root, &[*field]) == Some(value))
        })
        && ["security_epoch", "fencing_token"]
            .iter()
            .all(|field| same_integer(domain, request, field))
}

fn is_active(domain: &Document) -> bool {
    text_at(domain, domain.root, &["state"]).is_some_and(|state| state.is("active"))
}

fn same_integer(domain: &Document, request: &Document, field: &str) -> bool {
    integer(domain, field).is_some_and(|value| integer(request, field) == Some(value))
}

fn integer<'a>(document: &'a Document, field: &str) -> Option<&'a CanonValue> {
    match path(document, document.root, &[field])? {
        Node::Scalar(number @ CanonValue::Int(value)) if *value > 0 => Some(number),
        Node::Scalar(number @ CanonValue::BigInt(value)) if !value.starts_with('-') => Some(number),
        _ => None,
    }
}

fn has_principal<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    domain: &Document,
    expected: &str,
) -> Result<bool> {
    let Some(Node::Array(principals)) = path(domain, domain.root, &["principals"]) else {
        return Ok(false);
    };
    let mut matched = false;
    for &node in principals {
        if domain.entries(node).is_some() {
            matched |= principal_digest(store, domain, node)?.as_str() == expected;
        }
    }
    Ok(matched)
}

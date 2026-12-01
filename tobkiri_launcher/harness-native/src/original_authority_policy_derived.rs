//! Guards for a derived grant within the original AuthorityStore transaction.

use super::io::{Database, Store};
use super::json::{Document, Node, Text};
use super::{Funded, OriginalAuthorityCause, OriginalAuthorityError, OriginalAuthorityOwner};
use super::{OriginalAuthorityStage, Result, json, schema};
use rusqlite::{params, types::Value};
use tobkiri_canon::{CanonValue, Digest};

#[path = "original_authority_policy_derived_commit.rs"]
mod commit;
#[path = "original_authority_policy_consumed.rs"]
mod consumed;
#[path = "original_authority_policy_derived_lease.rs"]
mod lease;
#[path = "original_authority_policy_derived_mint.rs"]
pub(super) mod mint;

#[cfg(test)]
pub(super) use commit::apply_store_reference;
pub(super) use commit::{Commit, apply};
pub(super) use consumed::{ExpectedConsumedSelection, authenticate_consumed_selection};

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Audit;
const PREFIX: &str = "policy-derived-v1-";
const SELECTION_PREFIX: &str = "action-approval-policy-selection-v1-";
const AUTHORIZATION_KIND: &str = "native_selected_policy_exact_v1";

pub(super) struct PolicyDerivedEntry {
    document: Funded<Document>,
    node: usize,
}

impl PolicyDerivedEntry {
    pub(super) fn document(&self) -> (&Document, usize) {
        (&self.document, self.node)
    }
}

/// Check the committed root, live leases and effect on the same database snapshot.
pub(super) fn check_policy_derived_guard<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    grant_id: &str,
    settling: bool,
) -> Result<Option<PolicyDerivedEntry>> {
    if !grant_id.starts_with(PREFIX) {
        return Ok(None);
    }
    let (selection, _) = grant_locator(grant_id)?;
    let store = db.transaction_store()?;
    let _selection_id_capacity = store
        .op
        .reserve(STAGE, SELECTION_PREFIX.len() + selection.len())?;
    let selection_id = format!("{SELECTION_PREFIX}{selection}");
    let document = read_policy_payload(db, store, &selection_id)?.0;
    let entry = document
        .get(document.root, "policy_derived_grants")
        .and_then(|entries| document.get(entries, grant_id))
        .filter(|&node| {
            text_at(&document, node, &["authorization_kind"])
                .is_some_and(|v| v.is(AUTHORIZATION_KIND))
                && text_at(&document, node, &["state"]).is_some_and(|v| v.is("settled"))
        })
        .ok_or_else(|| denied("policy grant provenance unavailable"))?;

    check_root(db, store, &document, entry)?;
    lease::check_leases(db, store, &document, entry)?;
    if let Some(effect_id) = optional_text_at(&document, entry, "pending_effect_id")? {
        let effect_id = funded_text(store, effect_id)?;
        let effect = read_policy_payload(db, store, effect_id.as_str())?.0;
        let allowed = if settling {
            &["approved"][..]
        } else {
            &["claimed", "dispatched", "succeeded"][..]
        };
        let state = text_at(&effect, effect.root, &["state"]);
        let retained_digest = text_at(
            &document,
            entry,
            &["retained_operation", "context", "request_digest"],
        );
        if !is_live(store, &effect, effect.root, "expires_at")?
            || !state.is_some_and(|state| allowed.iter().any(|expected| state.is(expected)))
            || !text_at(&effect, effect.root, &["authorization_kind"])
                .is_some_and(|value| value.is(AUTHORIZATION_KIND))
            || !text_at(&effect, effect.root, &["policy_plan", "selection_id"])
                .is_some_and(|value| value.is(&selection_id))
            || retained_digest.is_none()
            || text_at(&effect, effect.root, &["prepared", "request_digest"]) != retained_digest
            || (!settling
                && !text_at(&effect, effect.root, &["policy_derived_grant_id"])
                    .is_some_and(|value| value.is(grant_id)))
        {
            return Err(denied(
                "policy effect was cancelled, replaced or not claimed",
            ));
        }
    }
    // Check the same Source and invocation after the last authenticated read.
    db.validate()?;
    Ok(Some(PolicyDerivedEntry {
        document,
        node: entry,
    }))
}

fn grant_locator(grant_id: &str) -> Result<(&str, &str)> {
    grant_id
        .strip_prefix(PREFIX)
        .and_then(|locator| locator.split_once('-'))
        .filter(|(selection, operation)| {
            [*selection, *operation]
                .into_iter()
                .all(|part| part.len() == 64 && schema::valid_digest(part))
        })
        .ok_or_else(|| denied("policy grant locator malformed"))
}

fn check_root<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    selection: &Document,
    entry: usize,
) -> Result<()> {
    let root_id = funded_text(store, required_text(selection, entry, "root_receipt_id")?)?;
    let (root, digest) = read_policy_payload(db, store, &root_id)?;
    let request = text_at(selection, entry, &["root_native_request"]);
    if !text_at(&root, root.root, &["state"]).is_some_and(|value| value.is("committed_selection"))
        || !text_at(selection, entry, &["root_receipt_digest"])
            .is_some_and(|value| value.is(digest.as_str()))
        || request.is_none()
        || text_at(&root, root.root, &["root_native_request"]) != request
        || !is_live(store, selection, entry, "root_expires_at")?
    {
        return Err(denied("policy root was cancelled, replaced or expired"));
    }
    let epoch = path(&root, root.root, &["capture", "context", "security_epoch"]);
    if !same_security_epoch(db, epoch)? {
        return Err(denied("policy root SecurityEpoch changed in transaction"));
    }
    let Some(Node::Array(revocations)) = path(selection, entry, &["root_revocation_targets"])
    else {
        return Err(denied("policy grant provenance unavailable"));
    };
    for &pair in revocations {
        let Node::Array(values) = selection.node(pair) else {
            return Err(denied("policy grant provenance unavailable"));
        };
        let [kind, id] = values.as_slice() else {
            return Err(denied("policy grant provenance unavailable"));
        };
        let (Node::String(kind), Node::String(id)) = (selection.node(*kind), selection.node(*id))
        else {
            return Err(denied("policy grant provenance unavailable"));
        };
        let kind = funded_text(store, kind)?;
        let id = funded_text(store, id)?;
        if is_revoked(db, &kind, &id)? {
            return Err(denied("policy root authority revoked"));
        }
    }
    Ok(())
}

fn same_security_epoch<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    epoch: Option<&Node>,
) -> Result<bool> {
    let rows = db.query(
        "SELECT value FROM authority_meta WHERE key='security_epoch'",
        [],
    )?;
    Ok(
        match (rows.rows.first().and_then(|row| row.first()), epoch) {
            (Some(Value::Text(actual)), Some(Node::Scalar(CanonValue::Int(expected)))) => {
                actual.parse::<i64>().ok() == Some(*expected)
            }
            (Some(Value::Text(actual)), Some(Node::Scalar(CanonValue::BigInt(expected)))) => {
                actual == expected
            }
            _ => false,
        },
    )
}

fn read_policy_payload<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    id: &str,
) -> Result<(Funded<Document>, Digest)> {
    find_policy_payload(db, store, id)?.ok_or_else(|| denied("policy root receipt unavailable"))
}

fn find_policy_payload<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    id: &str,
) -> Result<Option<(Funded<Document>, Digest)>> {
    let rows = db.query(
        "SELECT payload_digest,encrypted_payload FROM host_pending_effects WHERE effect_id=?",
        [id],
    )?;
    let Some(row) = rows.rows.first() else {
        return Ok(None);
    };
    let [Value::Text(stored_digest), Value::Blob(encrypted)] = row.as_slice() else {
        return Err(OriginalAuthorityError::new(
            STAGE,
            "policy root receipt authentication failed",
            None,
        ));
    };
    authenticate(
        store,
        encrypted,
        stored_digest,
        |doc| {
            if id.chars().count() > 512
                || !text_at(doc, doc.root, &["effect_id"]).is_some_and(|value| value.is(id))
                || text_at(doc, doc.root, &["state"]).is_none()
            {
                return Err(denied("pending effect is unavailable"));
            }
            Ok(())
        },
        "policy root receipt authentication failed",
    )
    .map(Some)
}

fn authenticate<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    encrypted: &[u8],
    stored_digest: &str,
    validate: impl FnOnce(&Document) -> Result<()>,
    failure: &'static str,
) -> Result<(Funded<Document>, Digest)> {
    let document = schema::decoded(store, encrypted)?;
    validate(&document)?;
    let digest = Digest::hash(&json::canonical(&document, None, store.op)?);
    if !schema::constant_eq(digest.as_str().as_bytes(), stored_digest.as_bytes()) {
        return Err(OriginalAuthorityError::new(STAGE, failure, None));
    }
    Ok((document, digest))
}

fn authenticated_payload<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    encrypted: &[u8],
    stored_digest: &str,
    failure: &'static str,
) -> Result<Funded<Document>> {
    authenticate(store, encrypted, stored_digest, |_| Ok(()), failure).map(|result| result.0)
}

fn is_revoked<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    kind: &str,
    id: &str,
) -> Result<bool> {
    let rows = db.query(
        "SELECT 1 FROM revocations WHERE (target_kind=? AND target_id=?) OR target_kind='global' LIMIT 1",
        params![kind, id],
    )?;
    Ok(!rows.rows.is_empty())
}

pub(super) fn denied(message: &'static str) -> OriginalAuthorityError {
    let mut error = OriginalAuthorityError::new(STAGE, message, None);
    error.class = "core_runtime.authority.v4_models.AuthorityDenied";
    error
}

fn path<'a>(doc: &'a Document, root: usize, keys: &[&str]) -> Option<&'a Node> {
    keys.iter()
        .try_fold(root, |node, key| doc.get(node, key))
        .map(|node| doc.node(node))
}

fn text_at<'a>(doc: &'a Document, root: usize, keys: &[&str]) -> Option<&'a Text> {
    match path(doc, root, keys)? {
        Node::String(value) => Some(value),
        _ => None,
    }
}

fn required_text<'a>(doc: &'a Document, root: usize, key: &str) -> Result<&'a Text> {
    text_at(doc, root, &[key]).ok_or_else(|| denied("policy grant provenance unavailable"))
}

fn optional_text_at<'a>(doc: &'a Document, root: usize, key: &str) -> Result<Option<&'a Text>> {
    match path(doc, root, &[key]) {
        None | Some(Node::Scalar(CanonValue::Null)) => Ok(None),
        Some(Node::String(value)) => Ok((!value.0.is_empty()).then_some(value)),
        _ => Err(denied("policy grant provenance unavailable")),
    }
}

fn funded_text<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    value: &Text,
) -> Result<Funded<String>> {
    let size = value
        .0
        .len()
        .checked_mul(4)
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
    let capacity = store.op.reserve(STAGE, size)?;
    let mut string = String::new();
    string
        .try_reserve_exact(size)
        .map_err(|_| OriginalAuthorityError::capacity(STAGE))?;
    for &code in &value.0 {
        let scalar = char::from_u32(code).ok_or_else(|| {
            OriginalAuthorityError::new(
                STAGE,
                "policy text is invalid",
                Some(OriginalAuthorityCause::Validation("policy text is invalid")),
            )
        })?;
        string.push(scalar);
    }
    Ok(Funded {
        value: string,
        _capacity: capacity,
    })
}

fn is_live<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    doc: &Document,
    root: usize,
    key: &str,
) -> Result<bool> {
    let expires = match path(doc, root, &[key]) {
        None => return Ok(false),
        Some(Node::Scalar(number @ (CanonValue::Int(_) | CanonValue::BigInt(_)))) => number,
        Some(Node::Scalar(number @ CanonValue::Float(value))) if value.is_finite() => number,
        _ => return Err(denied("policy expiration is invalid")),
    };
    let now = store.clock();
    let digits = match expires {
        CanonValue::BigInt(digits) => digits.len(),
        _ => 0,
    };
    let scratch = digits
        .checked_add(1024)
        .ok_or_else(|| OriginalAuthorityError::capacity(STAGE))?;
    let _comparison = store.op.reserve(STAGE, scratch)?;
    Ok(now.is_finite() && super::lease::numeric_cmp(expires, &CanonValue::Float(now)).is_gt())
}

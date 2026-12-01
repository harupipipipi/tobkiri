//! Bind the durable Calculator mint to the current installed Profile proof.

use super::super::{ExpectedConsumedSelection, consumed::principal_field, path, text_at};
use super::{
    Database, Digest, Document, Object, OriginalAuthorityOwner, PROVIDER_CHANGED, Result, Store,
    denied, digest, get_object, get_text, get_value, is_live, is_revoked, json, object, records,
    text,
};
use crate::OriginalSavedCalculatorAuthority;
use tobkiri_canon::CanonValue;

pub(super) fn selection<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    expected: &ExpectedConsumedSelection<'_>,
    authority: &OriginalSavedCalculatorAuthority,
) -> Result<()> {
    let store = db.transaction_store()?;
    let request = records::read_record(
        db,
        store,
        "interactive_approval_request",
        expected.request_id,
    )?
    .ok_or_else(changed)?;
    if principal_field(store, &request, "caller")? != authority.executor
        || principal_field(store, &request, "target")? != authority.policy
        || !matches(&request, "profile_id", "defaults")
        || !matches(&request, "activation_id", &authority.activation)
        || !matches(&request, "profile_revision", authority.revision.as_str())
        || !matches(&request, "plan_digest", authority.plan.as_str())
        || !matches(
            &request,
            "profile_authority_digest",
            authority.snapshot.as_str(),
        )
        || epoch(&request) != Some(authority.epoch)
    {
        return Err(changed());
    }
    Ok(())
}

pub(super) struct Call<'a> {
    pub retained: &'a Object,
    pub caller: &'a Digest,
    pub target: &'a Digest,
    pub parent: &'a Document,
    pub provider_scope: &'a CanonValue,
}

pub(super) fn operation<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    signed: &OriginalSavedCalculatorAuthority,
    call: Call<'_>,
) -> Result<()> {
    let context = get_object(call.retained, "context")?;
    let prepared = get_object(call.retained, "prepared_snapshot")?;
    let fingerprint = get_object(prepared, "context_fingerprint")?;
    if call.caller != &signed.executor
        || call.target != &signed.calculator
        || principal_field(store, call.parent, "caller")? != signed.broker
        || get_text(context, "profile_id")? != "defaults"
        || get_text(context, "activation_id")? != signed.activation
        || get_text(context, "plan_digest")? != signed.plan.as_str()
        || get_text(context, "profile_authority_digest")? != signed.snapshot.as_str()
        || get_text(fingerprint, "profile_revision")? != signed.revision.as_str()
        || get_value(context, "security_epoch")? != &CanonValue::Int(signed.epoch)
        || get_text(call.retained, "operation_class")? != "privileged"
        || digest(call.provider_scope)? != signed.ceiling
    {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn provider<S: OriginalAuthorityOwner>(
    db: &Database<'_, '_, '_, S>,
    store: &Store<'_, '_, S>,
    signed: &OriginalSavedCalculatorAuthority,
    provider: &Document,
) -> Result<()> {
    const PUBLISHER: &str = "tobkiri.repository";
    if !matches(provider, "record_id", signed.provider_id())
        || !matches(provider, "publisher_lineage", PUBLISHER)
        || !matches(provider, "host_extension_id", signed.host_extension_id())
        || !matches(provider, "authority_mode", "lease_only")
        || !matches(provider, "host_broker_binding", "tobkiri.request-broker.v4")
        || !empty(provider, "os_entitlements")
        || !["background_allowed", "network_allowed", "process_allowed"]
            .into_iter()
            .all(|field| is_false(provider, field))
        || is_revoked(db, "host_extension", signed.host_extension_id())?
        || is_revoked(db, "publisher", PUBLISHER)?
        || is_revoked(db, "pack_artifact", signed.artifact.as_str())?
        || is_revoked(db, "function_principal", signed.calculator.as_str())?
    {
        return Err(changed());
    }
    let trust = records::read_record(
        db,
        store,
        "host_extension_trust",
        signed.host_extension_id(),
    )?
    .ok_or_else(changed)?;
    let _scratch = store.op.reserve(super::STAGE, 4096)?;
    let expected = digest(&object([
        ("source", text("verified-host-extension-artifact")),
        ("plan_digest", text(signed.plan.as_str())),
        ("artifact_digest", text(signed.artifact.as_str())),
        ("publisher_lineage", text(PUBLISHER)),
        ("provider_principal_id", text(signed.calculator.as_str())),
    ]))?;
    let single_principal = matches!(
        path(&trust, trust.root, &["provider_principal_ids"]),
        Some(json::Node::Array(items))
            if matches!(items.as_slice(), [id] if trust.string_is(*id, signed.calculator.as_str()))
    );
    if !matches(&trust, "publisher_lineage", PUBLISHER)
        || !matches(&trust, "parent_artifact_digest", signed.artifact.as_str())
        || !matches(&trust, "trust_provenance_digest", expected.as_str())
        || !matches(&trust, "package_kind", "host_extension")
        || !single_principal
        || epoch(&trust) != Some(signed.epoch)
        || !is_false(&trust, "revoked")
        || !time_current(store, &trust)?
    {
        return Err(changed());
    }
    Ok(())
}

fn time_current<S: OriginalAuthorityOwner>(
    store: &Store<'_, '_, S>,
    trust: &Document,
) -> Result<bool> {
    let now = CanonValue::Float(store.clock());
    let Some(json::Node::Scalar(valid_from)) = path(trust, trust.root, &["valid_from"]) else {
        return Ok(false);
    };
    // Prepay transient decimal formatting for timestamps, including legacy
    // arbitrary-precision integers and IEEE decimal conversion.
    let len = match valid_from {
        CanonValue::BigInt(value) => value.len(),
        _ => 0,
    };
    let bytes = len
        .checked_add(1024)
        .ok_or_else(|| super::OriginalAuthorityError::capacity(super::STAGE))?;
    let _numeric = store.op.reserve(super::STAGE, bytes)?;
    Ok(super::valid_time(&now)
        && super::valid_time(valid_from)
        && !super::numeric_cmp(valid_from, &now).is_gt()
        && (matches!(
            path(trust, trust.root, &["expires_at"]),
            Some(json::Node::Scalar(CanonValue::Null))
        ) || is_live(store, trust, trust.root, "expires_at")?))
}

fn epoch(document: &Document) -> Option<i64> {
    match path(document, document.root, &["security_epoch"])? {
        json::Node::Scalar(CanonValue::Int(value)) => Some(*value),
        _ => None,
    }
}

fn matches(document: &Document, field: &str, value: &str) -> bool {
    text_at(document, document.root, &[field]).is_some_and(|text| text.is(value))
}

fn is_false(document: &Document, field: &str) -> bool {
    matches!(
        path(document, document.root, &[field]),
        Some(json::Node::Scalar(CanonValue::Bool(false)))
    )
}

fn empty(document: &Document, field: &str) -> bool {
    matches!(path(document, document.root, &[field]), Some(json::Node::Array(values)) if values.is_empty())
}

fn changed() -> super::OriginalAuthorityError {
    denied(PROVIDER_CHANGED)
}

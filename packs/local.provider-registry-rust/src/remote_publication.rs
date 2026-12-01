//! Pure post-credential-ACK staging of the original Registry save.
//!
//! The caller owns the checked ACK, lock, approved invocation, budget,
//! publication, reconciliation and compensation. This module receives only
//! the prepared public record, opaque handle and original locked document.
pub use crate::legacy_publication::{
    MAX_PUBLICATION_BYTES as MAX_REMOTE_PUBLICATION_BYTES,
    PublicationError as RemotePublicationError, PublicationProposal as RemotePublicationProposal,
    encode_publication_reply as encode_remote_publication_reply,
};
use crate::{
    legacy_publication::{check_input_size, stage_registry_mutation},
    state::{Clock, put, text},
};
use ordered_python_compat::{PyValue, loads_finite_python_json as loads};

/// Stage exactly one `ProviderRegistry.save` after its caller checked the ACK.
/// Successful staging reads the supplied snapshot once and observes the clock
/// once. Limits/encoding can fail after the clock; fallback must retain that
/// observation and can never rerun credential creation or physical publication.
pub fn stage_remote_publication(
    profile: &str,
    prepared_record: &str,
    credential_handle: &str,
    expected_revision: &str,
    document: Option<&str>,
    clock: impl Clock,
) -> Result<RemotePublicationProposal, RemotePublicationError> {
    check_input_size(
        [prepared_record, credential_handle, expected_revision]
            .into_iter()
            .chain(document),
    )?;
    let mut record = loads(prepared_record)?;
    require_public_preparation(&record)?;
    if !credential_handle.starts_with("credential:") {
        return Err(RemotePublicationError::RequiresOwner);
    }
    let expected = loads(expected_revision)?;
    if !matches!(&expected, PyValue::Int(value) if !value.starts_with('-')) {
        return Err(RemotePublicationError::RequiresOwner);
    }
    put(&mut record, "credential_handle", text(credential_handle));
    stage_registry_mutation(profile, document, clock, |registry| {
        registry.save(&record, &expected)
    })
}

fn require_public_preparation(record: &PyValue) -> Result<(), RemotePublicationError> {
    const REQUIRED: [&str; 10] = [
        "provider_instance_id",
        "adapter_id",
        "display_name",
        "credential_handle",
        "endpoint",
        "enabled",
        "data_residency",
        "health_evidence",
        "metadata",
        "record_revision",
    ];
    let supported = record.as_object().is_some_and(|fields| {
        REQUIRED.iter().all(|name| record.get(name).is_some())
            && fields
                .iter()
                .all(|(name, _)| REQUIRED.contains(&name.as_str()) || name == "model_access")
    }) && matches!(
        record.get("adapter_id").and_then(PyValue::as_str),
        Some("openai-compatible" | "anthropic")
    ) && matches!(record.get("credential_handle"), Some(PyValue::Null))
        && record
            .get("metadata")
            .and_then(PyValue::as_object)
            .is_some_and(|fields| {
                fields
                    .iter()
                    .all(|(name, value)| name == "catalog_provider_id" && value.as_str().is_some())
            })
        && record
            .get("health_evidence")
            .and_then(PyValue::as_object)
            .is_some_and(|fields| {
                fields.len() == 3
                    && fields.iter().all(|(name, _)| {
                        ["status", "observed_at", "verified"].contains(&name.as_str())
                    })
            })
        && record
            .as_object()
            .is_some_and(|fields| fields.iter().all(|(_, value)| no_secret_fields(value)));
    if supported {
        Ok(())
    } else {
        Err(RemotePublicationError::RequiresOwner)
    }
}

fn no_secret_fields(value: &PyValue) -> bool {
    match value {
        PyValue::Object(fields) => fields.iter().all(|(name, value)| {
            let name = name.to_ascii_lowercase().replace(['_', '-'], "");
            ![
                "secret",
                "secretmaterial",
                "token",
                "accesstoken",
                "refreshtoken",
                "password",
                "apikey",
                "keyvalue",
                "authorization",
                "credential",
                "credentials",
                "credentialhandle",
            ]
            .contains(&name.as_str())
                && no_secret_fields(value)
        }),
        PyValue::Array(values) => values.iter().all(no_secret_fields),
        _ => true,
    }
}

#[cfg(test)]
mod tests;

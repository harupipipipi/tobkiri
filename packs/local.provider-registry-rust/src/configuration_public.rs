//! Public remote preparation after the original caller validates secret fields.
//!
//! The original request digest is supplied by that caller, never reconstructed
//! from this sanitized document. This module owns no credential or approval.

use super::{
    CONFIGURATION_SCOPES, TEXT_SCOPES, is_control, prepare_public_plan, valid_name,
    validate_remote_endpoint,
};
use crate::{
    failure::{SourceError, SourceResult},
    registry::Registry,
    state::{Clock, DocumentStore},
};
use ordered_python_compat::{PyValue, pystrip};

pub(super) struct PublicConfiguration<'a> {
    pub connection_name: &'a str,
    pub protocol: &'a str,
    pub endpoint: &'a str,
    pub catalog_provider_id: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub capabilities: Option<&'a [&'a str]>,
}

/// Prepare a remote base plan from public fields and the original request hash.
///
/// The caller must first validate the complete original request, including the
/// key's presence, bounds and absence from public fields. A supplied digest is
/// inert DATA, not proof of that validation, currentness or permission to save.
/// The two Registry observations stay live and no credential is requested.
pub fn prepare_public_configuration<S: DocumentStore, C: Clock>(
    registry: &mut Registry<S, C>,
    payload: &PyValue,
    request_digest: &str,
) -> SourceResult<PyValue> {
    let fields = payload.as_object().ok_or_else(invalid_fields)?;
    const REQUIRED: [&str; 3] = ["connection_name", "protocol", "endpoint"];
    const OPTIONAL: [&str; 3] = ["catalog_provider_id", "display_name", "capabilities"];
    if fields.len() > REQUIRED.len() + OPTIONAL.len()
        || REQUIRED.iter().any(|field| payload.get(field).is_none())
        || fields.iter().enumerate().any(|(index, (name, value))| {
            (!REQUIRED.contains(&name.as_str()) && !OPTIONAL.contains(&name.as_str()))
                || fields[..index].iter().any(|(earlier, _)| earlier == name)
                || (name != "capabilities" && value.as_str().is_none())
        })
    {
        return Err(invalid_fields());
    }
    let get = |name| payload.get(name).and_then(PyValue::as_str);
    let connection_name = get("connection_name").expect("required string was validated");
    let protocol = get("protocol").expect("required string was validated");
    let endpoint = get("endpoint").expect("required string was validated");
    let catalog_provider_id = get("catalog_provider_id");
    let display_name = get("display_name");
    if catalog_provider_id.is_some_and(|value| !valid_name(value))
        || display_name.is_some_and(|value| {
            pystrip(value).is_empty()
                || value.chars().count() > 200
                || value.chars().any(is_control)
        })
    {
        return Err(SourceError::value(
            "provider catalog identity or display name is invalid",
        ));
    }
    let capabilities = public_capabilities(payload, protocol)?;
    if !valid_name(connection_name)
        || !matches!(protocol, "openai-compatible" | "anthropic")
        || endpoint.chars().count() > 2_048
    {
        return Err(SourceError::value(
            "provider configuration values are invalid",
        ));
    }
    validate_remote_endpoint(endpoint)?;
    if request_digest.len() != 71
        || !request_digest.starts_with("sha256:")
        || !request_digest[7..]
            .bytes()
            .all(|value| value.is_ascii_digit() || (b'a'..=b'f').contains(&value))
    {
        return Err(SourceError::value("provider request digest is invalid"));
    }
    let public = PublicConfiguration {
        connection_name,
        protocol,
        endpoint,
        catalog_provider_id,
        display_name,
        capabilities: capabilities.as_deref(),
    };
    let revision = registry.current_revision()?;
    prepare_public_plan(registry, &public, revision, request_digest)
}

fn invalid_fields() -> SourceError {
    SourceError::value("provider configuration fields are invalid")
}

fn public_capabilities<'a>(
    payload: &'a PyValue,
    protocol: &str,
) -> SourceResult<Option<Vec<&'a str>>> {
    let Some(value) = payload.get("capabilities") else {
        return Ok(None);
    };
    let invalid = || SourceError::value("provider configuration capabilities are invalid");
    let values = value.as_array().ok_or_else(invalid)?;
    if values.is_empty() || values.len() > CONFIGURATION_SCOPES.len() {
        return Err(invalid());
    }
    let mut scopes = Vec::with_capacity(values.len());
    for value in values {
        let scope = value.as_str().ok_or_else(invalid)?;
        if !CONFIGURATION_SCOPES.contains(&scope)
            || (protocol != "openai-compatible" && !TEXT_SCOPES.contains(&scope))
            || scopes.contains(&scope)
        {
            return Err(invalid());
        }
        scopes.push(scope);
    }
    scopes.sort_unstable();
    Ok(Some(scopes))
}

#[cfg(test)]
#[path = "configuration_public_tests.rs"]
mod tests;

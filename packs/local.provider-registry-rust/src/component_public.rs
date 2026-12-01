//! Separate read-only remote proposal boundary. Secret validation stays outside.

use super::{
    LiveObservedRegistry, Pack, boundary_error, encode_reply,
    exports::local::provider_registry::legacy_public_configuration_live::{
        self, PublicConnection, RemoteProtocol,
    },
    live_registry,
    tobkiri::core::types::{CallbackHandle, Error, ErrorCode},
};
use crate::{
    configuration::prepare_public_configuration,
    failure::SourceError,
    state::{object, put, text},
};
use ordered_python_compat::PyValue;

impl legacy_public_configuration_live::Guest for Pack {
    fn prepare_public(
        request: PublicConnection,
        request_digest: String,
        observe: CallbackHandle,
    ) -> Result<String, Error> {
        let mut registry = live_registry(observe)?;
        let plan =
            prepare_public_configuration(&mut registry, &public_request(request), &request_digest)
                .map_err(|error| prepare_error(registry.store(), error))?;
        encode_reply(&plan)
    }
}

fn prepare_error(store: &LiveObservedRegistry, error: SourceError) -> Error {
    if store.read_error.is_some() {
        return store.map_error(error);
    }
    // The host recognizes only these fixed reasons from this export. The
    // owner can restore its original exception without reading the store again.
    let (code, reason) = match (error.exception_class, error.message.as_str()) {
        ("ProviderRegistryConflict", "provider registry revision is stale") => {
            (ErrorCode::Conflict, "provider-prepare-revision-stale")
        }
        ("ValueError", "provider registry profile binding is invalid") => {
            (ErrorCode::Denied, "provider-prepare-profile-invalid")
        }
        ("ValueError", "provider registry store version is invalid") => {
            (ErrorCode::Invalid, "provider-prepare-store-version-invalid")
        }
        ("ValueError", "provider registry store is invalid") => {
            (ErrorCode::Invalid, "provider-prepare-store-invalid")
        }
        ("ValueError", "provider registry record is invalid") => {
            (ErrorCode::Invalid, "provider-prepare-record-invalid")
        }
        ("ValueError", "model access policy schema is invalid") => {
            (ErrorCode::Invalid, "provider-prepare-model-access-invalid")
        }
        (
            "ValueError",
            "provider route changed; create a new connection or explicitly replace model access for the new connection",
        ) => (ErrorCode::Invalid, "provider-prepare-route-changed"),
        _ => return store.map_error(error),
    };
    boundary_error(code, reason)
}

fn public_request(request: PublicConnection) -> PyValue {
    let mut payload = object([
        ("connection_name", text(request.connection_name)),
        (
            "protocol",
            text(match request.protocol {
                RemoteProtocol::OpenaiCompatible => "openai-compatible",
                RemoteProtocol::Anthropic => "anthropic",
            }),
        ),
        ("endpoint", text(request.endpoint)),
    ]);
    if let Some(catalog) = request.catalog_provider_id {
        put(&mut payload, "catalog_provider_id", text(catalog));
    }
    if let Some(display) = request.display_name {
        put(&mut payload, "display_name", text(display));
    }
    if let Some(capabilities) = request.capabilities {
        put(
            &mut payload,
            "capabilities",
            PyValue::Array(capabilities.into_iter().map(text).collect()),
        );
    }
    payload
}

//! Post-ACK Registry proposal only; original approval/compensation remain live.
use super::{
    CoreClock, Pack, boundary_error, current_profile,
    exports::local::provider_registry::legacy_remote_publication,
    tobkiri::core::types::{Error, ErrorCode},
};
use crate::remote_publication::{
    RemotePublicationError, encode_remote_publication_reply, stage_remote_publication,
};

impl legacy_remote_publication::Guest for Pack {
    fn stage_remote(
        prepared_record: String,
        credential_handle: String,
        expected_revision: String,
        document: Option<String>,
    ) -> Result<String, Error> {
        let profile = current_profile()?;
        stage_remote_publication(
            &profile,
            &prepared_record,
            &credential_handle,
            &expected_revision,
            document.as_deref(),
            CoreClock,
        )
        .and_then(|proposal| encode_remote_publication_reply(&proposal))
        .map_err(publication_error)
    }
}

fn publication_error(error: RemotePublicationError) -> Error {
    let (code, message) = match error {
        RemotePublicationError::Source(error) => match error.exception_class {
            "ValueError" => (
                ErrorCode::Invalid,
                "provider-remote-publication-source-value-error",
            ),
            "ProviderRegistryConflict" => (
                ErrorCode::Conflict,
                "provider-remote-publication-source-conflict",
            ),
            _ => (
                ErrorCode::Internal,
                "provider-remote-publication-source-failure",
            ),
        },
        RemotePublicationError::RequiresOwner => (
            ErrorCode::Unavailable,
            "provider-remote-publication-requires-owner",
        ),
        RemotePublicationError::Limit => (
            ErrorCode::LimitExceeded,
            "provider-remote-publication-limit",
        ),
        RemotePublicationError::Resource => (
            ErrorCode::Unavailable,
            "provider-remote-publication-resource",
        ),
        RemotePublicationError::Clock => {
            (ErrorCode::Unavailable, "provider-remote-publication-clock")
        }
    };
    // Source messages/args stay inside native differential tests, not this wire.
    boundary_error(code, message)
}

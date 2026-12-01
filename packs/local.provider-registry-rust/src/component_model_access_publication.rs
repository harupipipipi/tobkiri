//! Model-access CAS proposal under the original owner's authority.
use super::{
    CoreClock, Pack, boundary_error, current_profile,
    exports::local::provider_registry::legacy_model_access_publication,
    tobkiri::core::types::{Error, ErrorCode},
};
use crate::{
    legacy_publication::{PublicationError, encode_publication_reply},
    model_access_publication::stage_model_access_publication,
};

impl legacy_model_access_publication::Guest for Pack {
    fn stage_model_access(
        provider_instance_id: String,
        policy: String,
        expected_revision: String,
        document: Option<String>,
    ) -> Result<String, Error> {
        stage_model_access_publication(
            &current_profile()?,
            &provider_instance_id,
            &policy,
            &expected_revision,
            document.as_deref(),
            CoreClock,
        )
        .and_then(|proposal| encode_publication_reply(&proposal))
        .map_err(publication_error)
    }
}

fn publication_error(error: PublicationError) -> Error {
    let (code, reason) = match error {
        PublicationError::Source(error) => match error.exception_class {
            "ValueError" => (ErrorCode::Invalid, "source-value-error"),
            "ProviderRegistryConflict" => (ErrorCode::Conflict, "source-conflict"),
            "KeyError" => (ErrorCode::NotFound, "source-key-error"),
            _ => (ErrorCode::Internal, "source-failure"),
        },
        PublicationError::RequiresOwner => (ErrorCode::Unavailable, "requires-owner"),
        PublicationError::Limit => (ErrorCode::LimitExceeded, "limit"),
        PublicationError::Resource => (ErrorCode::Unavailable, "resource"),
        PublicationError::Clock => (ErrorCode::Unavailable, "clock"),
    };
    // Raw source diagnostics can contain private Registry data.
    boundary_error(code, &format!("provider-model-access-publication-{reason}"))
}

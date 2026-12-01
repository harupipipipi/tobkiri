//! Closed title proposal boundary. No storage, port, approval or publication calls.

use super::{
    Pack,
    exports::local::saved_conversation::legacy_title_update,
    failure,
    tobkiri::core::{
        clock, flow,
        types::{Error, ErrorCode},
    },
};
use crate::legacy_title_update::{TitleUpdateError, propose};

impl legacy_title_update::Guest for Pack {
    fn propose(document: String, request: String) -> Result<String, Error> {
        let profile = flow::current_profile()?;
        propose(&profile, &document, &request, || {
            i64::try_from(clock::now_ms()).map_err(|_| TitleUpdateError::Limit)
        })
        .map_err(title_error)
    }
}

fn title_error(error: TitleUpdateError) -> Error {
    let (code, message) = match error {
        TitleUpdateError::Invalid => (ErrorCode::Invalid, "conversation-title-request-invalid"),
        TitleUpdateError::Identifier => {
            (ErrorCode::Invalid, "conversation-title-identifier-invalid")
        }
        TitleUpdateError::TargetNotFound => {
            (ErrorCode::NotFound, "conversation-title-target-missing")
        }
        TitleUpdateError::ParentNotFound => {
            (ErrorCode::NotFound, "conversation-title-parent-missing")
        }
        TitleUpdateError::Conflict => (ErrorCode::Conflict, "conversation-title-revision-stale"),
        TitleUpdateError::ContextLink => (
            ErrorCode::Invalid,
            "conversation-title-context-link-invalid",
        ),
        TitleUpdateError::ContextIdentity => (
            ErrorCode::Invalid,
            "conversation-title-context-identity-invalid",
        ),
        TitleUpdateError::ContextParent => (
            ErrorCode::Invalid,
            "conversation-title-context-parent-differs",
        ),
        TitleUpdateError::SelfParent => (ErrorCode::Invalid, "conversation-title-self-parent"),
        TitleUpdateError::Document => (ErrorCode::Invalid, "conversation-title-document-invalid"),
        TitleUpdateError::Profile | TitleUpdateError::Compatibility => (
            ErrorCode::Unavailable,
            "conversation-title-requires-legacy-owner",
        ),
        TitleUpdateError::Limit => (ErrorCode::LimitExceeded, "conversation-title-limit"),
        TitleUpdateError::Resource => (ErrorCode::Unavailable, "conversation-title-resource"),
    };
    failure(code, message)
}

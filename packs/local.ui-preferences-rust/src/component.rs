//! Fixed WIT exports for the Host-staged Preferences write.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "wit"],
    world: "local:ui-preferences/pack@1.0.0",
    generate_all,
});

use crate::PreferenceError;
use tobkiri::core::types::{Error, ErrorCode};

struct Pack;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), Error> {
        Ok(())
    }

    fn shutdown() {}
}

impl exports::local::ui_preferences::source::Guest for Pack {
    fn stage_write(document: Option<String>, request: String) -> Result<String, Error> {
        crate::stage_write(document.as_deref(), &request).map_err(Error::from)
    }

    fn validate_publication(
        current: Option<String>,
        request: String,
        proposed: String,
        source_revision_present: bool,
    ) -> Result<(), Error> {
        crate::validate_publication(
            current.as_deref(),
            &request,
            &proposed,
            source_revision_present,
        )
        .map_err(Error::from)
    }
}

impl From<PreferenceError> for Error {
    fn from(error: PreferenceError) -> Self {
        let code = match error {
            PreferenceError::Denied(_) => ErrorCode::Denied,
            PreferenceError::Invalid(_) | PreferenceError::Corrupt(_) => ErrorCode::Invalid,
            PreferenceError::Conflict => ErrorCode::Conflict,
            PreferenceError::Codec => ErrorCode::Unavailable,
            PreferenceError::Limit => ErrorCode::LimitExceeded,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}

export!(Pack);

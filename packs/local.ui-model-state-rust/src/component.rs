//! Fixed exports for the Host's original Settings operation.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "wit"],
    world: "local:ui-model-state/pack@1.0.0",
    generate_all,
});

use crate::ModelStateError;
use tobkiri::core::types::{Error, ErrorCode};

struct Pack;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), Error> {
        Ok(())
    }

    fn shutdown() {}
}

impl exports::local::ui_model_state::source::Guest for Pack {
    fn read_state(
        profile: String,
        principal: String,
        document: Option<String>,
    ) -> Result<String, Error> {
        crate::read_state(&profile, &principal, document.as_deref()).map_err(Error::from)
    }

    fn stage_recovery(
        profile: String,
        principal: String,
        backup: String,
        request: String,
        strategy_catalog: Option<String>,
    ) -> Result<String, Error> {
        crate::stage_recovery(
            &profile,
            &principal,
            &backup,
            &request,
            strategy_catalog.as_deref(),
        )
        .map_err(Error::from)
    }

    fn stage_state(
        profile: String,
        principal: String,
        document: Option<String>,
        request: String,
        strategy_catalog: Option<String>,
    ) -> Result<String, Error> {
        crate::stage_state(
            &profile,
            &principal,
            document.as_deref(),
            &request,
            strategy_catalog.as_deref(),
        )
        .map_err(Error::from)
    }
}

impl From<ModelStateError> for Error {
    fn from(error: ModelStateError) -> Self {
        let code = match error {
            ModelStateError::Denied(_) => ErrorCode::Denied,
            ModelStateError::Invalid(_) | ModelStateError::Corrupt(_) => ErrorCode::Invalid,
            ModelStateError::RevisionConflict { .. } | ModelStateError::IdempotencyConflict => {
                ErrorCode::Conflict
            }
            ModelStateError::LegacyCodec => ErrorCode::Unavailable,
            ModelStateError::Capacity => ErrorCode::LimitExceeded,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}

export!(Pack);

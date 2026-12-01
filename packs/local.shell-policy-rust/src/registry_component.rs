//! Typed Registry Pack ABI for sealed Shell policy classification.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "registry-wit"],
    world: "local:shell-policy/pack@1.0.0",
    generate_all,
});

use exports::local::shell_policy::data::Guest;
use tobkiri::core::types::{Error as CoreError, ErrorCode};

struct Pack;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), CoreError> {
        Ok(())
    }

    fn shutdown() {}
}

impl Guest for Pack {
    fn classify(input: String) -> Result<String, CoreError> {
        crate::invoke(crate::OPERATION, &input).map_err(|error| CoreError {
            code: if input.len() > crate::INPUT_LIMIT {
                ErrorCode::LimitExceeded
            } else {
                ErrorCode::Invalid
            },
            message: error.to_string(),
        })
    }
}

export!(Pack);

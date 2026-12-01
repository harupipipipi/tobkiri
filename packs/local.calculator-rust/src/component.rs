//! Core lifecycle and the pure Calculator operation.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "wit"],
    world: "local:calculator/pack@1.0.0",
    generate_all,
});

use tobkiri::core::types::{Error, ErrorCode};

struct Pack;

pub(crate) use local::calculator::platform::power as platform_power;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), Error> {
        Ok(())
    }

    fn shutdown() {}
}

impl exports::local::calculator::calculator::Guest for Pack {
    fn evaluate(input: String) -> Result<String, Error> {
        crate::invoke(&input).map_err(invalid)
    }

    fn validate(expression: String) -> Result<(), Error> {
        crate::validate(&expression).map_err(invalid)
    }
}

fn invalid(error: crate::CalculatorError) -> Error {
    Error {
        code: ErrorCode::Invalid,
        message: error.to_string(),
    }
}

export!(Pack);

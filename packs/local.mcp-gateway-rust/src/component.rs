//! Typed entry points for MCP Gateway data processing.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "wit"],
    world: "local:mcp-gateway/pack@1.0.0",
    generate_all,
});

use exports::local::mcp_gateway::data::Guest;
use tobkiri::core::types::{Error, ErrorCode};

struct Pack;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), Error> {
        Ok(())
    }

    fn shutdown() {}
}

impl Guest for Pack {
    fn prepare_call(input: String) -> Result<String, Error> {
        crate::prepare_call(&input).map_err(to_core_error)
    }

    fn project_result(input: String) -> Result<String, Error> {
        crate::project_result(&input).map_err(to_core_error)
    }
}

fn to_core_error(error: crate::GatewayError) -> Error {
    Error {
        code: if error.is_limit() {
            ErrorCode::LimitExceeded
        } else {
            ErrorCode::Invalid
        },
        message: error.to_string(),
    }
}

export!(Pack);

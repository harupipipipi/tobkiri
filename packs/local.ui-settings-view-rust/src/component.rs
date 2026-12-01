//! Fixed no-WASI WIT exports for the Settings/Catalog projection.

wit_bindgen::generate!({
    path: ["../../crates/tobkiri-wit/wit/core-v1-2/core.wit", "wit"],
    world: "local:ui-settings-view/pack@1.0.0",
    generate_all,
});

use crate::SettingsViewError;
use tobkiri::core::types::{Error, ErrorCode};

struct Pack;

impl exports::tobkiri::core::lifecycle::Guest for Pack {
    fn init(_config: String) -> Result<(), Error> {
        Ok(())
    }

    fn shutdown() {}
}

impl exports::local::ui_settings_view::source::Guest for Pack {
    fn project(
        catalog: bool,
        document: Option<String>,
        presentation: String,
    ) -> Result<String, Error> {
        crate::project(catalog, document.as_deref(), &presentation).map_err(Error::from)
    }
}

impl From<SettingsViewError> for Error {
    fn from(error: SettingsViewError) -> Self {
        let code = match error {
            SettingsViewError::Invalid(_) => ErrorCode::Invalid,
            SettingsViewError::Unavailable(_) => ErrorCode::Unavailable,
            SettingsViewError::LimitExceeded => ErrorCode::LimitExceeded,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}

export!(Pack);

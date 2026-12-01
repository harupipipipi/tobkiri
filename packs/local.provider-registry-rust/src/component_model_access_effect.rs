//! Private pure validation of the original model-access PendingEffect DATA.

use super::{
    Pack, boundary_error,
    exports::local::provider_registry::legacy_model_access_effect,
    tobkiri::core::types::{Error, ErrorCode},
};
use crate::model_access_effect::{ModelAccessEffectError, model_access_execute_payload};
use tobkiri_canon::{Variant, parse};

const MAX_ENVELOPE_BYTES: usize = 1024 * 1024;

impl legacy_model_access_effect::Guest for Pack {
    fn validate_pending_effect(request: String, plan: String) -> Result<String, Error> {
        if request.len() > MAX_ENVELOPE_BYTES || plan.len() > MAX_ENVELOPE_BYTES {
            return Err(boundary_error(
                ErrorCode::LimitExceeded,
                "model-access-effect-input-limit",
            ));
        }
        // Parse the original numeric domain before the existing validator
        // reaches its strict digest checks. In particular, a request bool can
        // equal an integer plan revision, whereas canonical float DATA fails
        // only when the original validator attempts that digest.
        let request =
            parse(request.as_bytes(), Variant::LegacyFloat).map_err(|_| canonical_error())?;
        let plan = parse(plan.as_bytes(), Variant::LegacyFloat).map_err(|_| canonical_error())?;
        model_access_execute_payload(&request, &plan).map_err(|error| match error {
            ModelAccessEffectError::InvalidPlan => {
                boundary_error(ErrorCode::Invalid, "model-access-effect-invalid")
            }
            ModelAccessEffectError::Canonical(_) => canonical_error(),
        })?;
        // The caller retains its exact borrowed request and plan. This export
        // supplies validation DATA only, never replacement documents or grants.
        Ok("true".into())
    }
}

fn canonical_error() -> Error {
    boundary_error(ErrorCode::Invalid, "model-access-effect-canonical")
}

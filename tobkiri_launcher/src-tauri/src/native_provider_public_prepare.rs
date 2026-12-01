//! Closed public-only DATA decoding inside the original funded native job.
//!
//! The authenticated Python owner validates the complete key-bearing request
//! first and supplies its original digest. This decoder accepts no credential
//! fields, reconstructs no digest and supplies no execution/approval authority.

use std::sync::Arc;

use anyhow::{ensure, Result};
use tobkiri_core::{AllocationBudget, AllocationError, CoreRef, CoreValue};

use super::SavedOrchestrationStepError::{Capacity, Invalid};

pub(super) const INPUT_LIMIT: usize = 16 * 1024;

/// Translate closed snake-case wire fields once into the exact public WIT record.
/// Child values and the exact original digest retain their funded graph owner.
pub(super) fn decode(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<(CoreValue, CoreValue)> {
    ensure!(!input.is_empty(), Invalid);
    ensure!(input.len() <= INPUT_LIMIT, Capacity);
    let json_error = |error| match error {
        AllocationError::Invalid | AllocationError::Depth => Invalid.into(),
        AllocationError::Unavailable => anyhow::Error::from(error),
        _ => Capacity.into(),
    };
    let envelope = CoreValue::parse_guest(input, budget).map_err(json_error)?;
    let fields = envelope.object().ok_or(Invalid)?;
    ensure!(
        fields.len() == 2
            && fields
                .iter()
                .all(|(key, _)| matches!(key, "request" | "request_digest")),
        Invalid
    );
    let digest = envelope.get_key("request_digest").ok_or(Invalid)?;
    let text = digest.as_str().ok_or(Invalid)?;
    ensure!(
        text.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }),
        Invalid
    );
    let request = envelope.get_key("request").ok_or(Invalid)?;
    let fields = request.object().ok_or(Invalid)?;
    const NAMES: [(&str, &str); 6] = [
        ("connection_name", "connection-name"),
        ("protocol", "protocol"),
        ("endpoint", "endpoint"),
        ("catalog_provider_id", "catalog-provider-id"),
        ("display_name", "display-name"),
        ("capabilities", "capabilities"),
    ];
    ensure!(
        fields.len() >= 3
            && fields.len() <= NAMES.len()
            && fields
                .iter()
                .all(|(key, _)| NAMES.iter().any(|(wire, _)| key == *wire)),
        Invalid
    );
    for (name, _) in &NAMES[..3] {
        ensure!(
            request
                .get_key(name)
                .is_some_and(|value| value.as_str().is_some()),
            Invalid
        );
    }
    ensure!(
        request.get_key("protocol").is_some_and(|value| {
            matches!(value.as_str(), Some("openai-compatible" | "anthropic"))
        }),
        Invalid
    );
    for name in ["catalog_provider_id", "display_name"] {
        ensure!(
            request
                .get_key(name)
                .is_none_or(|value| value.as_str().is_some()),
            Invalid
        );
    }
    if let Some(capabilities) = request.get_key("capabilities") {
        let CoreRef::Arr(items) = capabilities.inspect() else {
            return Err(Invalid.into());
        };
        ensure!((1..=4).contains(&items.len()), Invalid);
        ensure!(items.iter().all(|value| value.as_str().is_some()), Invalid);
    }
    let translated = CoreValue::object_shared(
        NAMES.into_iter().map(|(wire, wit)| {
            request.get_key(wire).map_or_else(
                || CoreValue::null(budget).map(|value| (wit, value)),
                |value| Ok((wit, value)),
            )
        }),
        budget,
    )
    .map_err(json_error)?;
    Ok((translated, digest))
}

#[cfg(test)]
#[path = "native_provider_public_prepare/tests.rs"]
mod tests;

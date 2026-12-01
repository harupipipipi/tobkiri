//! Borrow the original Model Access DATA without decoding numeric values.
//!
//! The owning native job reserves the entire body before receiving it and
//! retains that reservation through validation. Neither this envelope nor its
//! result grants approval, a Provider port, or permission to apply the effect.

use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::SavedOrchestrationStepError::{Capacity, Invalid};

pub(super) const DOCUMENT_LIMIT: usize = 1024 * 1024;
pub(super) const INPUT_LIMIT: usize = 2 * DOCUMENT_LIMIT + 64;
pub(super) const VALID: &[u8] = br#"{"valid":true}"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload<'a> {
    #[serde(borrow)]
    request: &'a RawValue,
    #[serde(borrow)]
    plan: &'a RawValue,
}

impl Payload<'_> {
    pub(super) fn request(&self) -> &str {
        self.request.get()
    }

    pub(super) fn plan(&self) -> &str {
        self.plan.get()
    }
}

/// Only inspect the two outer object boundaries. The verified Wasm validator
/// owns Python-compatible numbers, equality, scope and canonical digests.
pub(super) fn decode(input: &[u8]) -> Result<Payload<'_>> {
    ensure!(!input.is_empty(), Invalid);
    ensure!(input.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        input.iter().copied().find(|byte| !byte.is_ascii_whitespace()) == Some(b'{'),
        Invalid
    );
    let payload: Payload<'_> = serde_json::from_slice(input).map_err(|_| Invalid)?;
    for value in [payload.request(), payload.plan()] {
        ensure!(value.starts_with('{'), Invalid);
        ensure!(value.len() <= DOCUMENT_LIMIT, Capacity);
    }
    Ok(payload)
}

#[cfg(test)]
#[path = "native_model_access_effect_validation/tests.rs"]
mod tests;

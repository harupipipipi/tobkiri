//! Synchronous observation of the original approval reviewer's model settings.

use crate::original_frontend_settings::{SETTINGS_DIRECTORY, check_current};
use anyhow::Result;
use ordered_python_compat::{CodecError, pystrip, select_python_json_fields};
use std::path::Path;
use tobkiri_gate::{CapacityKind, NativeSetupInvocation, NativeSetupReservation};
use tobkiri_store::{DataRoot, StoreError};

#[cfg(test)]
mod tests;

// The Store reads at most 1 MiB. The scanner keeps a bounded metadata stack
// and one token at a time. Temporary model decoding and the selected string
// are covered here too. The decision borrows these buffers and returns a bool.
const OBSERVATION_BYTES: u64 = 8 * 1024 * 1024;

/// A failure of the saved configuration observation before it can be compared.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalReviewerConfigurationError {
    /// The primary document is malformed.
    #[error("the original reviewer settings document is corrupt")]
    Corrupt,
    /// The revision is present and is not an exact nonnegative integer.
    #[error("the original reviewer settings revision is invalid")]
    InvalidRevision,
    /// The original document exceeds the native compatibility envelope.
    #[error("the original reviewer settings require the legacy codec")]
    RequiresLegacyCodec,
}

/// A prepared local observation for the native approval owner.
///
/// Prepare this with the already verified Settings owner's data root and
/// active invocation before entering an approval transaction. Each decision
/// reads the fixed primary path synchronously with its prepaid reservation.
pub struct OriginalReviewerConfigurationGuard {
    root: DataRoot,
    invocation: NativeSetupInvocation,
    _observation_funding: NativeSetupReservation,
}

impl OriginalReviewerConfigurationGuard {
    /// Prepay the working memory without accessing the settings document.
    pub fn prepare(root: &DataRoot, invocation: &NativeSetupInvocation) -> Result<Self> {
        let funding = invocation.reserve(CapacityKind::Runtime, OBSERVATION_BYTES)?;
        Ok(Self {
            root: root.clone(),
            invocation: invocation.clone(),
            _observation_funding: funding,
        })
    }

    /// Check the selected model and exact decimal revision against the live document.
    pub fn matches(
        &mut self,
        model_reference: &str,
        revision: &str,
        assert_current: impl Fn() -> Result<()>,
    ) -> Result<bool> {
        self.inspect(assert_current, |observation| {
            observation.model.as_deref().map(pystrip) == Some(model_reference)
                && observation.revision == revision
        })
    }

    /// Report whether the saved settings contain a nonempty selection for agent mode.
    pub fn has_selection(&mut self, assert_current: impl Fn() -> Result<()>) -> Result<bool> {
        self.inspect(assert_current, |observation| {
            observation
                .model
                .as_deref()
                .is_none_or(|model| !pystrip(model).is_empty())
        })
    }

    fn inspect(
        &mut self,
        assert_current: impl Fn() -> Result<()>,
        decide: impl FnOnce(Observation<'_>) -> bool,
    ) -> Result<bool> {
        let deadline = self.invocation.deadline()?;
        let check = || {
            self.invocation.allocation_domain()?;
            check_current(deadline, &assert_current)
        };
        check()?;
        let primary = self
            .root
            .read_original_frontend_settings(Path::new(SETTINGS_DIRECTORY))
            .map_err(|error| match error {
                StoreError::Quota => OriginalReviewerConfigurationError::RequiresLegacyCodec.into(),
                error => anyhow::Error::from(error),
            })?;
        let document = primary.as_deref().unwrap_or(b"{}");
        let decision = decide(decode_observation(document)?);
        check()?;
        Ok(decision)
    }
}

struct Observation<'a> {
    // A saved Python string with a lone surrogate is nonempty, but cannot
    // equal a Unicode scalar string captured as a verified Rust model ID.
    model: Option<String>,
    revision: &'a str,
}

fn decode_observation(document: &[u8]) -> Result<Observation<'_>> {
    use OriginalReviewerConfigurationError::{Corrupt, InvalidRevision, RequiresLegacyCodec};

    let document = std::str::from_utf8(document).map_err(|_| Corrupt)?;
    let [revision, selection] = select_python_json_fields(
        document,
        [
            &["_settings_revision"],
            &["tools", "approval_reviewer_model"],
        ],
    )
    .map_err(|error| match error {
        CodecError::ByteLimit | CodecError::NodeLimit => RequiresLegacyCodec.into(),
        CodecError::Invalid | CodecError::IntegerLimit | CodecError::NonFinite => Corrupt.into(),
        CodecError::Resource => anyhow::Error::from(error),
    })?;
    let revision = match revision {
        None | Some("-0") => "0",
        Some(digits) if digits.bytes().all(|byte| byte.is_ascii_digit()) => digits,
        _ => return Err(InvalidRevision.into()),
    };
    let model = match selection {
        Some(token) if token.starts_with('"') => {
            // The scanner validated the Python JSON token. At this point a
            // valid Python string outside Serde's scalar domain has a surrogate.
            serde_json::from_str::<String>(token).ok()
        }
        _ => Some(String::new()),
    };
    Ok(Observation { model, revision })
}

//! Funded public DATA and pre-clock compatibility for remote publication.

use std::sync::Arc;

use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use tobkiri_core::{AllocationBudget, CoreBuffer, CoreValue, NativeArtifactError};

use super::{
    quoted_legacy_json_size,
    SavedOrchestrationStepError::{Capacity, Invalid},
};

// The existing remote Pack DATA/proposal boundary; larger callers select the
// original owner before START rather than admitting a larger native budget.
pub(super) const INPUT_LIMIT: usize = 1024 * 1024;
pub(super) const SAVED: &[u8] = br#"{"saved":true}"#;
const PROPOSAL_PREFIX: &[u8] = br#"{"document":"#;
const PROPOSAL_SUFFIX: &[u8] = br#","owner_result":"{}"}"#;

#[derive(Debug)]
pub(super) struct PreclockOwnerRequired;

impl std::fmt::Display for PreclockOwnerRequired {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("remote Provider publication requires its original owner before clock")
    }
}
impl std::error::Error for PreclockOwnerRequired {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    #[serde(borrow)]
    prepared_record: &'a RawValue,
    #[serde(borrow)]
    credential_handle: &'a RawValue,
    #[serde(borrow)]
    expected_revision: &'a RawValue,
}

pub(super) struct Payload<'a> {
    pub(super) prepared_record: &'a str,
    pub(super) credential_handle: CoreValue,
    pub(super) expected_revision: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerResult<'a> {
    action: &'a str,
    #[serde(borrow)]
    provider: &'a RawValue,
    #[serde(borrow, rename = "store_revision")]
    _store_revision: &'a RawValue,
}

pub(super) fn decode<'a>(
    input: &'a [u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Payload<'a>> {
    ensure!(!input.is_empty(), Invalid);
    ensure!(input.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        input
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(b'{'),
        Invalid
    );
    let input: Envelope<'_> = serde_json::from_slice(input).map_err(|_| Invalid)?;
    ensure!(input.prepared_record.get().starts_with('{'), Invalid);
    // Only the handle is decoded; its allocation belongs to the current graph.
    // The public record and original revision retain their exact JSON numbers.
    let handle = CoreValue::parse_guest(input.credential_handle.get().as_bytes(), budget)?;
    ensure!(handle.as_str().is_some(), Invalid);
    Ok(Payload {
        prepared_record: input.prepared_record.get(),
        credential_handle: handle,
        expected_revision: input.expected_revision.get(),
    })
}

/// Call only on the direct locked read, before invoking the stage export.
pub(super) fn before_stage_read_error(error: NativeArtifactError) -> anyhow::Error {
    if matches!(
        error,
        NativeArtifactError::ProviderRegistryLimitBeforePublish
    ) {
        PreclockOwnerRequired.into()
    } else {
        error.into()
    }
}

/// Conservatively decline snapshots that already exceed the existing complete
/// proposal carrier when quoted. This selects compatibility before Wasm/clock;
/// it does not claim every smaller transformed proposal fits or avoids traps.
pub(super) fn check_document_capacity(document: Option<&[u8]>) -> Result<()> {
    let Some(document) = document else {
        return Ok(());
    };
    let length = quoted_legacy_json_size(document)
        .and_then(|length| length.checked_add(PROPOSAL_PREFIX.len() + PROPOSAL_SUFFIX.len()));
    ensure!(
        length.is_some_and(|length| length <= INPUT_LIMIT),
        PreclockOwnerRequired
    );
    Ok(())
}

/// The verified Guest returns opaque original owner/document strings. Only
/// the local replacement is retained; no Registry or handle data leaves IPC.
pub(super) fn replacement(
    staged: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    ensure!(
        staged.object().is_some_and(|fields| fields.len() == 2),
        Invalid
    );
    let owner = staged.get_key("owner_result").ok_or(Invalid)?;
    let owner = owner.as_str().ok_or(Invalid)?;
    let owner: OwnerResult<'_> = serde_json::from_str(owner).map_err(|_| Invalid)?;
    ensure!(
        owner.action == "saved" && owner.provider.get().starts_with('{'),
        Invalid
    );
    let document = staged.get_key("document").ok_or(Invalid)?;
    let document = document.as_str().ok_or(Invalid)?;
    ensure!(document.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        document.starts_with('{') && document.ends_with("}\n"),
        Invalid
    );
    let parsed: &RawValue = serde_json::from_str(document).map_err(|_| Invalid)?;
    ensure!(parsed.get().starts_with('{'), Invalid);
    Ok(CoreBuffer::copy_from(document.as_bytes(), budget)?)
}

#[cfg(test)]
#[path = "native_provider_remote_publication/tests.rs"]
mod tests;

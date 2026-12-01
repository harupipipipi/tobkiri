//! Funded Model Access DATA and the original policy CAS owner result.

use std::sync::Arc;

use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use tobkiri_core::{AllocationBudget, CoreBuffer, CoreValue, NativeArtifactError};

use super::{
    quoted_legacy_json_size, PreparedReply,
    SavedOrchestrationStepError::{Capacity, Invalid},
};

pub(super) const INPUT_LIMIT: usize = 1024 * 1024;
pub(super) const REPLY_LIMIT: usize = INPUT_LIMIT;
const OWNER_FRAME: &[u8] =
    br#"{\"provider_instance_id\":\"\",\"profile_id\":\"\",\"model_access\":,\"store_revision\":9007199254740992.0}"#;

#[derive(Debug)]
pub(super) struct PreclockOwnerRequired;

impl std::fmt::Display for PreclockOwnerRequired {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Model Access publication requires its original owner before clock")
    }
}

impl std::error::Error for PreclockOwnerRequired {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    provider_instance_id: &'a str,
    #[serde(borrow)]
    policy: &'a RawValue,
    #[serde(borrow)]
    expected_revision: &'a RawValue,
}

pub(super) struct Payload<'a> {
    pub(super) provider_instance_id: &'a str,
    pub(super) policy: &'a str,
    pub(super) expected_revision: &'a str,
}

pub(super) fn decode(input: &[u8]) -> Result<Payload<'_>> {
    ensure!(!input.is_empty(), Invalid);
    ensure!(input.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        input.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        Invalid
    );
    let input: Envelope<'_> = serde_json::from_slice(input).map_err(|_| Invalid)?;
    ensure!(input.policy.get().starts_with('{'), Invalid);
    Ok(Payload {
        provider_instance_id: input.provider_instance_id,
        policy: input.policy.get(),
        expected_revision: input.expected_revision.get(),
    })
}

/// Use the compatibility tag solely for a bound on the direct locked read.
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

pub(super) fn check_document_capacity(
    document: Option<&[u8]>,
    profile: &str,
    payload: &Payload<'_>,
) -> Result<()> {
    // Keep space for the original document and both policy copies in the
    // escaped proposal. This can decline a case before borrowing the clock.
    let reservation = || {
        let document = quoted_legacy_json_size(document.unwrap_or_default())?;
        let policy = quoted_legacy_json_size(payload.policy.as_bytes())?.checked_mul(2)?;
        document
            .checked_add(policy)?
            .checked_add(payload.provider_instance_id.len())?
            .checked_add(profile.len())?
            .checked_add(OWNER_FRAME.len() + br#"{"document":,"owner_result":""}"#.len())
    };
    ensure!(
        reservation().is_some_and(|size| size <= REPLY_LIMIT),
        PreclockOwnerRequired
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerResult<'a> {
    provider_instance_id: &'a str,
    profile_id: &'a str,
    #[serde(borrow)]
    model_access: &'a RawValue,
    #[serde(borrow)]
    store_revision: &'a RawValue,
}

fn owner_result(raw: &[u8]) -> Result<OwnerResult<'_>> {
    ensure!(raw.len() <= REPLY_LIMIT, Capacity);
    ensure!(
        raw.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        Invalid
    );
    let owner: OwnerResult<'_> = serde_json::from_slice(raw).map_err(|_| Invalid)?;
    ensure!(owner.model_access.get().starts_with('{'), Invalid);
    ensure!(
        matches!(
            owner.store_revision.get().as_bytes().first(),
            Some(b'-' | b'0'..=b'9')
        ),
        Invalid
    );
    Ok(owner)
}

pub(super) fn validate_owner_result(raw: &[u8]) -> Result<()> {
    owner_result(raw).map(|_| ())
}

pub(super) fn replacement(
    staged: CoreValue,
    profile: &str,
    provider: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    ensure!(
        staged.object().is_some_and(|fields| fields.len() == 2),
        Invalid
    );
    let owner_value = staged.get_key("owner_result").ok_or(Invalid)?;
    let raw = owner_value.as_str().ok_or(Invalid)?;
    let owner = owner_result(raw.as_bytes())?;
    ensure!(
        owner.profile_id == profile && owner.provider_instance_id == provider,
        Invalid
    );

    let document_value = staged.get_key("document").ok_or(Invalid)?;
    let document = document_value.as_str().ok_or(Invalid)?;
    ensure!(document.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        document.starts_with('{') && document.ends_with("}\n"),
        Invalid
    );
    serde_json::from_str::<&RawValue>(document).map_err(|_| Invalid)?;
    Ok(PreparedReply {
        wire: CoreBuffer::copy_from(raw.as_bytes(), budget)?,
        document: Some(CoreBuffer::copy_from(document.as_bytes(), budget)?),
        projected_local_chat: false,
    })
}

#[cfg(test)]
#[path = "native_model_access_publication/tests.rs"]
mod tests;

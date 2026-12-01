//! Opaque original Conversation title DATA and pre-clock compatibility selection.

use std::sync::Arc;

use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use tobkiri_core::{AllocationBudget, CoreBuffer, CoreValue, NativeArtifactError};

use super::{
    quoted_legacy_json_size, PreparedReply,
    SavedOrchestrationStepError::{Capacity, Invalid},
};

// Reuse the existing funded DATA/proposal carrier; this is not a new Store cap.
pub(super) const INPUT_LIMIT: usize = 1024 * 1024;
pub(super) const REPLY_LIMIT: usize = INPUT_LIMIT;

#[derive(Debug)]
pub(super) struct PreclockOwnerRequired;
impl std::fmt::Display for PreclockOwnerRequired {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Conversation title requires its original owner before clock")
    }
}
impl std::error::Error for PreclockOwnerRequired {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<'a> {
    #[serde(borrow)]
    conversation_id: &'a RawValue,
    #[serde(borrow)]
    expected_conversation_revision: &'a RawValue,
    #[serde(borrow)]
    patch: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Patch<'a> {
    #[serde(borrow, rename = "title")]
    _title: &'a RawValue,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerResult<'a> {
    action: &'a str,
    #[serde(borrow)]
    conversation: &'a RawValue,
    #[serde(borrow)]
    store_revision: &'a RawValue,
}

fn integer(raw: &str) -> bool {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) struct Payload<'a> {
    pub(super) request: &'a str,
    pub(super) title: &'a str,
}

pub(super) fn decode(input: &[u8]) -> Result<Payload<'_>> {
    ensure!(!input.is_empty(), Invalid);
    ensure!(input.len() <= INPUT_LIMIT, Capacity);
    ensure!(
        input.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        Invalid
    );
    let request: Request<'_> = serde_json::from_slice(input).map_err(|_| Invalid)?;
    ensure!(request.patch.get().starts_with('{'), Invalid);
    let patch: Patch<'_> = serde_json::from_str(request.patch.get()).map_err(|_| Invalid)?;
    ensure!(request.conversation_id.get().starts_with('"'), Invalid);
    ensure!(
        integer(request.expected_conversation_revision.get()),
        Invalid
    );
    // Retain the exact revision, arbitrary JSON title, and original spelling.
    Ok(Payload {
        request: std::str::from_utf8(input).map_err(|_| Invalid)?,
        title: patch._title.get(),
    })
}

/// Only the direct original locked observation may mint this compatibility tag.
pub(super) fn before_stage_read_error(error: NativeArtifactError) -> anyhow::Error {
    if matches!(error, NativeArtifactError::ConversationLimitBeforePublish) {
        PreclockOwnerRequired.into()
    } else {
        error.into()
    }
}

fn proposal_reservation(document: &[u8], title: &[u8]) -> Option<usize> {
    // Reserve both replacement/owner copies of the observed snapshot and the
    // requested title, plus the complete owner and outer proposal framing.
    // This deliberately declines some otherwise eligible requests before clock.
    // It is not a guarantee of the transformed reply's size or execution cost.
    let observed = quoted_legacy_json_size(document)?.checked_mul(2)?;
    let requested = quoted_legacy_json_size(title)?.checked_mul(2)?;
    observed
        .checked_add(requested)?
        .checked_add(quoted_legacy_json_size(
            br#"{"action":"updated","conversation":{},"store_revision":0}"#,
        )?)?
        .checked_add(br#"{"next_document":,"owner_result":}"#.len())
}

pub(super) fn check_document_capacity(document: Option<&[u8]>, title: &[u8]) -> Result<()> {
    let document = document.ok_or(PreclockOwnerRequired)?;
    ensure!(
        proposal_reservation(document, title).is_some_and(|size| size <= REPLY_LIMIT),
        PreclockOwnerRequired
    );
    Ok(())
}

pub(super) fn validate_owner_result(raw: &[u8]) -> Result<()> {
    ensure!(raw.len() <= REPLY_LIMIT, Capacity);
    ensure!(
        raw.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        Invalid
    );
    let owner: OwnerResult<'_> = serde_json::from_slice(raw).map_err(|_| Invalid)?;
    ensure!(owner.action == "updated", Invalid);
    ensure!(owner.conversation.get().starts_with('{'), Invalid);
    ensure!(integer(owner.store_revision.get()), Invalid);
    Ok(())
}

pub(super) fn replacement(
    staged: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    ensure!(
        staged.object().is_some_and(|fields| fields.len() == 2),
        Invalid
    );
    let owner_value = staged.get_key("owner_result").ok_or(Invalid)?;
    let owner = owner_value.as_str().ok_or(Invalid)?;
    validate_owner_result(owner.as_bytes())?;
    let document_value = staged.get_key("next_document").ok_or(Invalid)?;
    let document = document_value.as_str().ok_or(Invalid)?;
    ensure!(document.len() <= INPUT_LIMIT, Capacity);
    let parsed: &RawValue = serde_json::from_str(document).map_err(|_| Invalid)?;
    ensure!(parsed.get().starts_with('{'), Invalid);
    Ok(PreparedReply {
        wire: CoreBuffer::copy_from(owner.as_bytes(), budget)?,
        document: Some(CoreBuffer::copy_from(document.as_bytes(), budget)?),
        projected_local_chat: false,
    })
}

#[cfg(test)]
#[path = "native_conversation_title_update/tests.rs"]
mod tests;

//! Funded wire data for the installed Full Calculator and the local mutation owner.

use super::{
    require_canonical_registry_input, NativeApplicationSources, SavedOrchestrationCaller,
    SavedOrchestrationStepError, VerifiedRegistryLaunch,
};
use crate::native_harness_bootstrap::launch_metadata::{
    reacquire_saved_calculator_pack, revalidate_calendar_saved_calculator,
    revalidate_incoming_saved_calculator, CALCULATOR_PORT, CALCULATOR_POWER_OPERATION,
    CALCULATOR_POWER_PORT,
};
use std::{path::Path, sync::Arc, time::Instant};

use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use tauri::AppHandle;
use tobkiri_core::{
    ids::{OpName, ProfileId, ShapeRef},
    AllocationBudget, CoreBuffer, Digest, NativeArtifactInspection,
};
use tobkiri_gate::NativeSetupReservation;
use tobkiri_harness_native::{
    invoke_original_saved_calculator_validation_port, invoke_original_saved_orchestration_port,
    OriginalAuthorityError, OriginalAuthorityOwner, OriginalSavedCalculatorRequest,
    OriginalSavedCalculatorSettlement,
};

const INPUT_LIMIT: usize = 448 * 1024;
const VALIDATION_INPUT_LIMIT: usize = 2048;
const VALIDATION_MESSAGE_LIMIT: usize = 128;
pub(crate) const VALIDATION_REPLY_LIMIT: usize = VALIDATION_MESSAGE_LIMIT + br#"{"error":""}"#.len();
pub(crate) const REPLY_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SavedCalculatorPhase {
    #[default]
    Settle,
    Evaluate,
    Validate,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SavedCalculatorCaller {
    #[default]
    Ordinary,
    SideChat,
    Calendar,
    CalendarManual,
    CalendarStatus,
    IncomingOrdinary,
    IncomingCalendar,
    IncomingCalendarManual,
}

impl SavedCalculatorCaller {
    fn calendar_role(self) -> Option<SavedOrchestrationCaller> {
        match self {
            Self::Calendar | Self::IncomingCalendar => Some(SavedOrchestrationCaller::Calendar),
            Self::CalendarManual | Self::IncomingCalendarManual => {
                Some(SavedOrchestrationCaller::CalendarManual)
            }
            Self::CalendarStatus => Some(SavedOrchestrationCaller::CalendarStatus),
            Self::Ordinary | Self::SideChat | Self::IncomingOrdinary => None,
        }
    }

    fn is_incoming(self) -> bool {
        matches!(
            self,
            Self::IncomingOrdinary | Self::IncomingCalendar | Self::IncomingCalendarManual
        )
    }
}

impl SavedCalculatorPhase {
    pub(crate) fn has_launch_proof(
        self,
        caller: SavedCalculatorCaller,
        proof: &VerifiedRegistryLaunch,
    ) -> bool {
        match (self, caller) {
            (Self::Settle, SavedCalculatorCaller::Ordinary) => proof.permits_saved_calculator(),
            (Self::Settle, _) => false,
            (_, SavedCalculatorCaller::Ordinary) => proof.saved_calculator_manifest_sha256().is_some(),
            (_, SavedCalculatorCaller::SideChat) => proof.permits_side_chat_saved_calculator(),
            (_, SavedCalculatorCaller::IncomingOrdinary) => {
                proof.permits_incoming_ordinary_saved_calculator()
            }
            (_, caller) => caller.calendar_role().is_some_and(|role| {
                if caller.is_incoming() {
                    proof.permits_incoming_calendar_saved_calculator(role)
                } else {
                    proof.permits_calendar_saved_calculator(role)
                }
            }),
        }
    }

    pub(crate) fn check_input_size(self, bytes: usize) -> Result<()> {
        ensure!(bytes != 0, SavedOrchestrationStepError::Invalid);
        let limit = if self == Self::Validate {
            VALIDATION_INPUT_LIMIT
        } else {
            INPUT_LIMIT
        };
        ensure!(bytes <= limit, SavedOrchestrationStepError::Capacity);
        Ok(())
    }
}

/// Check the fixed tool-result document before it leaves the admitted worker.
pub(crate) fn valid_evaluation_reply(output: &[u8]) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ToolResult<'a> {
        #[serde(borrow)]
        result: &'a RawValue,
        #[serde(rename = "is_error")]
        _is_error: bool,
        #[serde(borrow)]
        widget: &'a RawValue,
    }
    serde_json::from_slice::<ToolResult<'_>>(output)
        .is_ok_and(|value| value.result.get().starts_with('"') && value.widget.get() == "null")
}

/// Validate or evaluate admitted DATA in the original Store using the shipped Pack.
pub(crate) async fn run_read_only(
    inspection: &mut NativeArtifactInspection<NativeApplicationSources>,
    proof: &VerifiedRegistryLaunch,
    checkpoint: &impl Fn() -> Result<()>,
    revalidate: &impl Fn() -> Result<()>,
    deadline: Instant,
    phase: SavedCalculatorPhase,
    caller: SavedCalculatorCaller,
    (input, funding): (Vec<u8>, NativeSetupReservation),
) -> Result<CoreBuffer> {
    revalidate()?;
    ensure!(
        phase.has_launch_proof(caller, proof),
        "admitted launch has no Calculator proof for this caller"
    );
    let graph = inspection.allocation_budget()?.clone();
    phase.check_input_size(input.len())?;
    let operation = match phase {
        SavedCalculatorPhase::Validate => "validate",
        SavedCalculatorPhase::Evaluate => {
            require_canonical_registry_input(&input, &graph)?;
            "evaluate"
        }
        SavedCalculatorPhase::Settle => {
            return Err(SavedOrchestrationStepError::Invalid.into());
        }
    };
    if let Some(role) = caller.calendar_role() {
        revalidate_calendar_saved_calculator(inspection, proof, role, checkpoint)?;
    }
    if caller.is_incoming() {
        revalidate_incoming_saved_calculator(inspection, proof, checkpoint)?;
    }
    let pack = reacquire_saved_calculator_pack(inspection, proof, checkpoint)?;
    revalidate()?;
    let profile = ProfileId::parse(&proof.identity.profile_id)?;
    let shape = ShapeRef::parse(CALCULATOR_PORT)?;
    let operation = OpName::parse(operation)?;
    let power_port = ShapeRef::parse(CALCULATOR_POWER_PORT)?;
    let power = OpName::parse(CALCULATOR_POWER_OPERATION)?;
    let port = inspection
        .prepare_declared_platform_power_port(
            &pack,
            (&shape, &operation),
            (&power_port, &power),
            &profile,
            deadline,
        )
        .await?;
    revalidate()?;
    if phase == SavedCalculatorPhase::Validate {
        let error = invoke_original_saved_calculator_validation_port(port, input, funding).await?;
        revalidate()?;
        return encode_validation_reply(error.as_ref().map(|text| text.as_str()), &graph);
    }
    let output = invoke_original_saved_orchestration_port(port, input, funding).await?;
    revalidate()?;
    let output = output.as_str().as_bytes();
    ensure!(
        output.len() <= REPLY_LIMIT,
        SavedOrchestrationStepError::Capacity
    );
    ensure!(
        valid_evaluation_reply(output),
        "saved Calculator result differs from its tool contract"
    );
    Ok(CoreBuffer::copy_from(output, &graph).map_err(|_| SavedOrchestrationStepError::Capacity)?)
}

pub(crate) fn valid_validation_reply(output: &[u8]) -> bool {
    output == br#"{"error":null}"#
        || output
            .strip_prefix(br#"{"error":""#)
            .and_then(|message| message.strip_suffix(br#""}"#))
            .is_some_and(valid_validation_message)
}

fn valid_validation_message(message: &[u8]) -> bool {
    !message.is_empty()
        && message.len() <= VALIDATION_MESSAGE_LIMIT
        && message
            .iter()
            .all(|byte| byte.is_ascii_alphabetic() || *byte == b' ')
}

fn encode_validation_reply(
    error: Option<&str>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    let Some(error) = error else {
        return Ok(CoreBuffer::copy_from(br#"{"error":null}"#, budget)
            .map_err(|_| SavedOrchestrationStepError::Capacity)?);
    };
    let error = error.as_bytes();
    ensure!(
        valid_validation_message(error),
        "saved Calculator validation differs from its error contract"
    );
    let prefix = br#"{"error":""#;
    let suffix = br#""}"#;
    let end = prefix.len() + error.len();
    Ok(CoreBuffer::write_exact(end + suffix.len(), budget, |output| {
        output[..prefix.len()].copy_from_slice(prefix);
        output[prefix.len()..end].copy_from_slice(error);
        output[end..].copy_from_slice(suffix);
        Ok(())
    })?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body<'a> {
    approval_capture_digest: &'a str,
    approval_request_digest: &'a str,
    approval_request_id: &'a str,
    #[serde(borrow)]
    approval_scope: &'a RawValue,
    #[serde(borrow)]
    operation: &'a RawValue,
    selection_id: &'a str,
}

pub(super) fn parse(bytes: &[u8]) -> Result<OriginalSavedCalculatorRequest<'_>> {
    SavedCalculatorPhase::Settle.check_input_size(bytes.len())?;
    let body: Body<'_> =
        serde_json::from_slice(bytes).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    ensure!(
        body.approval_capture_digest.parse::<Digest>().is_ok()
            && body.approval_request_digest.parse::<Digest>().is_ok()
            && valid_id(body.approval_request_id)
            && body
                .selection_id
                .strip_prefix("action-approval-policy-selection-v1-")
                .is_some_and(|suffix| suffix.len() == 64
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
            && body.approval_scope.get().starts_with('{')
            && body.operation.get().starts_with('{'),
        SavedOrchestrationStepError::Invalid
    );
    Ok(OriginalSavedCalculatorRequest {
        approval_capture_digest: body.approval_capture_digest,
        approval_request_digest: body.approval_request_digest,
        approval_request_id: body.approval_request_id,
        approval_scope_json: body.approval_scope.get().as_bytes(),
        operation_json: body.operation.get().as_bytes(),
        selection_id: body.selection_id,
    })
}

fn valid_id(id: &str) -> bool {
    (1..=255).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

pub(super) fn encode(
    receipt: &OriginalSavedCalculatorSettlement,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    let segments = [
        b"{\"grant_id\":\"".as_slice(),
        receipt.grant_id().as_bytes(),
        b"\",\"operation_capture_digest\":\"",
        receipt.operation_digest().as_str().as_bytes(),
        b"\",\"scope\":",
        receipt.scope_json(),
        b"}",
    ];
    let size = segments.iter().map(|part| part.len()).sum::<usize>();
    ensure!(
        size <= REPLY_LIMIT,
        "saved Calculator receipt exceeds its envelope"
    );
    Ok(CoreBuffer::write_exact(size, budget, |output| {
        let mut position = 0;
        for part in segments {
            let end = position + part.len();
            output[position..end].copy_from_slice(part);
            position = end;
        }
        Ok(())
    })?)
}

/// Borrow the managed App's Authority source only for this admitted worker.
/// The checkpoint uses launcher-local admission state and cancellation.
pub(super) struct Owner<'a, Check> {
    app: &'a AppHandle,
    checkpoint: &'a Check,
}

impl<'a, Check> Owner<'a, Check> {
    pub(super) fn new(app: &'a AppHandle, checkpoint: &'a Check) -> Self {
        Self { app, checkpoint }
    }
}

impl<Check: Fn() -> Result<()> + Sync> OriginalAuthorityOwner for Owner<'_, Check> {
    fn with_original_user_data<R>(
        &self,
        operation: impl FnOnce(&Path) -> R,
    ) -> std::result::Result<R, OriginalAuthorityError> {
        (self.checkpoint)().map_err(|_| OriginalAuthorityError::unavailable())?;
        crate::native_harness_host_inputs::with_original_authority_source(self.app, |inputs| {
            operation(inputs.internal_runtime_storage_parent())
        })
        .map_err(|_| OriginalAuthorityError::unavailable())
    }

    fn check_original_owner(&self) -> std::result::Result<(), OriginalAuthorityError> {
        (self.checkpoint)().map_err(|_| OriginalAuthorityError::unavailable())?;
        crate::native_harness_host_inputs::with_original_host_inputs(self.app, |_| ())
            .map_err(|_| OriginalAuthorityError::unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_calculator_retains_exact_raw_documents_and_does_not_accept_provider_inputs() {
        let digest = Digest::hash(b"captured");
        let body = serde_json::json!({
            "approval_capture_digest": digest.as_str(),
            "approval_request_digest": digest.as_str(),
            "approval_request_id": "approval:request",
            "approval_scope": { "capability": "operation.invoke" },
            "operation": { "expiry": 1e-7 },
            "selection_id": format!("action-approval-policy-selection-v1-{}", digest.hex()),
        });
        let encoded = serde_json::to_vec(&body).unwrap();
        let parsed = parse(&encoded).unwrap();
        assert_eq!(parsed.approval_request_id, "approval:request");
        assert_eq!(parsed.operation_json, br#"{"expiry":1e-7}"#);
        let mut changed = body;
        changed["provider_id"] = serde_json::json!("not a request field");
        assert!(parse(&serde_json::to_vec(&changed).unwrap()).is_err());
        changed.as_object_mut().unwrap().remove("provider_id");
        changed["operation"] = serde_json::json!("not an operation");
        assert!(parse(&serde_json::to_vec(&changed).unwrap()).is_err());
    }
}

//! Tracked Registry operations and the original saved local Provider effect.

use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Instant,
};

use anyhow::{anyhow, ensure, Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use tauri::{AppHandle, Manager};
use tobkiri_core::ids::{OpName, ProfileId, ShapeRef};
use tobkiri_core::{
    AllocationBudget, AllocationError, CoreBuffer, CoreError, CoreRef, CoreValue, Digest,
    LegacyConversationReadCandidate, LegacyConversationRecheck, LegacyRegistryRead,
    NativeArtifactError, NativeArtifactInspection, NativeRegistry,
    PreparedLegacyConversationRecheck, MAX_BYTES,
};
use tobkiri_gate::{CapacityKind, ControlKind, CoreCancellation};
pub(crate) use tobkiri_harness_native::SavedOrchestrationStepError;
use tobkiri_harness_native::{
    assert_original_scheduled_source_digest, begin_legacy_saved_turn_from_admitted_port,
    capture_legacy_saved_input_from_admitted_port, claim_legacy_saved_turn_from_admitted_port,
    compile_original_local_chat, execute_original_scheduled_source_ledger,
    invoke_original_saved_input_recover_port, invoke_original_saved_orchestration_port,
    invoke_original_saved_turn_begin_port, invoke_original_saved_turn_claim_port,
    invoke_original_saved_turn_port, invoke_original_saved_turn_read_port,
    observe_original_local_chat_policy, post_original_local_chat, project_original_local_chat,
    read_legacy_saved_input_from_admitted_port, read_legacy_saved_turn,
    settle_legacy_saved_turn_from_admitted_port, LegacyLocalChatSelection,
    LegacySavedTurnSettlementError, LegacySavedTurnSettlementRequest, LegacySavedTurnStartRequest,
    OriginalLocalChatCheck, OriginalLocalChatError, OriginalLocalChatPolicy,
    OriginalLocalChatRequest, OriginalProviderSnapshotRole, OriginalSavedInputIdentity,
    OriginalSavedInputOutcome, OriginalSavedInputProjection, OriginalSavedInputRow,
    OriginalSavedLocalChatRole, OriginalSavedTurnCheck, OriginalSavedTurnStartInput,
    OriginalSavedTurnStartOutcome, OriginalSavedTurnStartStep, OriginalScheduledLedgerOperation,
};
use tobkiri_store::{DataRoot, StoreError};
use tobkiri_wasm::{
    verify_legacy_provider_model_access_declaration, LegacyLocalChatHttpError, NativeDataIoError,
    LEGACY_LOCAL_CHAT_REQUEST_LIMIT,
};

use super::{
    caught,
    launch_metadata::{
        reacquire_ai_routing_pack, reacquire_application_presentation_pack,
        reacquire_conversation_append_pack_for, reacquire_conversation_complete_pack,
        reacquire_conversation_confirmation_pack, reacquire_conversation_list_pack,
        reacquire_conversation_read_pack, reacquire_failover_pack, reacquire_gateway_policy_pack,
        reacquire_gateway_result_pack, reacquire_linked_conversation_context_pack,
        reacquire_model_resolve_pack, reacquire_model_save_pack, reacquire_model_settings_pack,
        reacquire_provider_prepare_pack, reacquire_provider_snapshot_pack,
        reacquire_request_prepare_pack, reacquire_saved_input_pack,
        reacquire_saved_local_chat_adapter, reacquire_saved_orchestration_pack,
        reacquire_saved_receipt_pack, reacquire_stream_result_pack, reacquire_tool_intents_pack,
        reacquire_turn_read_pack, reacquire_turn_settlement_pack, reacquire_turn_start_pack_for,
        reacquire_usage_cost_pack, reacquire_workflow_messages_pack,
        saved_local_chat_dispatch_bundle, ApplicationPresentationRole, ConversationAppendCaller,
        ConversationReadCaller, SavedInputCaller, SavedOrchestrationCaller, SavedTurnStartCaller,
        SettlementCaller, VerifiedRegistryLaunch, AI_ROUTING_OPERATION, AI_ROUTING_SHAPE,
        FAILOVER_OPERATION, FAILOVER_SHAPE, GATEWAY_POLICY_OPERATION, GATEWAY_POLICY_SHAPE,
        GATEWAY_RESULT_OPERATION, GATEWAY_RESULT_SHAPE, PROVIDER_ADAPTER_OPERATION,
        PROVIDER_ADAPTER_SHAPE, PROVIDER_POLICY_ADAPTER_VERSION, PROVIDER_POLICY_OPERATION,
        PROVIDER_REQUEST_ADAPTER_VERSION, PROVIDER_REQUEST_OPERATION, PROVIDER_REQUEST_SHAPE,
        REGISTRY_VERIFICATION_BYTES, REQUEST_PREPARE_OPERATION, REQUEST_PREPARE_SHAPE,
        STREAM_RESULT_OPERATION, STREAM_RESULT_SHAPE, TOOL_INTENTS_OPERATION, TOOL_INTENTS_SHAPE,
        USAGE_COST_OPERATION, USAGE_COST_SHAPE,
    },
    NativeRuntimeState, OriginalModelResolveRole, OriginalSavedReceiptRole,
};
use crate::{
    defaultspack_authority::{require_current_launch_identity, SignedApplicationResolver},
    defaultspack_manager::{ApplicationProcessManager, ProviderPrepareListener},
    native_provider_prepare_ipc::{saved_orchestration_source_caller, CalendarSourceBinding},
    native_runtime_jobs::{JobJoin, JobTicket, WorkerExit},
    AppConfig,
};

type ContinueCurrent = Arc<dyn Fn() -> Result<()> + Send + Sync>;
const MODEL_SAVE_REPLY_LIMIT: usize = 1024 * 1024;
/// Maximum encoded original Provider snapshot sent to the managed Host.
pub(crate) const PROVIDER_SNAPSHOT_REPLY_LIMIT: usize = 1024 * 1024;
const MODEL_ACCESS_PROJECTION_INPUT_LIMIT: usize = 1024 * 1024;
/// Maximum encoded CPython Conversation read result accepted by the Host.
pub(crate) const CONVERSATION_READ_REPLY_LIMIT: usize = 1024 * 1024;
/// Maximum terminal evidence and result JSON in the Conversation confirmation exchange.
pub(crate) const CONVERSATION_CONFIRMATION_LIMIT: usize = 16 * 1024;
/// Maximum encoded start and owner result for the Conversation append exchange.
pub(crate) const CONVERSATION_APPEND_LIMIT: usize = 1024 * 1024;
/// Maximum encoded CPython Model Resolve result accepted by the Host.
pub(crate) const MODEL_RESOLVE_REPLY_LIMIT: usize = 1024 * 1024;
/// Maximum encoded saved Turn GET result accepted by the Host.
pub(crate) const TURN_READ_REPLY_LIMIT: usize = 1024 * 1024;
/// Maximum encoded saved Turn start result including its wire envelope.
pub(crate) const TURN_START_REPLY_LIMIT: usize = TURN_READ_REPLY_LIMIT + 128;
/// Maximum authenticated input or reply bytes for the Saved Turn projection.
pub(crate) const SAVED_INPUT_FRAME_LIMIT: usize = MAX_BYTES;
/// Maximum funded JSON body for the original Calendar source ledger.
pub(crate) const SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT: usize = 256 * 1024;
/// Maximum Calendar source ledger result, including the Host wire envelope.
pub(crate) const SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT: usize = 128 * 1024 + 128;
/// Maximum original saved-orchestration input and result JSON.
pub(crate) const SAVED_ORCHESTRATION_FRAME_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 bytes funded before reading an application presentation input.
pub(crate) const APPLICATION_PRESENTATION_INPUT_LIMIT: usize = 128 * 1024;
/// Maximum encoded application presentation result delivered to the Host.
pub(crate) const APPLICATION_PRESENTATION_RESULT_LIMIT: usize = 1024 * 1024;
/// Maximum success document from either Conversation completion DATA port.
pub(crate) const CONVERSATION_COMPLETE_RESULT_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum canonical Workflow messages input and output.
pub(crate) const WORKFLOW_MESSAGES_FRAME_LIMIT: usize = 512 * 1024;
/// Maximum original Gateway DATA input and result JSON.
pub(crate) const AI_GATEWAY_DATA_LIMIT: usize = 1024 * 1024;

pub(crate) fn check_workflow_messages_input_size(input_bytes: usize) -> Result<()> {
    if input_bytes == 0 {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    if input_bytes > WORKFLOW_MESSAGES_FRAME_LIMIT {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    Ok(())
}

/// The read-only phases of the original Model Access operations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ModelAccessProjectionPhase {
    Policy,
    PrepareCatalog,
    ProjectCatalog,
}

impl ModelAccessProjectionPhase {
    /// Select the original snapshot grant required for this phase.
    pub(crate) fn role(self) -> OriginalProviderSnapshotRole {
        match self {
            Self::Policy => OriginalProviderSnapshotRole::ModelAccessRead,
            Self::PrepareCatalog | Self::ProjectCatalog => {
                OriginalProviderSnapshotRole::ModelAccessCatalog
            }
        }
    }

    /// Bound the body before the Host can send it and the job reserves capacity.
    pub(crate) fn check_input_size(size: usize) -> Result<(), SavedOrchestrationStepError> {
        if size == 0 {
            return Err(SavedOrchestrationStepError::Invalid);
        }
        if size > MODEL_ACCESS_PROJECTION_INPUT_LIMIT {
            return Err(SavedOrchestrationStepError::Capacity);
        }
        Ok(())
    }
}

/// The two original, effect-free Conversation completion operations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConversationCompletePhase {
    Prepare,
    Finish,
}

impl ConversationCompletePhase {
    pub(crate) fn input_limit(self) -> usize {
        match self {
            Self::Prepare => 1024 * 1024,
            Self::Finish => 512 * 1024,
        }
    }

    pub(crate) fn check_input_size(self, size: usize) -> Result<(), SavedOrchestrationStepError> {
        if size == 0 {
            return Err(SavedOrchestrationStepError::Invalid);
        }
        if size > self.input_limit() {
            return Err(SavedOrchestrationStepError::Capacity);
        }
        Ok(())
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Finish => "finish",
        }
    }
}

/// Fixed effect-free work for the original signed Gateway and its children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AiGatewayDataOperation {
    Route(OriginalModelResolveRole),
    StreamResult,
    UsageCost(OriginalModelResolveRole),
    ToolIntents(OriginalModelResolveRole),
    RequestPrepare(OriginalModelResolveRole),
    Failover,
    GatewayResult(OriginalModelResolveRole),
    GatewayPolicy(OriginalModelResolveRole),
}

impl AiGatewayDataOperation {
    pub(crate) fn has_launch_proof(self, proof: &VerifiedRegistryLaunch) -> bool {
        match self {
            Self::Route(role) => proof.permits_ai_routing(role),
            Self::StreamResult => proof.permits_stream_result(),
            Self::UsageCost(role) => proof.permits_usage_cost(role),
            Self::ToolIntents(role) => proof.permits_tool_intents(role),
            Self::RequestPrepare(role) => proof.permits_request_prepare(role),
            Self::Failover => proof.permits_failover(),
            Self::GatewayResult(role) => proof.permits_gateway_result(role),
            Self::GatewayPolicy(role) => proof.permits_gateway_policy(role),
        }
    }
}

/// Fixed operations on the original saved Turn owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SavedTurnStartAction {
    Begin,
    Claim,
}

/// The managed Calendar roles that may address the original source ledger.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ScheduledSourceLedgerCaller {
    Calendar,
    CalendarManual,
    CalendarStatus,
}

impl ScheduledSourceLedgerCaller {
    pub(crate) fn turn_start_caller(self) -> SavedTurnStartCaller {
        match self {
            Self::Calendar => SavedTurnStartCaller::Calendar,
            Self::CalendarManual => SavedTurnStartCaller::CalendarManual,
            Self::CalendarStatus => SavedTurnStartCaller::CalendarStatus,
        }
    }
}

/// Host-selected phase of a separately authorized Conversation GET.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum LinkedConversationReadMode {
    Retain,
    Reuse,
    RetainForRecheck,
    RecheckChild,
    RecheckParent,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SavedInputMode {
    Restore,
    Bind,
}

pub(crate) enum NativeRegistryRequest {
    Provider {
        request: Vec<u8>,
        apply: Option<Vec<u8>>,
    },
    ModelList,
    ProviderSnapshot {
        role: OriginalProviderSnapshotRole,
    },
    ModelAccessProjection {
        phase: ModelAccessProjectionPhase,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ModelSave {
        request: Vec<u8>,
        provider: Vec<u8>,
    },
    ConversationGet {
        caller: ConversationReadCaller,
        conversation_id: String,
    },
    ConversationList,
    LinkedConversationContext {
        conversation_id: String,
    },
    LinkedConversationRead {
        conversation_id: String,
        nonce: [u8; 32],
        mode: LinkedConversationReadMode,
    },
    ConversationReceipt {
        caller: OriginalSavedReceiptRole,
        turn_id: String,
    },
    ConversationConfirmation {
        caller: OriginalSavedReceiptRole,
        conversation_id: String,
        terminal: Vec<u8>,
    },
    ConversationAppend {
        caller: ConversationAppendCaller,
        request: Vec<u8>,
        expected_revision: u64,
    },
    ModelResolve {
        role: OriginalModelResolveRole,
        identifier: String,
    },
    TurnRead {
        caller: OriginalSavedReceiptRole,
        turn_id: String,
    },
    TurnStart {
        caller: SavedTurnStartCaller,
        action: SavedTurnStartAction,
        turn_id: String,
        conversation_id: String,
        conversation_revision: u64,
        input_digest: String,
        source_digest: String,
        calendar_source_key: Option<String>,
    },
    SavedInput {
        caller: SavedInputCaller,
        mode: SavedInputMode,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ScheduledSourceLedger {
        caller: ScheduledSourceLedgerCaller,
        operation: OriginalScheduledLedgerOperation,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    TurnSettlement {
        caller: SettlementCaller,
        turn_id: String,
        input_digest: String,
        expected_revision: Option<u64>,
        result_reference: String,
    },
    SavedOrchestration {
        caller: SavedOrchestrationCaller,
        calendar_source: Option<CalendarSourceBinding>,
        input: Vec<u8>,
    },
    ApplicationPresentation {
        role: ApplicationPresentationRole,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ConversationComplete {
        phase: ConversationCompletePhase,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    WorkflowMessages {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    AiGatewayData {
        operation: AiGatewayDataOperation,
        input: Vec<u8>,
    },
    SavedLocalChat {
        role: OriginalSavedLocalChatRole,
        connection_id: String,
        record_revision: u64,
        endpoint: String,
        input: Vec<u8>,
        project_response: bool,
        compile_request: bool,
        compile_policy: bool,
    },
}

impl NativeRegistryRequest {
    pub(crate) fn has_launch_proof(&self, proof: &VerifiedRegistryLaunch) -> bool {
        match self {
            Self::Provider { .. } => proof.provider_prepare.is_some(),
            Self::ModelList => proof.model_settings.is_some(),
            Self::ProviderSnapshot { role } => proof.permits_provider_snapshot(*role),
            Self::ModelAccessProjection { phase, .. } => {
                proof.permits_model_access_projection(phase.role())
            }
            Self::ModelSave { .. } => proof.model_save.is_some(),
            Self::ConversationGet { caller, .. } => proof.permits_conversation_read(*caller),
            Self::ConversationList => proof.permits_conversation_list(),
            Self::LinkedConversationContext { .. } | Self::LinkedConversationRead { .. } => {
                proof.permits_linked_conversation_context()
            }
            Self::ConversationReceipt { caller, .. } => proof.permits_saved_receipt(*caller),
            Self::ConversationConfirmation { caller, .. } => {
                proof.permits_conversation_confirmation(*caller)
            }
            Self::ConversationAppend { caller, .. } => {
                proof.permits_conversation_append_for(*caller)
            }
            Self::ModelResolve { role, .. } => proof.permits_model_resolve(*role),
            Self::TurnRead { caller, .. } => proof.permits_turn_read(*caller),
            Self::TurnStart {
                caller,
                calendar_source_key,
                ..
            } => {
                if calendar_source_key.is_some() {
                    proof.permits_scheduled_source_ledger(*caller)
                } else {
                    proof.permits_turn_start_for(*caller)
                }
            }
            Self::SavedInput { caller, .. } => proof.permits_saved_input_for(*caller),
            Self::ScheduledSourceLedger { caller, .. } => {
                proof.permits_scheduled_source_ledger(caller.turn_start_caller())
            }
            Self::TurnSettlement { caller, .. } => proof.permits_turn_settlement(*caller),
            Self::SavedOrchestration {
                caller,
                calendar_source,
                ..
            } => {
                proof.permits_saved_orchestration(*caller)
                    && calendar_source.as_ref().map_or(true, |_| {
                        saved_orchestration_source_caller(*caller).is_some_and(|source_caller| {
                            proof.permits_scheduled_source_ledger(source_caller)
                        })
                    })
            }
            Self::ApplicationPresentation { role, .. } => {
                proof.permits_application_presentation(*role)
            }
            Self::ConversationComplete { .. } => proof.permits_conversation_complete(),
            Self::WorkflowMessages { .. } => proof.permits_workflow_messages(),
            Self::AiGatewayData { operation, .. } => operation.has_launch_proof(proof),
            Self::SavedLocalChat { role, .. } => proof.permits_saved_local_chat(*role),
        }
    }

    pub(crate) fn requires_publication_permit(&self) -> bool {
        if let Self::ScheduledSourceLedger { operation, .. } = self {
            return operation.permits_write();
        }
        matches!(
            self,
            Self::ModelSave { .. }
                | Self::ConversationConfirmation { .. }
                | Self::ConversationAppend { .. }
                | Self::TurnStart { .. }
                | Self::SavedInput {
                    mode: SavedInputMode::Bind,
                    ..
                }
                | Self::TurnSettlement { .. }
                | Self::SavedLocalChat { .. }
        )
    }

    fn uses_funded_input(&self) -> bool {
        matches!(
            self,
            Self::ApplicationPresentation { .. }
                | Self::ConversationComplete { .. }
                | Self::WorkflowMessages { .. }
                | Self::ModelAccessProjection { .. }
                | Self::SavedInput { .. }
                | Self::ScheduledSourceLedger { .. }
        )
    }

    fn auxiliary_input_capacity(&self) -> Result<usize> {
        let Self::SavedOrchestration {
            caller,
            calendar_source: Some(source),
            ..
        } = self
        else {
            return Ok(0);
        };
        if saved_orchestration_source_caller(*caller).is_none() {
            return Err(SavedOrchestrationStepError::Invalid.into());
        }
        source
            .key
            .capacity()
            .checked_add(source.turn_id.capacity())
            .and_then(|capacity| capacity.checked_add(source.source_digest.capacity()))
            .ok_or_else(|| SavedOrchestrationStepError::Capacity.into())
    }

    fn envelope_capacity(&self) -> Result<usize> {
        self.input_capacity()?
            .checked_add(self.auxiliary_input_capacity()?)
            .ok_or_else(|| SavedOrchestrationStepError::Capacity.into())
    }

    fn input_capacity(&self) -> Result<usize> {
        let (request, extra) = match self {
            Self::Provider { request, apply } => (request, apply.as_ref()),
            Self::ModelList | Self::ProviderSnapshot { .. } | Self::ConversationList => {
                return Ok(0)
            }
            Self::ModelAccessProjection { input_bytes, .. } => {
                ModelAccessProjectionPhase::check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::SavedInput { input_bytes, .. } => {
                ensure!(
                    (1..=SAVED_INPUT_FRAME_LIMIT).contains(input_bytes),
                    "invalid saved input body size"
                );
                return Ok(*input_bytes);
            }
            Self::ScheduledSourceLedger { input_bytes, .. } => {
                ensure!(
                    (1..=SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT).contains(input_bytes),
                    "invalid scheduled source ledger body size"
                );
                return Ok(*input_bytes);
            }
            Self::ModelSave { request, provider } => (request, Some(provider)),
            Self::ConversationConfirmation {
                conversation_id,
                terminal,
                ..
            } => {
                ensure!(
                    (1..=CONVERSATION_CONFIRMATION_LIMIT).contains(&terminal.len()),
                    "native Conversation confirmation terminal exceeds its input envelope"
                );
                return terminal
                    .capacity()
                    .checked_add(conversation_id.capacity())
                    .filter(|capacity| *capacity <= MAX_BYTES)
                    .context("native Conversation confirmation input capacity overflow");
            }
            Self::ConversationAppend { request, .. } => {
                ensure!(
                    !request.is_empty() && request.capacity() <= CONVERSATION_APPEND_LIMIT,
                    "native Conversation append exceeds its input envelope"
                );
                return Ok(request.capacity());
            }
            Self::ApplicationPresentation { input_bytes, .. } => {
                if *input_bytes == 0 {
                    return Err(SavedOrchestrationStepError::Invalid.into());
                }
                if *input_bytes > APPLICATION_PRESENTATION_INPUT_LIMIT {
                    return Err(SavedOrchestrationStepError::Capacity.into());
                }
                return Ok(*input_bytes);
            }
            Self::ConversationComplete {
                phase, input_bytes, ..
            } => {
                phase.check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::WorkflowMessages { input_bytes, .. } => {
                check_workflow_messages_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::SavedOrchestration {
                caller,
                calendar_source,
                input,
            } => {
                if input.is_empty() {
                    return Err(SavedOrchestrationStepError::Invalid.into());
                }
                if input.capacity() > SAVED_ORCHESTRATION_FRAME_LIMIT {
                    return Err(SavedOrchestrationStepError::Capacity.into());
                }
                if calendar_source.is_some() && saved_orchestration_source_caller(*caller).is_none()
                {
                    return Err(SavedOrchestrationStepError::Invalid.into());
                }
                return Ok(input.capacity());
            }
            Self::AiGatewayData { input, .. } => {
                if input.is_empty() {
                    return Err(SavedOrchestrationStepError::Invalid.into());
                }
                if input.capacity() > AI_GATEWAY_DATA_LIMIT {
                    return Err(SavedOrchestrationStepError::Capacity.into());
                }
                return Ok(input.capacity());
            }
            Self::SavedLocalChat {
                connection_id,
                endpoint,
                input,
                ..
            } => {
                if input.is_empty() {
                    return Err(OriginalLocalChatError::from(
                        LegacyLocalChatHttpError::InvalidRequest,
                    )
                    .into());
                }
                return input
                    .capacity()
                    .checked_add(connection_id.capacity())
                    .and_then(|size| size.checked_add(endpoint.capacity()))
                    .filter(|size| {
                        input.capacity() <= LEGACY_LOCAL_CHAT_REQUEST_LIMIT && *size <= MAX_BYTES
                    })
                    .ok_or_else(|| {
                        OriginalLocalChatError::from(LegacyLocalChatHttpError::Capacity).into()
                    });
            }
            Self::TurnSettlement {
                turn_id,
                input_digest,
                result_reference,
                ..
            } => return turn_input_capacity([turn_id, input_digest, result_reference]),
            Self::TurnStart {
                turn_id,
                conversation_id,
                input_digest,
                source_digest,
                calendar_source_key,
                ..
            } => {
                return turn_input_capacity(
                    [turn_id, conversation_id, input_digest, source_digest]
                        .into_iter()
                        .chain(calendar_source_key.iter()),
                )
            }
            Self::ConversationGet {
                conversation_id: identifier,
                ..
            }
            | Self::LinkedConversationContext {
                conversation_id: identifier,
            }
            | Self::LinkedConversationRead {
                conversation_id: identifier,
                ..
            }
            | Self::ConversationReceipt {
                turn_id: identifier,
                ..
            }
            | Self::TurnRead {
                turn_id: identifier,
                ..
            }
            | Self::ModelResolve { identifier, .. } => {
                let size = identifier.capacity();
                ensure!(
                    size <= MAX_BYTES,
                    "native Registry request exceeds its input envelope"
                );
                return Ok(size);
            }
        };
        let size = request
            .capacity()
            .checked_add(extra.map_or(0, Vec::capacity))
            .context("native Registry input capacity overflow")?;
        ensure!(
            !request.is_empty() && extra.is_none_or(|bytes| !bytes.is_empty()) && size <= MAX_BYTES,
            "native Registry request exceeds its input envelope"
        );
        Ok(size)
    }
}

fn turn_input_capacity<'a>(values: impl IntoIterator<Item = &'a String>) -> Result<usize> {
    let capacity = values.into_iter().try_fold(0usize, |total, value| {
        total
            .checked_add(value.capacity())
            .context("native Turn input capacity overflow")
    })?;
    ensure!(
        capacity <= MAX_BYTES,
        "native Turn request exceeds its input envelope"
    );
    Ok(capacity)
}

/// The original owner can read a Provider snapshot outside the native format envelope.
#[derive(Debug)]
pub(crate) struct ProviderSnapshotRequiresLegacyRead;

impl std::fmt::Display for ProviderSnapshotRequiresLegacyRead {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Provider snapshot exceeds the native compatibility envelope")
    }
}

impl std::error::Error for ProviderSnapshotRequiresLegacyRead {}

#[derive(Debug)]
pub(crate) struct ModelRegistryRequiresLegacyRead;

impl std::fmt::Display for ModelRegistryRequiresLegacyRead {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Model Registry exceeds the native compatibility envelope")
    }
}

impl std::error::Error for ModelRegistryRequiresLegacyRead {}

/// A fixed Conversation read exceeded its compatibility envelope.
#[derive(Debug)]
pub(crate) struct ConversationRegistryRequiresLegacyRead;

impl std::fmt::Display for ConversationRegistryRequiresLegacyRead {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Conversation Registry exceeds the native compatibility envelope")
    }
}

impl std::error::Error for ConversationRegistryRequiresLegacyRead {}

/// The Conversation write needs the original owner before native publication.
#[derive(Debug)]
pub(crate) struct ConversationWriteRequiresLegacyRead;

impl std::fmt::Display for ConversationWriteRequiresLegacyRead {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Conversation write requires the original owner")
    }
}

impl std::error::Error for ConversationWriteRequiresLegacyRead {}

/// The verified Turn port requires the original JSON decoder before any write.
#[derive(Debug)]
pub(crate) struct TurnSettlementRequiresLegacyCodec;

impl std::fmt::Display for TurnSettlementRequiresLegacyCodec {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Turn settlement requires the original JSON codec")
    }
}

impl std::error::Error for TurnSettlementRequiresLegacyCodec {}

/// The verified Turn owner needs its original implementation before any write.
#[derive(Debug)]
pub(crate) struct TurnStartRequiresLegacyCodec;

impl std::fmt::Display for TurnStartRequiresLegacyCodec {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Turn start requires the original owner")
    }
}

impl std::error::Error for TurnStartRequiresLegacyCodec {}

/// The no-effect Adapter compiler declined this input before dispatch.
#[derive(Debug)]
pub(crate) struct SavedLocalChatRequiresLegacyRequest;

impl std::fmt::Display for SavedLocalChatRequiresLegacyRequest {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("saved local Provider requires the original request compiler")
    }
}

impl std::error::Error for SavedLocalChatRequiresLegacyRequest {}

/// The read-only Routing Pack declined a representation before returning output.
#[derive(Debug)]
pub(crate) struct AiGatewayDataRequiresLegacyCodec;

impl std::fmt::Display for AiGatewayDataRequiresLegacyCodec {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("AI Gateway DATA operation requires the original codec")
    }
}

impl std::error::Error for AiGatewayDataRequiresLegacyCodec {}

/// A running Provider can narrow its Host deadline when the Core begins.
pub(crate) struct ProviderPrepareDeadline(Mutex<Instant>);

impl ProviderPrepareDeadline {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self(Mutex::new(deadline))
    }

    pub(crate) fn current(&self) -> Instant {
        *self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn restrict(&self, core_deadline: Instant) -> Instant {
        let mut deadline = self.0.lock().unwrap_or_else(|error| error.into_inner());
        *deadline = (*deadline).min(core_deadline);
        *deadline
    }
}

/// Single-result handle for an admitted Provider worker and its physical Join.
pub(crate) struct PendingProviderPrepare {
    join: JobJoin,
    receive: mpsc::Receiver<Result<Prepared>>,
    deadline: Arc<ProviderPrepareDeadline>,
    continue_current: ContinueCurrent,
    cancelled: AtomicBool,
}

impl PendingProviderPrepare {
    /// Cancel the fixed preparation and its original attached invocation.
    pub(crate) fn cancel(&self) -> Result<()> {
        self.cancelled.store(true, Ordering::Release);
        self.join.cancel()
    }

    /// Wait for physical worker and source cleanup independently of result receipt.
    pub(crate) fn join_until(&self, deadline: Instant) -> Result<()> {
        self.join.join_until(deadline)
    }

    /// Poll for verified physical cleanup without blocking peer handling.
    pub(crate) fn try_join(&self) -> Result<bool> {
        self.join.try_join()
    }

    /// Take one terminal result after the actual worker and its sources have ended.
    /// A planner rejection remains downcastable to `NativeArtifactError`.
    pub(crate) fn finish_until(&self, deadline: Instant) -> Result<RegistryResponse> {
        self.join_until(deadline)?;
        self.check_delivery_live()?;
        (self.continue_current)()?;
        let prepared = self
            .receive
            .try_recv()
            .context("native Provider preparation produced no terminal result")??;
        prepared
            .manager
            .require_provider_prepare_admission(&prepared.listener)?;
        self.check_delivery_live()?;
        prepared.result
    }

    fn check_delivery_live(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(NativeArtifactError::from(NativeDataIoError::Cancelled).into());
        }
        check_live(self.deadline.current(), None)
    }
}

impl Drop for PendingProviderPrepare {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}

struct Request {
    listener: Arc<ProviderPrepareListener>,
    operation: NativeRegistryRequest,
    input_capacity: u64,
    auxiliary_input_capacity: u64,
    envelope_capacity: u64,
    deadline: Arc<ProviderPrepareDeadline>,
    continue_current: ContinueCurrent,
    publish_permit: Option<ContinueCurrent>,
}

struct Prepared {
    manager: Arc<ApplicationProcessManager>,
    listener: Arc<ProviderPrepareListener>,
    result: Result<RegistryResponse>,
}

/// The fixed wire document or a typed result from the local Adapter Pack.
#[derive(Debug)]
pub(crate) enum RegistryResponse {
    Wire(CoreBuffer),
    ProjectedLocalChat(CoreBuffer),
    LinkedConversationRead {
        wire: CoreBuffer,
        publication: LinkedConversationPublication,
    },
}

pub(super) struct PendingLinkedConversationRead<
    Listener = ProviderPrepareListener,
    State = LinkedConversationReadState,
> {
    deadline: Instant,
    listener: Arc<Listener>,
    nonce: [u8; 32],
    state: State,
}

impl<Listener, State> PendingLinkedConversationRead<Listener, State> {
    fn take(
        slot: &Mutex<Option<Self>>,
        listener: &Arc<Listener>,
        nonce: &[u8; 32],
        mode: LinkedConversationReadMode,
        next_mode: impl FnOnce(&State) -> LinkedConversationReadMode,
    ) -> Option<Self> {
        let mut slot = slot.lock().ok()?;
        let entry = slot.as_ref()?;
        if entry.deadline <= Instant::now() {
            let expired = slot.take();
            drop(slot);
            drop(expired);
            return None;
        }
        if entry.nonce != *nonce
            || !Arc::ptr_eq(&entry.listener, listener)
            || next_mode(&entry.state) != mode
        {
            return None;
        }
        slot.take()
    }
}

pub(super) enum LinkedConversationReadState {
    Parent(LegacyConversationReadCandidate),
    ConfirmParent(PreparedLegacyConversationRecheck),
    RecheckChild(LegacyConversationRecheck),
    RecheckParent(LegacyConversationReadCandidate),
}

impl LinkedConversationReadState {
    fn next_mode(&self) -> LinkedConversationReadMode {
        match self {
            Self::Parent(_) | Self::ConfirmParent(_) => LinkedConversationReadMode::Reuse,
            Self::RecheckChild(_) => LinkedConversationReadMode::RecheckChild,
            Self::RecheckParent(_) => LinkedConversationReadMode::RecheckParent,
        }
    }
}

/// DATA custody transferred to the socket after the GET worker joins.
pub(crate) struct LinkedConversationPublication {
    runtime: NativeRuntimeState,
    pending: PendingLinkedConversationRead,
}

impl std::fmt::Debug for LinkedConversationPublication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkedConversationPublication")
            .finish_non_exhaustive()
    }
}

impl LinkedConversationPublication {
    /// Publish the next phase once after a successful checked reply.
    pub(crate) fn commit(self) {
        let Ok(mut slot) = self.runtime.0.linked_conversation_read.lock() else {
            return;
        };
        if self.pending.deadline > Instant::now() {
            let replaced = slot.replace(self.pending);
            drop(slot);
            drop(replaced);
        }
    }
}

impl NativeRuntimeState {
    /// Release any expired linked Conversation DATA between service requests.
    pub(crate) fn reap_linked_parent_read(&self) {
        let Ok(mut slot) = self.0.linked_conversation_read.lock() else {
            return;
        };
        if slot
            .as_ref()
            .is_some_and(|entry| entry.deadline <= Instant::now())
        {
            let expired = slot.take();
            drop(slot);
            drop(expired);
        }
    }

    pub(super) fn discard_linked_conversation_read(&self) {
        let discarded = self
            .0
            .linked_conversation_read
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(discarded);
    }
}

struct PreparedReply {
    wire: CoreBuffer,
    document: Option<CoreBuffer>,
    projected_local_chat: bool,
}

/// Run one verified request on the managed native worker.
///
/// The Host adapter checks continuing eligibility. The worker owns Registry
/// observation and the local POST authorized by the original Provider lease.
pub(crate) fn start_provider_prepare(
    app: &AppHandle,
    listener: Arc<ProviderPrepareListener>,
    operation: NativeRegistryRequest,
    deadline: Arc<ProviderPrepareDeadline>,
    continue_current: ContinueCurrent,
    publish_permit: Option<ContinueCurrent>,
) -> Result<PendingProviderPrepare> {
    check_live(deadline.current(), None)?;
    ensure!(
        operation.has_launch_proof(listener.verified_source()),
        "native Registry operation has no matching Launch proof"
    );
    ensure!(
        operation.requires_publication_permit() == publish_permit.is_some(),
        "native Registry publication permit differs from the operation"
    );
    let input_capacity = operation.input_capacity()?;
    let auxiliary_input_capacity = operation.auxiliary_input_capacity()?;
    let envelope_capacity = operation.envelope_capacity()?;
    listener.verified_source().identity.validate()?;
    let runtime = app
        .try_state::<NativeRuntimeState>()
        .context("native Provider preparation runtime owner is unavailable")?
        .inner()
        .clone();
    let jobs = runtime.0.jobs.clone();
    let request = Request {
        listener,
        operation,
        input_capacity: u64::try_from(input_capacity)?,
        auxiliary_input_capacity: u64::try_from(auxiliary_input_capacity)?,
        envelope_capacity: u64::try_from(envelope_capacity)?,
        deadline: Arc::clone(&deadline),
        continue_current: Arc::clone(&continue_current),
        publish_permit,
    };
    let app = app.clone();
    let (send, receive) = mpsc::sync_channel(1);
    let join = jobs.spawn_joinable(move |job| {
        let (result, cleanup_verified) = catch_unwind(AssertUnwindSafe(|| {
            tauri::async_runtime::block_on(run(app, runtime, job, request))
        }))
        .unwrap_or_else(|_| {
            (
                Err(anyhow!("native Provider preparation worker panicked")),
                false,
            )
        });
        let _ = send.send(result);
        WorkerExit { cleanup_verified }
    })?;
    Ok(PendingProviderPrepare {
        join,
        receive,
        deadline,
        continue_current,
        cancelled: AtomicBool::new(false),
    })
}

async fn run(
    app: AppHandle,
    runtime: NativeRuntimeState,
    job: JobTicket,
    request: Request,
) -> (Result<Prepared>, bool) {
    let Request {
        listener,
        operation,
        input_capacity,
        auxiliary_input_capacity,
        envelope_capacity,
        deadline,
        continue_current,
        mut publish_permit,
    } = request;
    let identity = &listener.verified_source().identity;
    let admitted = (|| {
        check_live(deadline.current(), None)?;
        job.ensure_accepting(&runtime.0.jobs)?;
        if !operation.uses_funded_input() {
            continue_current()?;
        }
        check_live(deadline.current(), None)?;
        let config = app
            .try_state::<AppConfig>()
            .context("native Provider preparation configuration is unavailable")?;
        let manager = app
            .try_state::<Arc<ApplicationProcessManager>>()
            .context("native Provider preparation Application manager is unavailable")?
            .inner()
            .clone();
        require_current_launch_identity(&config, identity)?;
        manager.require_provider_prepare_admission(&listener)?;
        let invocation = runtime.begin(&app, &job)?;
        let cancellation = job.attach_invocation(&invocation)?;
        let execution_deadline = deadline.restrict(invocation.deadline()?);
        check_live(execution_deadline, Some(&cancellation))?;
        let custody = job.source_custody()?;
        let sources = SignedApplicationResolver::resolve_sources(&config)?;
        check_live(execution_deadline, Some(&cancellation))?;
        let input_funding = (input_capacity != 0)
            .then(|| invocation.reserve(CapacityKind::VfsBuffer, input_capacity))
            .transpose()?;
        let auxiliary_input_funding = (auxiliary_input_capacity != 0)
            .then(|| invocation.reserve(CapacityKind::VfsBuffer, auxiliary_input_capacity))
            .transpose()?;
        let control_funding = invocation.control().reserve(
            ControlKind::Frame,
            envelope_capacity
                .checked_add(REGISTRY_VERIFICATION_BYTES)
                .context("native Registry envelope capacity overflow")?,
        )?;
        let inspection =
            NativeArtifactInspection::from_invocation(sources, invocation, &cancellation)?;
        Ok::<_, anyhow::Error>((
            config,
            manager,
            cancellation,
            execution_deadline,
            custody,
            input_funding,
            auxiliary_input_funding,
            control_funding,
            inspection,
        ))
    })();
    let (
        config,
        manager,
        cancellation,
        execution_deadline,
        custody,
        mut input_funding,
        _auxiliary_input_funding,
        _control_funding,
        mut inspection,
    ) = match admitted {
        Ok(admitted) => admitted,
        Err(error) => return (Err(error), true),
    };

    let checkpoint = || {
        check_live(execution_deadline, Some(&cancellation))?;
        job.ensure_accepting(&runtime.0.jobs)?;
        manager.require_provider_prepare_admission(&listener)
    };
    let require_current_source = || {
        require_current_launch_identity(&config, identity)?;
        ensure!(
            listener.owns_socket(),
            "native Provider preparation listener lost its socket"
        );
        checkpoint()
    };
    let revalidate = || {
        checkpoint()?;
        continue_current()?;
        require_current_source()
    };
    let publishes = matches!(
        &operation,
        NativeRegistryRequest::Provider { apply: Some(_), .. }
    );
    let model_save = matches!(&operation, NativeRegistryRequest::ModelSave { .. });
    let registry = Arc::new(Mutex::new(None));
    let registry_limit = Arc::new(AtomicBool::new(false));
    let mut linked_conversation_read = None;
    let outcome = {
        let prepare = caught(async {
            let graph = inspection.allocation_budget()?.clone();
            let observe_registry = |target, locked_observation| -> Result<LegacyRegistryRead> {
                let read_manager = Arc::clone(&manager);
                let read_listener = Arc::clone(&listener);
                let continue_read = Arc::clone(&continue_current);
                let continue_observing: ContinueCurrent = Arc::new(move || {
                    read_manager.require_provider_prepare_admission(&read_listener)?;
                    continue_read()
                });
                *registry
                    .lock()
                    .map_err(|_| anyhow!("Registry lock unavailable"))? = Some(target);
                let read = registry_read(
                    Arc::clone(&registry),
                    Arc::clone(&registry_limit),
                    Arc::clone(&continue_observing),
                    cancellation.clone(),
                    execution_deadline,
                    locked_observation,
                );
                Ok(guarded_registry_read(
                    read,
                    continue_observing,
                    cancellation.clone(),
                    execution_deadline,
                ))
            };
            let lock_conversation_store = |inspection: &NativeArtifactInspection<_>,
                                           missing: anyhow::Error|
             -> Result<NativeRegistry> {
                let mut owner = inspection
                    .legacy_conversation_store(&config.user_data_dir, &identity.profile_id)?;
                owner
                    .observe_locked(&graph, || {
                        checkpoint()
                            .and_then(|()| continue_current())
                            .and_then(|()| checkpoint())
                            .map_err(publication_checkpoint_error)
                    })?
                    .ok_or(missing)?;
                revalidate()?;
                Ok(owner)
            };
            let (request, apply) = match operation {
                NativeRegistryRequest::Provider { request, apply } => (request, apply),
                NativeRegistryRequest::ProviderSnapshot { role } => {
                    let pack = reacquire_provider_snapshot_pack(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = if role.is_health() {
                        inspection
                            .read_legacy_provider_health(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                            )
                            .await
                    } else {
                        inspection
                            .read_legacy_provider_snapshot(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                                uses_provider_settings_projection(role),
                            )
                            .await
                    }
                    .map_err(provider_snapshot_error)?;
                    return decode_owner_read_reply(
                        output,
                        &graph,
                        PROVIDER_SNAPSHOT_REPLY_LIMIT,
                        ProviderSnapshotRequiresLegacyRead,
                    );
                }
                NativeRegistryRequest::ModelAccessProjection {
                    phase,
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("Model Access projection input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let request = require_model_access_projection_phase(&input, phase)?;
                    let pack = reacquire_provider_snapshot_pack(
                        &inspection,
                        listener.verified_source(),
                        phase.role(),
                        checkpoint,
                    )?;
                    verify_legacy_provider_model_access_declaration(&pack)?;
                    revalidate()?;
                    let output = inspection
                        .project_legacy_provider_model_access(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            request,
                        )
                        .await
                        .map_err(provider_snapshot_error)?;
                    return decode_owner_read_reply(
                        output,
                        &graph,
                        PROVIDER_SNAPSHOT_REPLY_LIMIT,
                        ProviderSnapshotRequiresLegacyRead,
                    );
                }
                NativeRegistryRequest::ModelList => {
                    let pack = reacquire_model_settings_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .list_legacy_model_settings(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                        )
                        .await
                        .map_err(model_registry_error)?;
                    return Ok(PreparedReply {
                        wire: output.encode_guest(&graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::ModelSave { request, provider } => {
                    let input = CoreValue::parse_guest(&request, &graph)?;
                    drop(request);
                    let snapshot = CoreValue::parse_guest(&provider, &graph)?;
                    drop(provider);
                    let pack = reacquire_model_save_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let target = inspection
                        .legacy_model_registry(&config.user_data_dir, &identity.profile_id)?;
                    let read = observe_registry(target, Some(1))?;
                    let staged = inspection
                        .stage_live_legacy_model_save(
                            &pack,
                            &identity.profile_id,
                            &input,
                            &snapshot,
                            read,
                        )
                        .await
                        .map_err(model_save_staging_error)?;
                    return decode_model_save_reply(staged, &graph);
                }
                NativeRegistryRequest::ConversationGet {
                    caller,
                    conversation_id,
                } => {
                    let pack = reacquire_conversation_read_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .get_legacy_conversation(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            &conversation_id,
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    return decode_conversation_read_reply(output, &graph);
                }
                NativeRegistryRequest::ConversationList => {
                    let pack = reacquire_conversation_list_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .list_legacy_conversations(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    return decode_conversation_read_reply(output, &graph);
                }
                NativeRegistryRequest::LinkedConversationRead {
                    conversation_id,
                    nonce,
                    mode:
                        mode @ (LinkedConversationReadMode::Retain
                        | LinkedConversationReadMode::RetainForRecheck),
                } => {
                    let pack = reacquire_linked_conversation_context_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let (output, state) = if mode == LinkedConversationReadMode::RetainForRecheck {
                        let (output, prepared) = inspection
                            .prepare_legacy_linked_conversation_recheck(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                                &conversation_id,
                            )
                            .await
                            .map_err(linked_conversation_read_error)?;
                        (
                            output,
                            prepared.map(LinkedConversationReadState::ConfirmParent),
                        )
                    } else {
                        let (output, candidate) = inspection
                            .prepare_legacy_linked_conversation_read(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                                &conversation_id,
                            )
                            .await
                            .map_err(linked_conversation_read_error)?;
                        (output, candidate.map(LinkedConversationReadState::Parent))
                    };
                    let reply = decode_linked_child_reply(output, &graph)?;
                    linked_conversation_read = state.map(|state| PendingLinkedConversationRead {
                        deadline: execution_deadline,
                        listener: Arc::clone(&listener),
                        nonce,
                        state,
                    });
                    return Ok(reply);
                }
                NativeRegistryRequest::LinkedConversationRead {
                    conversation_id,
                    nonce,
                    mode,
                } => {
                    let pack = reacquire_conversation_read_pack(
                        &inspection,
                        listener.verified_source(),
                        ConversationReadCaller::SavedOrchestration,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let root = &config.user_data_dir;
                    let profile = &identity.profile_id;
                    let id = &conversation_id;
                    let pending = PendingLinkedConversationRead::take(
                        &runtime.0.linked_conversation_read,
                        &listener,
                        &nonce,
                        mode,
                        LinkedConversationReadState::next_mode,
                    );
                    let deadline = pending.as_ref().map_or(execution_deadline, |read| {
                        execution_deadline.min(read.deadline)
                    });
                    let (output, next) = match pending.map(|read| read.state) {
                        Some(
                            LinkedConversationReadState::Parent(candidate)
                            | LinkedConversationReadState::RecheckParent(candidate),
                        ) => {
                            let (output, _) = inspection
                                .get_legacy_conversation_with_candidate(
                                    &pack, root, profile, id, candidate,
                                )
                                .await
                                .map_err(conversation_registry_error)?;
                            (output, None)
                        }
                        Some(LinkedConversationReadState::ConfirmParent(prepared)) => {
                            let (output, confirmed) = inspection
                                .confirm_legacy_linked_conversation_parent(
                                    &pack, root, profile, id, prepared,
                                )
                                .await
                                .map_err(conversation_registry_error)?;
                            (
                                output,
                                confirmed.map(LinkedConversationReadState::RecheckChild),
                            )
                        }
                        Some(LinkedConversationReadState::RecheckChild(confirmed)) => {
                            let (output, candidate) = inspection
                                .recheck_legacy_linked_conversation_child(
                                    &pack, root, profile, id, confirmed,
                                )
                                .await
                                .map_err(conversation_registry_error)?;
                            (
                                output,
                                candidate.map(LinkedConversationReadState::RecheckParent),
                            )
                        }
                        None => {
                            let output = inspection
                                .get_legacy_conversation(&pack, root, profile, id)
                                .await
                                .map_err(conversation_registry_error)?;
                            (output, None)
                        }
                    };
                    let reply = decode_conversation_read_reply(output, &graph)?;
                    linked_conversation_read = next.map(|state| PendingLinkedConversationRead {
                        deadline,
                        listener: Arc::clone(&listener),
                        nonce,
                        state,
                    });
                    return Ok(reply);
                }
                NativeRegistryRequest::LinkedConversationContext { conversation_id } => {
                    let pack = reacquire_linked_conversation_context_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .get_legacy_linked_conversation_context(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            &conversation_id,
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    return decode_conversation_read_reply(output, &graph);
                }
                NativeRegistryRequest::ConversationReceipt { caller, turn_id } => {
                    let pack = reacquire_saved_receipt_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .get_legacy_saved_receipt(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            &turn_id,
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    return decode_conversation_read_reply(output, &graph);
                }
                NativeRegistryRequest::ConversationConfirmation {
                    caller,
                    conversation_id,
                    terminal,
                } => {
                    let pack = reacquire_conversation_confirmation_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let terminal = std::str::from_utf8(&terminal)?;
                    let owner =
                        lock_conversation_store(&inspection, NativeArtifactError::Denied.into())?;
                    let staged = inspection
                        .stage_legacy_conversation_confirmation(&pack, &owner, terminal)
                        .await
                        .map_err(conversation_write_staging_error)?;
                    let reply =
                        decode_conversation_confirmation_reply(staged, &conversation_id, &graph)?;
                    *registry
                        .lock()
                        .map_err(|_| anyhow!("Registry lock unavailable"))? = Some(owner);
                    return Ok(reply);
                }
                NativeRegistryRequest::ConversationAppend {
                    caller,
                    request,
                    expected_revision,
                } => {
                    let pack = reacquire_conversation_append_pack_for(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let owner = lock_conversation_store(
                        &inspection,
                        ConversationWriteRequiresLegacyRead.into(),
                    )
                    .map_err(|error| {
                        match error.downcast_ref::<NativeArtifactError>() {
                            Some(NativeArtifactError::Core(CoreError::Store(
                                StoreError::NotFound,
                            ))) => ConversationWriteRequiresLegacyRead.into(),
                            _ => error,
                        }
                    })?;
                    let staged = inspection
                        .stage_legacy_conversation_append(
                            &pack,
                            &owner,
                            std::str::from_utf8(&request)?,
                        )
                        .await
                        .map_err(conversation_write_staging_error)?;
                    let reply =
                        decode_conversation_append_reply(staged, expected_revision, &graph)?;
                    *registry
                        .lock()
                        .map_err(|_| anyhow!("Registry lock unavailable"))? = Some(owner);
                    return Ok(reply);
                }
                NativeRegistryRequest::ModelResolve { role, identifier } => {
                    let pack = reacquire_model_resolve_pack(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let output = inspection
                        .resolve_legacy_model(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            &identifier,
                        )
                        .await
                        .map_err(model_registry_error)?;
                    return decode_model_resolve_reply(output, &graph);
                }
                NativeRegistryRequest::TurnRead { caller, turn_id } => {
                    let pack = reacquire_turn_read_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-read@1.0")?;
                    let operation = OpName::parse("validate")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    let data = DataRoot::open_existing(&config.user_data_dir)
                        .map_err(|_| LegacySavedTurnSettlementError::Storage)?;
                    let handle = tokio::runtime::Handle::current();
                    let result = tokio::task::block_in_place(|| {
                        read_legacy_saved_turn(
                            &data,
                            &profile,
                            &turn_id,
                            &graph,
                            execution_deadline,
                            || revalidate().map_err(|_| LegacySavedTurnSettlementError::Revoked),
                            |row| {
                                handle.block_on(invoke_original_saved_turn_read_port(
                                    port, row, &graph,
                                ))
                            },
                        )
                    })?;
                    let wire = match result {
                        Some(record) => record,
                        None => CoreBuffer::copy_from(b"null", &graph)
                            .map_err(|_| LegacySavedTurnSettlementError::Capacity)?,
                    };
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::SavedInput {
                    caller,
                    mode,
                    input_bytes,
                    receive_input,
                } => {
                    checkpoint()?;
                    let _funding = input_funding
                        .take()
                        .context("saved input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        "saved input differs from its funded length"
                    );
                    revalidate()?;
                    let (source, input_identity, projection) =
                        decode_saved_input_request(&input, mode, &graph)?;
                    let pack = reacquire_saved_input_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-input@1.0")?;
                    let operation = OpName::parse("recover")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    let data = DataRoot::open_existing(&config.user_data_dir)
                        .map_err(|_| LegacySavedTurnSettlementError::Storage)?;
                    let handle = tokio::runtime::Handle::current();
                    let outcome = tokio::task::block_in_place(|| {
                        let recover = |row: OriginalSavedInputRow<'_>| {
                            handle.block_on(invoke_original_saved_input_recover_port(
                                port, source, row, &graph,
                            ))
                        };
                        if let Some(projection) = projection {
                            let permit = Arc::clone(
                                publish_permit
                                    .as_ref()
                                    .ok_or(LegacySavedTurnSettlementError::Revoked)?,
                            );
                            let authorize =
                                original_saved_turn_authority(OriginalSavedTurnAuthority {
                                    app: app.clone(),
                                    manager: Arc::clone(&manager),
                                    listener: Arc::clone(&listener),
                                    current: Arc::clone(&continue_current),
                                    permit,
                                    cancellation: cancellation.clone(),
                                    deadline: execution_deadline,
                                });
                            capture_legacy_saved_input_from_admitted_port(
                                &data,
                                &profile,
                                &input_identity,
                                &graph,
                                (execution_deadline, authorize),
                                || Ok(projection),
                                recover,
                            )
                        } else {
                            read_legacy_saved_input_from_admitted_port(
                                &data,
                                &profile,
                                &input_identity,
                                &graph,
                                execution_deadline,
                                || {
                                    revalidate()
                                        .map_err(|_| LegacySavedTurnSettlementError::Revoked)
                                },
                                recover,
                            )
                        }
                    })?;
                    let reply = match outcome {
                        OriginalSavedInputOutcome::Accepted(body) => Some(body),
                        OriginalSavedInputOutcome::Missing if mode == SavedInputMode::Restore => {
                            None
                        }
                        OriginalSavedInputOutcome::Missing => {
                            return Err(LegacySavedTurnSettlementError::Storage.into())
                        }
                        OriginalSavedInputOutcome::LegacyFallback => {
                            return Err(LegacySavedTurnSettlementError::RequiresLegacyCodec.into())
                        }
                    };
                    return Ok(PreparedReply {
                        wire: encode_saved_input_reply(reply.as_ref(), &graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::ScheduledSourceLedger {
                    caller,
                    operation,
                    input_bytes,
                    receive_input,
                } => {
                    checkpoint()?;
                    let _funding = input_funding
                        .take()
                        .context("scheduled source ledger input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        "scheduled source ledger input differs from its funded length"
                    );
                    revalidate()?;
                    reacquire_turn_start_pack_for(
                        &inspection,
                        listener.verified_source(),
                        caller.turn_start_caller(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let wire = tokio::task::block_in_place(|| {
                        execute_original_scheduled_source_ledger(
                            &data,
                            &profile,
                            operation,
                            &input,
                            &graph,
                            execution_deadline,
                            |phase| match phase {
                                OriginalSavedTurnCheck::Live => revalidate(),
                                OriginalSavedTurnCheck::Publish => {
                                    require_current_source()?;
                                    let permit = publish_permit
                                        .as_ref()
                                        .context("scheduled source ledger permit is missing")?;
                                    permit()?;
                                    require_current_source()
                                }
                            },
                        )
                    })?;
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::TurnStart {
                    caller,
                    action,
                    turn_id,
                    conversation_id,
                    conversation_revision,
                    input_digest,
                    source_digest,
                    calendar_source_key,
                } => {
                    let pack = reacquire_turn_start_pack_for(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-start@1.0")?;
                    let operation = OpName::parse(match action {
                        SavedTurnStartAction::Begin => "begin",
                        SavedTurnStartAction::Claim => "claim",
                    })?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            2,
                        )
                        .await?;
                    let data = DataRoot::open_existing(&config.user_data_dir)
                        .map_err(|_| LegacySavedTurnSettlementError::Storage)?;
                    let source = Arc::new(TurnStartSource {
                        data,
                        profile,
                        calendar_source_key,
                        turn_id,
                        source_digest,
                    });
                    let input = OriginalSavedTurnStartInput {
                        request: LegacySavedTurnStartRequest {
                            turn_id: &source.turn_id,
                            conversation_id: &conversation_id,
                            conversation_revision,
                            input_digest: &input_digest,
                        },
                        source_digest: &source.source_digest,
                    };
                    let permit = Arc::clone(
                        publish_permit
                            .as_ref()
                            .context("Turn start permit is missing")?,
                    );
                    let source_guard = Arc::clone(&source);
                    let source_budget = Arc::clone(&graph);
                    let mut authorize = original_saved_turn_authority(OriginalSavedTurnAuthority {
                        app: app.clone(),
                        manager: Arc::clone(&manager),
                        listener: Arc::clone(&listener),
                        current: Arc::clone(&continue_current),
                        permit,
                        cancellation: cancellation.clone(),
                        deadline: execution_deadline,
                    });
                    let authorize = move |phase| {
                        if matches!(phase, OriginalSavedTurnCheck::Publish) {
                            check_turn_start_source_digest(
                                &source_guard,
                                &source_budget,
                                execution_deadline,
                            )?;
                        }
                        authorize(phase)?;
                        check_turn_start_source_digest(
                            &source_guard,
                            &source_budget,
                            execution_deadline,
                        )
                    };
                    let handle = tokio::runtime::Handle::current();
                    let outcome = tokio::task::block_in_place(|| {
                        let evaluate = |step: OriginalSavedTurnStartStep<'_>| match step {
                            OriginalSavedTurnStartStep::Begin => handle.block_on(
                                invoke_original_saved_turn_begin_port(port, &input.request, &graph),
                            ),
                            OriginalSavedTurnStartStep::Claim(row) => {
                                handle.block_on(invoke_original_saved_turn_claim_port(
                                    port,
                                    row,
                                    &input.request,
                                    &graph,
                                ))
                            }
                        };
                        let execute = match action {
                            SavedTurnStartAction::Begin => {
                                begin_legacy_saved_turn_from_admitted_port
                            }
                            SavedTurnStartAction::Claim => {
                                claim_legacy_saved_turn_from_admitted_port
                            }
                        };
                        execute(
                            &source.data,
                            &source.profile,
                            &input,
                            &graph,
                            execution_deadline,
                            authorize,
                            evaluate,
                        )
                    })?;
                    let OriginalSavedTurnStartOutcome::Turn { body, claimed } = outcome else {
                        return Err(TurnStartRequiresLegacyCodec.into());
                    };
                    let wire = encode_turn_start_reply(&body, claimed, &graph)?;
                    if source.calendar_source_key.is_some() {
                        tokio::task::block_in_place(|| {
                            check_turn_start_source_digest(&source, &graph, execution_deadline)
                        })?;
                    }
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::TurnSettlement {
                    caller,
                    turn_id,
                    input_digest,
                    expected_revision,
                    result_reference,
                } => {
                    let pack = reacquire_turn_settlement_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.saved-turn-runtime.legacy-settlement@1.0")?;
                    let operation = OpName::parse("prepare")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            3,
                        )
                        .await?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let request = LegacySavedTurnSettlementRequest {
                        turn_id: &turn_id,
                        input_digest: &input_digest,
                        expected_revision,
                        result_reference: result_reference.as_bytes(),
                    };
                    let permit = Arc::clone(
                        publish_permit
                            .as_ref()
                            .context("Turn settlement permit is missing")?,
                    );
                    let authorize = original_saved_turn_authority(OriginalSavedTurnAuthority {
                        app: app.clone(),
                        manager: Arc::clone(&manager),
                        listener: Arc::clone(&listener),
                        current: Arc::clone(&continue_current),
                        permit,
                        cancellation: cancellation.clone(),
                        deadline: execution_deadline,
                    });
                    let handle = tokio::runtime::Handle::current();
                    let wire = tokio::task::block_in_place(|| {
                        settle_legacy_saved_turn_from_admitted_port(
                            &data,
                            &profile,
                            &request,
                            &graph,
                            execution_deadline,
                            authorize,
                            |row| {
                                handle.block_on(invoke_original_saved_turn_port(
                                    port, row, &request, &graph,
                                ))
                            },
                        )
                    })
                    .map_err(|error| match error {
                        LegacySavedTurnSettlementError::RequiresLegacyCodec => {
                            TurnSettlementRequiresLegacyCodec.into()
                        }
                        _ => anyhow::Error::from(error),
                    })?;
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::SavedOrchestration {
                    caller,
                    calendar_source,
                    input,
                } => {
                    let pack = reacquire_saved_orchestration_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let shape = ShapeRef::parse("local.saved-orchestration.legacy-step@1.0")?;
                    let operation = OpName::parse("advance")?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let source_data = calendar_source
                        .as_ref()
                        .map(|_| DataRoot::open_existing(&config.user_data_dir))
                        .transpose()
                        .map_err(|_| NativeArtifactError::Denied)?;
                    let validate_source = || -> Result<()> {
                        let Some(source) = calendar_source.as_ref() else {
                            return Ok(());
                        };
                        let data = source_data
                            .as_ref()
                            .context("Calendar source ledger root is unavailable")?;
                        tokio::task::block_in_place(|| {
                            assert_original_scheduled_source_digest(
                                data,
                                &profile,
                                &source.key,
                                &source.turn_id,
                                &source.source_digest,
                                &graph,
                                execution_deadline,
                            )
                        })
                        .map_err(|_| NativeArtifactError::Denied)?;
                        Ok(())
                    };
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    validate_source()?;
                    if calendar_source.is_some() {
                        revalidate()?;
                    }
                    let funding = input_funding
                        .take()
                        .context("saved orchestration input funding is missing")?;
                    let output =
                        invoke_original_saved_orchestration_port(port, input, funding).await?;
                    if calendar_source.is_some() {
                        revalidate()?;
                        validate_source()?;
                        revalidate()?;
                    }
                    return decode_bounded_data_reply(
                        output.as_str(),
                        SAVED_ORCHESTRATION_FRAME_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::ApplicationPresentation {
                    role,
                    input_bytes,
                    receive_input,
                } => {
                    checkpoint()?;
                    let funding = input_funding
                        .take()
                        .context("application presentation input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        "application presentation input differs from its funded length"
                    );
                    revalidate()?;
                    require_application_presentation_input_role(&input, role)?;
                    let pack = reacquire_application_presentation_pack(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.application-presentation.presentation@1.0")?;
                    let operation = OpName::parse("read")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    let output =
                        invoke_original_saved_orchestration_port(port, input, funding).await?;
                    return decode_bounded_data_reply(
                        output.as_str(),
                        APPLICATION_PRESENTATION_RESULT_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::ConversationComplete {
                    phase,
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let funding = input_funding
                        .take()
                        .context("Conversation completion input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    require_canonical_conversation_complete_input(&input, &graph)?;
                    let pack = reacquire_conversation_complete_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.conversation-complete.data@1.0")?;
                    let operation = OpName::parse(phase.operation())?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    let output =
                        invoke_original_saved_orchestration_port(port, input, funding).await?;
                    return decode_bounded_data_reply(
                        output.as_str(),
                        CONVERSATION_COMPLETE_RESULT_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::WorkflowMessages {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let funding = input_funding
                        .take()
                        .context("Workflow messages input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let pack = reacquire_workflow_messages_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.workflow-messages.data@1.0")?;
                    let operation = OpName::parse("build")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &operation,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    let output =
                        invoke_original_saved_orchestration_port(port, input, funding).await?;
                    return decode_bounded_data_reply(
                        output.as_str(),
                        WORKFLOW_MESSAGES_FRAME_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::AiGatewayData { operation, input } => {
                    let source = listener.verified_source();
                    let (pack, shape, function) = match operation {
                        AiGatewayDataOperation::Route(role) => (
                            reacquire_ai_routing_pack(&inspection, source, role, checkpoint)?,
                            AI_ROUTING_SHAPE,
                            AI_ROUTING_OPERATION,
                        ),
                        AiGatewayDataOperation::StreamResult => (
                            reacquire_stream_result_pack(&inspection, source, checkpoint)?,
                            STREAM_RESULT_SHAPE,
                            STREAM_RESULT_OPERATION,
                        ),
                        AiGatewayDataOperation::UsageCost(role) => (
                            reacquire_usage_cost_pack(&inspection, source, role, checkpoint)?,
                            USAGE_COST_SHAPE,
                            USAGE_COST_OPERATION,
                        ),
                        AiGatewayDataOperation::ToolIntents(role) => (
                            reacquire_tool_intents_pack(&inspection, source, role, checkpoint)?,
                            TOOL_INTENTS_SHAPE,
                            TOOL_INTENTS_OPERATION,
                        ),
                        AiGatewayDataOperation::RequestPrepare(role) => (
                            reacquire_request_prepare_pack(&inspection, source, role, checkpoint)?,
                            REQUEST_PREPARE_SHAPE,
                            REQUEST_PREPARE_OPERATION,
                        ),
                        AiGatewayDataOperation::Failover => (
                            reacquire_failover_pack(&inspection, source, checkpoint)?,
                            FAILOVER_SHAPE,
                            FAILOVER_OPERATION,
                        ),
                        AiGatewayDataOperation::GatewayResult(role) => (
                            reacquire_gateway_result_pack(&inspection, source, role, checkpoint)?,
                            GATEWAY_RESULT_SHAPE,
                            GATEWAY_RESULT_OPERATION,
                        ),
                        AiGatewayDataOperation::GatewayPolicy(role) => (
                            reacquire_gateway_policy_pack(&inspection, source, role, checkpoint)?,
                            GATEWAY_POLICY_SHAPE,
                            GATEWAY_POLICY_OPERATION,
                        ),
                    };
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &ShapeRef::parse(shape)?,
                            &OpName::parse(function)?,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    let funding = input_funding
                        .take()
                        .context("AI Gateway DATA input funding is missing")?;
                    let output =
                        invoke_original_saved_orchestration_port(port, input, funding).await?;
                    revalidate()?;
                    if output.as_str().is_empty() {
                        return Err(AiGatewayDataRequiresLegacyCodec.into());
                    }
                    return decode_bounded_data_reply(
                        output.as_str(),
                        AI_GATEWAY_DATA_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::SavedLocalChat {
                    role,
                    connection_id,
                    record_revision,
                    endpoint,
                    input,
                    project_response,
                    compile_request,
                    compile_policy,
                } => {
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_legacy_registry(&config.user_data_dir)
                        .map_err(|_| OriginalLocalChatError::RegistryUnavailable)?;
                    let bundle = saved_local_chat_dispatch_bundle(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    let adapter = if project_response {
                        reacquire_saved_local_chat_adapter(
                            &inspection,
                            listener.verified_source(),
                            role,
                            checkpoint,
                        )?
                    } else {
                        None
                    };
                    let response_shape = ShapeRef::parse(PROVIDER_ADAPTER_SHAPE)?;
                    let response_operation = OpName::parse(PROVIDER_ADAPTER_OPERATION)?;
                    let stream = role.is_stream();
                    let provider = LegacyLocalChatSelection {
                        connection_id: &connection_id,
                        record_revision,
                        endpoint: &endpoint,
                    };
                    let mut post =
                        async |body: &[u8], expected_policy: Option<&OriginalLocalChatPolicy>| {
                            post_original_local_chat(
                                &data,
                                OriginalLocalChatRequest {
                                    profile: &profile,
                                    provider,
                                    body,
                                    expected_policy,
                                    deadline: execution_deadline,
                                    cancellation: &cancellation,
                                },
                                &graph,
                                |phase| match phase {
                                    OriginalLocalChatCheck::Live => revalidate(),
                                    OriginalLocalChatCheck::Dispatch => {
                                        bundle.revalidate(&graph, checkpoint)?;
                                        revalidate()?;
                                        let permit = publish_permit.take().context(
                                            "saved local Provider dispatch permit is missing",
                                        )?;
                                        permit()?;
                                        require_current_source()
                                    }
                                },
                            )
                            .await
                        };
                    let (wire, projected) = if compile_request {
                        let adapter = adapter
                            .as_ref()
                            .filter(|pack| {
                                pack.manifest.version == PROVIDER_POLICY_ADAPTER_VERSION
                                    || (!compile_policy
                                        && pack.manifest.version
                                            == PROVIDER_REQUEST_ADAPTER_VERSION)
                            })
                            .ok_or(SavedLocalChatRequiresLegacyRequest)?;
                        let source = std::str::from_utf8(&input)
                            .map_err(|_| SavedLocalChatRequiresLegacyRequest)?;
                        let policy = compile_policy
                            .then(|| {
                                observe_original_local_chat_policy(
                                    &data, &profile, &provider, &graph,
                                )
                            })
                            .transpose()?;
                        let request_operation = OpName::parse(if compile_policy {
                            PROVIDER_POLICY_OPERATION
                        } else {
                            PROVIDER_REQUEST_OPERATION
                        })?;
                        let port = inspection
                            .prepare_declared_read_only_pair(
                                adapter,
                                [
                                    (
                                        &ShapeRef::parse(PROVIDER_REQUEST_SHAPE)?,
                                        &request_operation,
                                    ),
                                    (&response_shape, &response_operation),
                                ],
                                &profile,
                                execution_deadline,
                            )
                            .await?;
                        let (compiled, response_port) =
                            compile_original_local_chat(port, source, policy.as_ref(), &graph)
                                .await?;
                        let compiled = compiled.ok_or(SavedLocalChatRequiresLegacyRequest)?;
                        drop(input);
                        drop(input_funding.take());
                        let wire = post(compiled.as_bytes(), policy.as_ref()).await?;
                        drop(compiled);
                        drop(policy);
                        let projected = if let Ok(raw) = wire.as_str() {
                            revalidate()?;
                            project_original_local_chat(response_port, raw, stream, &graph).await?
                        } else {
                            None
                        };
                        (wire, projected)
                    } else {
                        let wire = post(&input, None).await?;
                        drop(input);
                        drop(input_funding.take());
                        let projected =
                            if let (Some(adapter), Ok(raw)) = (adapter.as_ref(), wire.as_str()) {
                                revalidate()?;
                                let port = inspection
                                    .prepare_declared_read_only_port(
                                        adapter,
                                        &response_shape,
                                        &response_operation,
                                        &profile,
                                        execution_deadline,
                                        0,
                                    )
                                    .await?;
                                project_original_local_chat(port, raw, stream, &graph).await?
                            } else {
                                None
                            };
                        (wire, projected)
                    };
                    return Ok(PreparedReply {
                        projected_local_chat: projected.is_some(),
                        wire: projected.unwrap_or(wire),
                        document: None,
                    });
                }
            };
            let input = CoreValue::parse_guest(&request, &graph)?;
            drop(request);
            let input_plan = apply
                .as_ref()
                .map(|plan| CoreValue::parse_guest(plan, &graph))
                .transpose()?;
            drop(apply);
            let pack = reacquire_provider_prepare_pack(
                &inspection,
                listener.verified_source(),
                checkpoint,
            )?;
            revalidate()?;
            let target =
                inspection.legacy_provider_registry(&config.user_data_dir, &identity.profile_id)?;
            let read = observe_registry(target, publishes.then_some(4))?;
            let output = match input_plan.as_ref() {
                Some(plan) => {
                    let staged = inspection
                        .stage_live_legacy_provider_commit(
                            &pack,
                            &identity.profile_id,
                            &input,
                            plan,
                            read,
                        )
                        .await;
                    if let Err(NativeArtifactError::ProviderRejected(error)) = &staged {
                        if error.code() == "limit-exceeded" {
                            registry_limit.store(true, Ordering::Release);
                        }
                    }
                    return decode_staged_reply(staged?, plan, &graph);
                }
                None => {
                    inspection
                        .invoke_live_legacy_provider_prepare(
                            &pack,
                            &identity.profile_id,
                            &input,
                            read,
                        )
                        .await?
                }
            };
            Ok::<_, anyhow::Error>(PreparedReply {
                wire: output.encode_guest(&graph)?,
                document: None,
                projected_local_chat: false,
            })
        });
        tokio::pin!(prepare);
        tokio::select! {
            result = &mut prepare => result,
            () = tokio::time::sleep_until(execution_deadline.into()) => {
                cancellation.cancel();
                prepare.await
            }
        }
    };
    let finished = inspection.finish().await;
    let execution_returned = outcome.is_ok();
    let (result, cleanup_verified) = match finished {
        Ok(sources) => {
            drop(sources);
            (
                revalidate().and_then(|()| {
                    let outcome = outcome.map_err(|error| anyhow!(error))?;
                    if outcome.is_err() && registry_limit.load(Ordering::Acquire) {
                        let error = if model_save {
                            NativeArtifactError::ModelRegistryLimitBeforePublish
                        } else {
                            NativeArtifactError::ProviderRegistryLimitBeforePublish
                        };
                        return Err(error.into());
                    }
                    let reply = outcome?;
                    if let Some(document) = reply.document {
                        let target = registry
                            .lock()
                            .map_err(|_| anyhow!("Registry lock unavailable"))?
                            .take()
                            .context("native staging lost its Registry lock")?;
                        let checkpoint_count = Cell::new(0);
                        target.publish(document.as_bytes(), || {
                            revalidate().map_err(publication_checkpoint_error)?;
                            if let Some(permit) = &publish_permit {
                                // The second checkpoint is the Store's final guard before rename.
                                match checkpoint_count.replace(checkpoint_count.get() + 1) {
                                    0 => (),
                                    1 => permit().map_err(publication_checkpoint_error)?,
                                    _ => return Err(NativeArtifactError::Denied),
                                }
                            }
                            Ok(())
                        })?;
                    }
                    Ok(if let Some(pending) = linked_conversation_read {
                        RegistryResponse::LinkedConversationRead {
                            wire: reply.wire,
                            publication: LinkedConversationPublication {
                                runtime: runtime.clone(),
                                pending,
                            },
                        }
                    } else if reply.projected_local_chat {
                        RegistryResponse::ProjectedLocalChat(reply.wire)
                    } else {
                        RegistryResponse::Wire(reply.wire)
                    })
                }),
                execution_returned,
            )
        }
        // These are emitted by finish after the Store has retired and all
        // physical inspection work has joined.
        Err(
            error @ NativeArtifactError::Execution(
                NativeDataIoError::Cancelled | NativeDataIoError::Deadline,
            ),
        ) => (Err(error.into()), execution_returned),
        Err(error) => (Err(error.into()), false),
    };
    drop(registry);
    drop(publish_permit);
    drop(continue_current);
    drop(config);
    drop(app);
    drop(custody);
    (
        Ok(Prepared {
            manager,
            listener,
            result,
        }),
        cleanup_verified,
    )
}

struct OriginalSavedTurnAuthority {
    app: AppHandle,
    manager: Arc<ApplicationProcessManager>,
    listener: Arc<ProviderPrepareListener>,
    current: ContinueCurrent,
    permit: ContinueCurrent,
    cancellation: CoreCancellation,
    deadline: Instant,
}

struct TurnStartSource {
    data: DataRoot,
    profile: ProfileId,
    calendar_source_key: Option<String>,
    turn_id: String,
    source_digest: String,
}

fn check_turn_start_source_digest(
    source: &TurnStartSource,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
) -> std::result::Result<(), LegacySavedTurnSettlementError> {
    let Some(key) = source.calendar_source_key.as_deref() else {
        return Ok(());
    };
    assert_original_scheduled_source_digest(
        &source.data,
        &source.profile,
        key,
        &source.turn_id,
        &source.source_digest,
        budget,
        deadline,
    )
    .map_err(|_| LegacySavedTurnSettlementError::Revoked)
}

fn original_saved_turn_authority(
    authority: OriginalSavedTurnAuthority,
) -> impl FnMut(OriginalSavedTurnCheck) -> std::result::Result<(), LegacySavedTurnSettlementError> {
    move |phase| {
        const REVOKED: LegacySavedTurnSettlementError = LegacySavedTurnSettlementError::Revoked;
        let check = || {
            check_live(authority.deadline, Some(&authority.cancellation)).map_err(|_| REVOKED)?;
            if !authority.listener.owns_socket() {
                return Err(REVOKED);
            }
            authority
                .manager
                .require_provider_prepare_admission(&authority.listener)
                .map_err(|_| REVOKED)?;
            let config = authority.app.try_state::<AppConfig>().ok_or(REVOKED)?;
            require_current_launch_identity(&config, &authority.listener.verified_source().identity)
                .map_err(|_| REVOKED)
        };
        check()?;
        match phase {
            OriginalSavedTurnCheck::Live => (authority.current)(),
            OriginalSavedTurnCheck::Publish => (authority.permit)(),
        }
        .map_err(|_| REVOKED)?;
        check()
    }
}

fn encode_turn_start_reply(
    body: &CoreBuffer,
    claimed: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer, LegacySavedTurnSettlementError> {
    if body.len() > TURN_READ_REPLY_LIMIT {
        return Err(LegacySavedTurnSettlementError::Capacity);
    }
    let prefix: &[u8] = if claimed {
        b"{\"claimed\":true,\"turn\":"
    } else {
        b"{\"claimed\":false,\"turn\":"
    };
    let row_end = prefix.len() + body.len();
    CoreBuffer::write_exact(row_end + 1, budget, |output| {
        output[..prefix.len()].copy_from_slice(prefix);
        output[prefix.len()..row_end].copy_from_slice(body.as_bytes());
        output[row_end] = b'}';
        Ok(())
    })
    .map_err(|_| LegacySavedTurnSettlementError::Capacity)
}

fn decode_saved_input_request<'a>(
    body: &'a [u8],
    mode: SavedInputMode,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<
    (
        &'a str,
        OriginalSavedInputIdentity,
        Option<OriginalSavedInputProjection>,
    ),
    LegacySavedTurnSettlementError,
> {
    use LegacySavedTurnSettlementError as SavedInputError;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request<'a> {
        #[serde(borrow)]
        source: &'a RawValue,
        #[serde(borrow)]
        projection: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Source<'a> {
        #[serde(borrow)]
        request: SourceKey<'a>,
    }
    #[derive(Deserialize)]
    struct SourceKey<'a> {
        turn_id: &'a str,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Projection<'a> {
        accepted_digest: &'a str,
        #[serde(borrow)]
        context: &'a RawValue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ProjectionFields<'a> {
        kind: &'a str,
        #[serde(borrow, rename = "task_context")]
        _task_context: &'a RawValue,
        #[serde(borrow, rename = "resolved_chat_references")]
        _resolved_chat_references: &'a RawValue,
        #[serde(borrow, rename = "target_settings")]
        _target_settings: &'a RawValue,
    }

    let request: Request<'_> =
        serde_json::from_slice(body).map_err(|_| SavedInputError::InvalidRequest)?;
    let source = request.source.get();
    let key: Source<'_> =
        serde_json::from_str(source).map_err(|_| SavedInputError::InvalidRequest)?;
    let turn_id = key.request.turn_id;
    if turn_id.is_empty() || turn_id.len() > 256 {
        return Err(SavedInputError::InvalidRequest);
    }
    let identity = OriginalSavedInputIdentity {
        turn_id: CoreBuffer::copy_from(turn_id.as_bytes(), budget)
            .map_err(|_| SavedInputError::Capacity)?,
        // The authenticated Host sends its canonical original document.
        // The Wasm recover port checks this digest against independently validated JSON
        // before a retained input can be returned or a new projection can be committed.
        source_digest: Digest::hash(source.as_bytes()),
    };
    let projection = match mode {
        SavedInputMode::Restore if request.projection.get() == "null" => None,
        SavedInputMode::Restore => return Err(SavedInputError::InvalidRequest),
        SavedInputMode::Bind => {
            let projected: Projection<'_> = serde_json::from_str(request.projection.get())
                .map_err(|_| SavedInputError::InvalidRequest)?;
            let context = projected.context.get();
            if context.len() > TURN_READ_REPLY_LIMIT {
                return Err(SavedInputError::Capacity);
            }
            let fields: ProjectionFields<'_> =
                serde_json::from_str(context).map_err(|_| SavedInputError::InvalidRequest)?;
            if fields.kind != "tobkiri.saved.input-projection.v1" {
                return Err(SavedInputError::InvalidRequest);
            }
            Some(OriginalSavedInputProjection {
                identity: OriginalSavedInputIdentity {
                    turn_id: identity.turn_id.share(),
                    source_digest: identity.source_digest.clone(),
                },
                accepted_digest: Digest::parse(projected.accepted_digest)
                    .map_err(|_| SavedInputError::InvalidRequest)?,
                context: CoreBuffer::copy_from(context.as_bytes(), budget)
                    .map_err(|_| SavedInputError::Capacity)?,
            })
        }
    };
    Ok((source, identity, projection))
}

fn encode_saved_input_reply(
    body: Option<&CoreBuffer>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer, LegacySavedTurnSettlementError> {
    const PREFIX: &[u8] = b"{\"accepted\":";
    let body = body.map_or(b"null".as_slice(), CoreBuffer::as_bytes);
    let end = PREFIX.len() + body.len();
    if end >= SAVED_INPUT_FRAME_LIMIT {
        return Err(LegacySavedTurnSettlementError::Capacity);
    }
    CoreBuffer::write_exact(end + 1, budget, |output| {
        output[..PREFIX.len()].copy_from_slice(PREFIX);
        output[PREFIX.len()..end].copy_from_slice(body);
        output[end] = b'}';
        Ok(())
    })
    .map_err(|_| LegacySavedTurnSettlementError::Capacity)
}

fn uses_provider_settings_projection(role: OriginalProviderSnapshotRole) -> bool {
    use OriginalProviderSnapshotRole::{
        Adapter, CommandDatasource, ConversationCompleteHealth, Gateway, GatewayHealth,
        ModelAccessCatalog, ModelAccessRead, ModelSave, ModelSearch, ReviewerHealth, ShellSettings,
        Workflow, WorkflowHealth,
    };

    match role {
        ShellSettings | ModelSave | ModelSearch | CommandDatasource => true,
        Adapter(_)
        | Gateway { .. }
        | GatewayHealth { .. }
        | ConversationCompleteHealth
        | ReviewerHealth(_)
        | Workflow { .. }
        | WorkflowHealth { .. }
        | ModelAccessRead
        | ModelAccessCatalog => false,
    }
}

fn provider_snapshot_error(error: NativeArtifactError) -> anyhow::Error {
    match &error {
        NativeArtifactError::TooLarge => ProviderSnapshotRequiresLegacyRead.into(),
        NativeArtifactError::ProviderRejected(error)
            if matches!(error.code(), "invalid" | "limit-exceeded") =>
        {
            ProviderSnapshotRequiresLegacyRead.into()
        }
        _ => error.into(),
    }
}

fn require_model_access_projection_phase(
    input: &[u8],
    expected: ModelAccessProjectionPhase,
) -> Result<&str, SavedOrchestrationStepError> {
    #[derive(Deserialize)]
    struct PhaseBinding {
        phase: ModelAccessProjectionPhase,
    }

    let request = std::str::from_utf8(input).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    if !request.trim_start().starts_with('{') {
        return Err(SavedOrchestrationStepError::Invalid);
    }
    let binding: PhaseBinding =
        serde_json::from_str(request).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    if binding.phase != expected {
        return Err(SavedOrchestrationStepError::Invalid);
    }
    Ok(request)
}

fn model_registry_error(error: NativeArtifactError) -> anyhow::Error {
    match &error {
        NativeArtifactError::TooLarge => ModelRegistryRequiresLegacyRead.into(),
        NativeArtifactError::ModelRegistryRejected(error)
            if matches!(error.code(), "unavailable" | "limit-exceeded") =>
        {
            ModelRegistryRequiresLegacyRead.into()
        }
        _ => error.into(),
    }
}

fn require_application_presentation_input_role(
    input: &[u8],
    role: ApplicationPresentationRole,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Input<'a> {
        #[serde(borrow)]
        kind: &'a RawValue,
    }

    // The trusted Host sends canonical JSON. Borrow only the dispatch field and
    // let the admitted guest validate the other fields and their limits.
    let input: Input<'_> =
        serde_json::from_slice(input).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    let kind = match role {
        ApplicationPresentationRole::Settings | ApplicationPresentationRole::Catalog => r#""ui""#,
        ApplicationPresentationRole::Commands => r#""commands""#,
    };
    if input.kind.get() != kind {
        return Err(NativeArtifactError::Denied.into());
    }
    Ok(())
}

fn require_canonical_conversation_complete_input(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let json_error = |error| match error {
        AllocationError::Invalid | AllocationError::Depth => {
            SavedOrchestrationStepError::Invalid.into()
        }
        AllocationError::Unavailable => anyhow::Error::from(error),
        _ => SavedOrchestrationStepError::Capacity.into(),
    };
    let value = CoreValue::parse_guest(input, budget).map_err(json_error)?;
    if value.object().is_none()
        || value.encode_guest(budget).map_err(json_error)?.as_bytes() != input
    {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    Ok(())
}

fn decode_bounded_data_reply(
    output: &str,
    limit: usize,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    if output.len() > limit {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    let raw: &RawValue =
        serde_json::from_str(output).context("native DATA port returned invalid JSON")?;
    ensure!(
        raw.get().starts_with('{'),
        "native DATA port returned a non-object result"
    );
    let wire = CoreBuffer::copy_from(output.as_bytes(), budget)
        .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn conversation_registry_error(error: NativeArtifactError) -> anyhow::Error {
    match &error {
        NativeArtifactError::TooLarge => ConversationRegistryRequiresLegacyRead.into(),
        NativeArtifactError::ConversationRegistryRejected(error)
            if matches!(error.code(), "unavailable" | "limit-exceeded") =>
        {
            ConversationRegistryRequiresLegacyRead.into()
        }
        _ => error.into(),
    }
}

fn linked_conversation_read_error(error: NativeArtifactError) -> anyhow::Error {
    if matches!(&error, NativeArtifactError::ConversationRegistryRejected(rejected)
        if matches!(rejected.code(), "invalid" | "not-found"))
    {
        return ConversationRegistryRequiresLegacyRead.into();
    }
    conversation_registry_error(error)
}

fn model_save_staging_error(error: NativeArtifactError) -> anyhow::Error {
    match &error {
        // The fixed Save export reserves these codes for compatibility limits.
        NativeArtifactError::ModelRegistryRejected(error)
            if matches!(error.code(), "unavailable" | "limit-exceeded") =>
        {
            ModelRegistryRequiresLegacyRead.into()
        }
        _ => error.into(),
    }
}

fn conversation_write_staging_error(error: NativeArtifactError) -> anyhow::Error {
    match &error {
        NativeArtifactError::TooLarge => ConversationWriteRequiresLegacyRead.into(),
        NativeArtifactError::ConversationRegistryRejected(error)
            if matches!(error.code(), "unavailable" | "limit-exceeded") =>
        {
            ConversationWriteRequiresLegacyRead.into()
        }
        _ => error.into(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationConfirmationReply<'a> {
    confirmed: bool,
    #[serde(borrow)]
    conversation_id: std::borrow::Cow<'a, str>,
    conversation_revision: u64,
    #[serde(rename = "store_revision")]
    _store_revision: u64,
}

fn decode_conversation_confirmation_reply(
    staged: CoreValue,
    conversation_id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let owner_result = staged
        .get_key("owner_result")
        .context("native Conversation confirmation omitted its owner result")?;
    let owner_result = owner_result
        .as_str()
        .context("native Conversation confirmation returned a non-string owner result")?;
    if owner_result.len() > CONVERSATION_CONFIRMATION_LIMIT {
        return Err(ConversationWriteRequiresLegacyRead.into());
    }
    let result: ConversationConfirmationReply<'_> = serde_json::from_str(owner_result)
        .context("native Conversation confirmation returned an invalid owner result")?;
    ensure!(
        result.conversation_id == conversation_id && result.conversation_revision > 0,
        "native Conversation confirmation returned a different owner result"
    );
    let next = staged
        .get_key("next_document")
        .context("native Conversation confirmation omitted its replacement decision")?;
    let document = match next.inspect() {
        CoreRef::Null => None,
        CoreRef::Str(raw) if result.confirmed && raw.starts_with('{') && raw.ends_with('}') => {
            Some(CoreBuffer::copy_from(raw.as_bytes(), budget)?)
        }
        _ => {
            return Err(anyhow!(
                "native Conversation confirmation returned an invalid document"
            ))
        }
    };
    Ok(PreparedReply {
        // Preserve the original owner's exact text, including field order and whitespace.
        wire: CoreBuffer::copy_from(owner_result.as_bytes(), budget)?,
        document,
        projected_local_chat: false,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationAppendReply<'a> {
    action: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    message: &'a RawValue,
    conversation_revision: u64,
    store_revision: i64,
}

fn decode_conversation_append_reply(
    staged: CoreValue,
    expected_revision: u64,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let owner_result = staged
        .get_key("owner_result")
        .context("native Conversation append omitted its owner result")?;
    let owner_result = owner_result
        .as_str()
        .context("native Conversation append returned a non-string owner result")?;
    if owner_result.len() > CONVERSATION_APPEND_LIMIT {
        return Err(ConversationWriteRequiresLegacyRead.into());
    }
    let result: ConversationAppendReply<'_> = serde_json::from_str(owner_result)
        .context("native Conversation append returned an invalid owner result")?;
    ensure!(
        result.action == "message_appended"
            && result.message.get().starts_with('{')
            && expected_revision.checked_add(1) == Some(result.conversation_revision),
        "native Conversation append returned a different owner result"
    );
    if result.store_revision <= 0 {
        return Err(ConversationWriteRequiresLegacyRead.into());
    }
    let next = staged
        .get_key("next_document")
        .context("native Conversation append omitted its replacement document")?;
    let document = next
        .as_str()
        .filter(|raw| raw.starts_with('{') && raw.ends_with('}'))
        .context("native Conversation append returned an invalid document")?;
    Ok(PreparedReply {
        wire: CoreBuffer::copy_from(owner_result.as_bytes(), budget)?,
        document: Some(CoreBuffer::copy_from(document.as_bytes(), budget)?),
        projected_local_chat: false,
    })
}

fn decode_model_save_reply(
    staged: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let owner_result = staged
        .get_key("owner_result")
        .context("native Model staging omitted its owner result")?;
    let owner_result = owner_result
        .as_str()
        .context("native Model staging returned a non-string owner result")?;
    ensure!(
        owner_result.len() <= MODEL_SAVE_REPLY_LIMIT
            && owner_result.starts_with('{')
            && owner_result.ends_with('}'),
        "native Model staging returned an invalid owner result"
    );
    let document = staged
        .get_key("document")
        .context("native Model staging omitted its document")?;
    let document = match document.inspect() {
        CoreRef::Null => None,
        CoreRef::Str(raw) if raw.ends_with('\n') => {
            Some(CoreBuffer::copy_from(raw.as_bytes(), budget)?)
        }
        _ => return Err(anyhow!("native Model staging returned an invalid document")),
    };
    Ok(PreparedReply {
        // CPython owns this JSON. Preserve its spelling and numeric literals.
        wire: CoreBuffer::copy_from(owner_result.as_bytes(), budget)?,
        document,
        projected_local_chat: false,
    })
}

fn decode_conversation_read_reply(
    output: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    decode_owner_read_reply(
        output,
        budget,
        CONVERSATION_READ_REPLY_LIMIT,
        ConversationRegistryRequiresLegacyRead,
    )
}

fn decode_linked_child_reply(
    output: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Linked<'a> {
        #[serde(borrow)]
        conversation: &'a RawValue,
        #[serde(borrow, rename = "parent_context")]
        _parent: &'a RawValue,
    }
    let owner = output
        .get_key("owner_result")
        .context("linked Conversation omitted owner data")?;
    let owner = owner
        .as_str()
        .context("linked Conversation owner data is not text")?;
    let linked: Linked<'_> = serde_json::from_str(owner)?;
    let row = linked.conversation.get();
    ensure!(
        row.starts_with('{'),
        "linked Conversation child is not an object"
    );
    let mut wire = CoreBuffer::builder(budget, CONVERSATION_READ_REPLY_LIMIT);
    wire.append(b"{\"conversation\":")?;
    wire.append(row.as_bytes())?;
    wire.append(b"}")?;
    Ok(PreparedReply {
        wire: wire.finish()?,
        document: None,
        projected_local_chat: false,
    })
}

fn decode_model_resolve_reply(
    output: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    decode_owner_read_reply(
        output,
        budget,
        MODEL_RESOLVE_REPLY_LIMIT,
        ModelRegistryRequiresLegacyRead,
    )
}

fn decode_owner_read_reply(
    output: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
    limit: usize,
    oversized: impl Into<anyhow::Error>,
) -> Result<PreparedReply> {
    let owner_result = output
        .get_key("owner_result")
        .context("native Registry read omitted its owner result")?;
    let owner_result = owner_result
        .as_str()
        .context("native Registry read returned a non-string owner result")?;
    ensure!(
        owner_result.starts_with('{') && owner_result.ends_with('}'),
        "native Registry read returned an invalid owner result"
    );
    if owner_result.len() > limit {
        return Err(oversized.into());
    }
    Ok(PreparedReply {
        // CPython owns the result, including its numeric literals and spelling.
        wire: CoreBuffer::copy_from(owner_result.as_bytes(), budget)?,
        document: None,
        projected_local_chat: false,
    })
}

fn decode_staged_reply(
    staged: CoreValue,
    plan: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let document = staged
        .get_key("document")
        .context("native Provider staging omitted its document")?;
    let raw = document
        .as_str()
        .context("native Provider staged document is invalid")?;
    let reply = staged
        .get_key("result")
        .context("native Provider staging omitted its result")?;
    let expected = plan
        .get_key("provider_instance_id")
        .context("native Provider plan omitted its connection")?;
    let configured = reply
        .get_key("provider_instance_id")
        .context("native Provider staging omitted its connection")?;
    ensure!(
        reply
            .get_key("configured")
            .and_then(|value| value.as_bool())
            == Some(true)
            && expected.as_str().is_some()
            && configured.as_str() == expected.as_str()
            && raw.ends_with('\n'),
        "native Provider staging returned a different result"
    );
    Ok(PreparedReply {
        wire: reply.encode_guest(budget)?,
        document: Some(CoreBuffer::copy_from(raw.as_bytes(), budget)?),
        projected_local_chat: false,
    })
}

fn registry_read(
    registry: Arc<Mutex<Option<NativeRegistry>>>,
    registry_limit: Arc<AtomicBool>,
    continue_current: ContinueCurrent,
    cancellation: CoreCancellation,
    deadline: Instant,
    locked_observation: Option<usize>,
) -> LegacyRegistryRead {
    let mut observations = 0;
    Box::new(move |budget| {
        observations += 1;
        let mut registry = registry
            .lock()
            .map_err(|_| anyhow!("Registry lock unavailable"))?;
        let registry = registry
            .as_mut()
            .context("native Registry is unavailable")?;
        let observed = if locked_observation == Some(observations) {
            registry.observe_locked(budget, || {
                check_live(deadline, Some(&cancellation))
                    .and_then(|()| continue_current())
                    .and_then(|()| check_live(deadline, Some(&cancellation)))
                    .map_err(publication_checkpoint_error)
            })
        } else {
            registry.observe(budget)
        };
        if matches!(
            &observed,
            Err(NativeArtifactError::ProviderRegistryLimitBeforePublish
                | NativeArtifactError::ModelRegistryLimitBeforePublish)
        ) {
            registry_limit.store(true, Ordering::Release);
        }
        Ok(observed?)
    })
}

fn publication_checkpoint_error(error: anyhow::Error) -> NativeArtifactError {
    error.downcast().unwrap_or(NativeArtifactError::Denied)
}

fn check_live(deadline: Instant, cancellation: Option<&CoreCancellation>) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(NativeArtifactError::from(NativeDataIoError::Deadline).into());
    }
    if cancellation.is_some_and(CoreCancellation::is_cancelled) {
        return Err(NativeArtifactError::from(NativeDataIoError::Cancelled).into());
    }
    Ok(())
}

fn guarded_registry_read(
    mut read: LegacyRegistryRead,
    continue_current: ContinueCurrent,
    cancellation: CoreCancellation,
    deadline: Instant,
) -> LegacyRegistryRead {
    Box::new(move |budget| {
        let check = || {
            check_live(deadline, Some(&cancellation))?;
            continue_current()?;
            check_live(deadline, Some(&cancellation))
        };
        check()?;
        let observed = read(budget);
        check()?;
        observed
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tobkiri_core::{AllocationBudget, AllocationError, AllocationRequest};

    struct TestBudget;

    impl AllocationBudget for TestBudget {
        fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn saved_local_chat_charges_all_owned_input_and_requires_a_dispatch_permit() {
        use crate::host_contract::ExecutionProfileIdentity;
        use OriginalSavedLocalChatRole::{Generate, SideChatGenerate, SideChatStream, Stream};

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let orchestration =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let roles = [Generate, Stream, SideChatGenerate, SideChatStream];
        let proofs = roles.map(|role| {
            VerifiedRegistryLaunch::test_saved_local_chat_proof(identity.clone(), "catalog", role)
        });
        for role in roles {
            let mut connection_id = String::with_capacity(64);
            connection_id.push_str("provider");
            let mut endpoint = String::with_capacity(128);
            endpoint.push_str("http://127.0.0.1:8080/v1");
            let mut input = Vec::with_capacity(LEGACY_LOCAL_CHAT_REQUEST_LIMIT);
            input.extend_from_slice(b"{}");
            let expected = connection_id.capacity() + endpoint.capacity() + input.capacity();
            let request = NativeRegistryRequest::SavedLocalChat {
                role,
                connection_id,
                record_revision: 1,
                endpoint,
                input,
                project_response: false,
                compile_request: false,
                compile_policy: false,
            };
            assert!(!request.has_launch_proof(&orchestration));
            for (granted, proof) in roles.into_iter().zip(&proofs) {
                assert_eq!(request.has_launch_proof(proof), role == granted);
            }
            assert!(request.requires_publication_permit());
            assert_eq!(request.input_capacity().unwrap(), expected);
        }
    }

    #[test]
    fn provider_snapshot_checks_the_exact_role_and_selects_its_projection() {
        use crate::host_contract::ExecutionProfileIdentity;
        use tobkiri_harness_native::{
            OriginalReviewerHealthRole, OriginalWorkflowHealthCaller,
            OriginalWorkflowSnapshotCaller, OriginalWorkflowSnapshotEntry,
        };

        use OriginalModelResolveRole::{Generate, QuoteGenerate, QuoteStream, Stream};
        use OriginalProviderSnapshotRole::{
            Adapter, CommandDatasource, ConversationCompleteHealth, Gateway, GatewayHealth,
            ModelAccessCatalog, ModelAccessRead, ModelSave, ModelSearch, ReviewerHealth,
            ShellSettings, Workflow, WorkflowHealth,
        };
        use OriginalWorkflowSnapshotCaller::{
            AudioSpeech, AudioTranscribe, Messages, MessagesAdapter, Text, TextAdapter,
        };
        use OriginalWorkflowSnapshotEntry::{
            Advance, Cancel, Selected, StepExecute, StepResume, StepRetry,
        };

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let adapter_roles = [
            OriginalSavedLocalChatRole::Generate,
            OriginalSavedLocalChatRole::Stream,
            OriginalSavedLocalChatRole::SideChatGenerate,
            OriginalSavedLocalChatRole::SideChatStream,
        ];
        let chat_proofs = adapter_roles.map(|role| {
            VerifiedRegistryLaunch::test_saved_local_chat_proof(identity.clone(), "catalog", role)
        });
        let orchestration =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let snapshot_roles = adapter_roles
            .into_iter()
            .map(Adapter)
            .chain(
                [Generate, Stream, QuoteGenerate, QuoteStream]
                    .into_iter()
                    .flat_map(|role| {
                        [false, true].into_iter().flat_map(move |side_chat| {
                            [
                                Gateway { role, side_chat },
                                GatewayHealth { role, side_chat },
                            ]
                        })
                    }),
            )
            .chain(
                [
                    Text,
                    Messages,
                    TextAdapter,
                    MessagesAdapter,
                    AudioTranscribe,
                    AudioSpeech,
                ]
                .into_iter()
                .flat_map(|caller| {
                    [
                        Advance,
                        Cancel,
                        Selected,
                        StepExecute,
                        StepResume,
                        StepRetry,
                    ]
                    .map(|entry| Workflow { caller, entry })
                }),
            )
            .chain(
                OriginalWorkflowHealthCaller::ALL
                    .into_iter()
                    .flat_map(|caller| {
                        OriginalWorkflowSnapshotEntry::ALL
                            .map(|entry| WorkflowHealth { caller, entry })
                    }),
            )
            .chain([
                ModelAccessRead,
                ModelAccessCatalog,
                ConversationCompleteHealth,
            ])
            .chain(OriginalReviewerHealthRole::ALL.map(ReviewerHealth))
            .map(|role| (role, false))
            .chain(
                [ShellSettings, ModelSave, ModelSearch, CommandDatasource].map(|role| (role, true)),
            )
            .collect::<Vec<_>>();
        let snapshot_proofs = snapshot_roles
            .iter()
            .map(|&(role, _)| {
                VerifiedRegistryLaunch::test_provider_snapshot_proof(
                    identity.clone(),
                    "catalog",
                    role,
                )
            })
            .collect::<Vec<_>>();
        for &(role, settings_projection) in &snapshot_roles {
            let snapshot = NativeRegistryRequest::ProviderSnapshot { role };
            assert_eq!(uses_provider_settings_projection(role), settings_projection);
            assert!(!snapshot.requires_publication_permit());
            assert_eq!(snapshot.input_capacity().unwrap(), 0);
            assert!(!snapshot.has_launch_proof(&orchestration));
            assert!(chat_proofs
                .iter()
                .all(|proof| !snapshot.has_launch_proof(proof)));
            for (&(granted, _), proof) in snapshot_roles.iter().zip(&snapshot_proofs) {
                assert_eq!(snapshot.has_launch_proof(proof), role == granted);
            }
        }
    }

    #[test]
    fn saved_local_chat_rejects_empty_and_oversized_input_allocations() {
        let request = |input| NativeRegistryRequest::SavedLocalChat {
            role: OriginalSavedLocalChatRole::Stream,
            connection_id: "provider".into(),
            record_revision: 1,
            endpoint: "http://127.0.0.1:8080/v1".into(),
            input,
            project_response: false,
            compile_request: false,
            compile_policy: false,
        };
        let empty = request(Vec::new()).input_capacity().unwrap_err();
        assert!(matches!(
            empty.downcast_ref::<OriginalLocalChatError>(),
            Some(OriginalLocalChatError::Transport(
                LegacyLocalChatHttpError::InvalidRequest
            ))
        ));
        let mut oversized = Vec::with_capacity(LEGACY_LOCAL_CHAT_REQUEST_LIMIT + 1);
        oversized.extend_from_slice(b"{}");
        let limit = request(oversized).input_capacity().unwrap_err();
        assert!(matches!(
            limit.downcast_ref::<OriginalLocalChatError>(),
            Some(OriginalLocalChatError::Transport(
                LegacyLocalChatHttpError::Capacity
            ))
        ));
    }

    #[test]
    fn saved_orchestration_uses_its_own_proof_and_funds_transport_capacity() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let request = |caller, size| {
            let mut input = Vec::with_capacity(size);
            input.extend_from_slice(b"{}");
            NativeRegistryRequest::SavedOrchestration {
                caller,
                calendar_source: None,
                input,
            }
        };
        for granted in
            std::iter::once(None).chain(SavedOrchestrationCaller::ALL.into_iter().map(Some))
        {
            let proof = match granted {
                Some(caller) => VerifiedRegistryLaunch::test_saved_orchestration_proof_for(
                    identity.clone(),
                    "catalog",
                    caller,
                ),
                None => VerifiedRegistryLaunch::test_conversation_append_proof(
                    identity.clone(),
                    "catalog",
                ),
            };
            for caller in SavedOrchestrationCaller::ALL {
                let job = request(caller, SAVED_ORCHESTRATION_FRAME_LIMIT);
                assert_eq!(job.has_launch_proof(&proof), Some(caller) == granted);
                assert!(!job.requires_publication_permit());
                assert_eq!(
                    job.input_capacity().unwrap(),
                    SAVED_ORCHESTRATION_FRAME_LIMIT
                );
                let binding = Some(CalendarSourceBinding {
                    key: "job/day:1".to_owned(),
                    turn_id: "calendar:turn".to_owned(),
                    source_digest: format!("sha256:{}", "a".repeat(64)),
                });
                let bound = NativeRegistryRequest::SavedOrchestration {
                    caller,
                    calendar_source: binding.clone(),
                    input: {
                        let mut input = Vec::with_capacity(SAVED_ORCHESTRATION_FRAME_LIMIT);
                        input.extend_from_slice(b"{}");
                        input
                    },
                };
                let expected_bound_proof = Some(caller) == granted
                    && saved_orchestration_source_caller(caller).is_some_and(|source_caller| {
                        proof.permits_scheduled_source_ledger(source_caller)
                    });
                assert_eq!(bound.has_launch_proof(&proof), expected_bound_proof);
                if caller == SavedOrchestrationCaller::Ordinary {
                    continue;
                }
                assert_eq!(
                    bound.input_capacity().unwrap(),
                    SAVED_ORCHESTRATION_FRAME_LIMIT
                );
                let metadata_capacity = binding.as_ref().unwrap().key.capacity()
                    + binding.as_ref().unwrap().turn_id.capacity()
                    + binding.as_ref().unwrap().source_digest.capacity();
                assert_eq!(bound.auxiliary_input_capacity().unwrap(), metadata_capacity);
                assert_eq!(
                    bound.envelope_capacity().unwrap(),
                    SAVED_ORCHESTRATION_FRAME_LIMIT + metadata_capacity
                );
            }
        }
        assert_eq!(
            request(
                SavedOrchestrationCaller::Calendar,
                SAVED_ORCHESTRATION_FRAME_LIMIT + 1
            )
            .input_capacity()
            .unwrap_err()
            .downcast::<SavedOrchestrationStepError>()
            .unwrap(),
            SavedOrchestrationStepError::Capacity
        );
        let empty = NativeRegistryRequest::SavedOrchestration {
            caller: SavedOrchestrationCaller::Calendar,
            calendar_source: None,
            input: Vec::new(),
        };
        assert_eq!(
            empty
                .input_capacity()
                .unwrap_err()
                .downcast::<SavedOrchestrationStepError>()
                .unwrap(),
            SavedOrchestrationStepError::Invalid
        );
        let saved_turn_binding = NativeRegistryRequest::SavedOrchestration {
            caller: SavedOrchestrationCaller::Ordinary,
            calendar_source: Some(CalendarSourceBinding {
                key: "job".into(),
                turn_id: "turn".into(),
                source_digest: format!("sha256:{}", "a".repeat(64)),
            }),
            input: b"{}".to_vec(),
        };
        assert_eq!(
            saved_turn_binding
                .envelope_capacity()
                .unwrap_err()
                .downcast::<SavedOrchestrationStepError>()
                .unwrap(),
            SavedOrchestrationStepError::Invalid
        );
    }

    #[test]
    fn calendar_source_ledger_jobs_use_only_the_matching_calendar_chain() {
        use crate::host_contract::ExecutionProfileIdentity;
        use OriginalScheduledLedgerOperation::*;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        for granted in [
            SavedTurnStartCaller::SavedTurn,
            SavedTurnStartCaller::SideChat,
            SavedTurnStartCaller::Calendar,
            SavedTurnStartCaller::CalendarManual,
        ] {
            let proof = VerifiedRegistryLaunch::test_turn_start_proof_for(
                identity.clone(),
                "catalog",
                granted,
            );
            for caller in [
                ScheduledSourceLedgerCaller::Calendar,
                ScheduledSourceLedgerCaller::CalendarManual,
                ScheduledSourceLedgerCaller::CalendarStatus,
            ] {
                for (operation, write) in [
                    (Admit, true),
                    (RecoverSource, false),
                    (BindSource, true),
                    (HasSource, false),
                    (BindDestination, true),
                    (Finish, true),
                ] {
                    let request = NativeRegistryRequest::ScheduledSourceLedger {
                        caller,
                        operation,
                        input_bytes: SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT,
                        receive_input: Box::new(|_| panic!("admission cannot read the body")),
                    };
                    let expected = matches!(
                        (granted, caller),
                        (
                            SavedTurnStartCaller::Calendar,
                            ScheduledSourceLedgerCaller::Calendar
                                | ScheduledSourceLedgerCaller::CalendarStatus,
                        ) | (
                            SavedTurnStartCaller::CalendarManual,
                            ScheduledSourceLedgerCaller::CalendarManual,
                        )
                    );
                    assert_eq!(request.has_launch_proof(&proof), expected);
                    assert!(request.uses_funded_input());
                    assert_eq!(request.requires_publication_permit(), write);
                    assert_eq!(
                        request.input_capacity().unwrap(),
                        SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT
                    );
                }
            }
        }
    }

    #[test]
    fn saved_input_job_checks_mode_proof_and_funded_body() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let ordinary = VerifiedRegistryLaunch::test_saved_input_proof_for(
            identity.clone(),
            "catalog",
            SavedTurnStartCaller::SavedTurn,
        );
        let side = VerifiedRegistryLaunch::test_saved_input_proof_for(
            identity.clone(),
            "catalog",
            SavedTurnStartCaller::SideChat,
        );
        let calendar_proof = VerifiedRegistryLaunch::test_calendar_saved_input_proof(
            identity.clone(),
            "catalog",
            SavedTurnStartCaller::Calendar,
        );
        let manual_proof = VerifiedRegistryLaunch::test_calendar_saved_input_proof(
            identity,
            "catalog",
            SavedTurnStartCaller::CalendarManual,
        );
        for mode in [SavedInputMode::Restore, SavedInputMode::Bind] {
            let job = NativeRegistryRequest::SavedInput {
                caller: SavedInputCaller::SavedTurn,
                mode,
                input_bytes: SAVED_INPUT_FRAME_LIMIT,
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            assert!(job.has_launch_proof(&ordinary));
            assert!(!job.has_launch_proof(&side));
            assert!(!job.has_launch_proof(&calendar_proof));
            assert!(!job.has_launch_proof(&manual_proof));
            assert!(job.uses_funded_input());
            assert_eq!(
                job.requires_publication_permit(),
                mode == SavedInputMode::Bind
            );
            assert_eq!(job.input_capacity().unwrap(), SAVED_INPUT_FRAME_LIMIT);
            for caller in [
                SavedInputCaller::Calendar,
                SavedInputCaller::CalendarManual,
                SavedInputCaller::CalendarStatus,
            ] {
                let calendar = NativeRegistryRequest::SavedInput {
                    caller,
                    mode,
                    input_bytes: SAVED_INPUT_FRAME_LIMIT,
                    receive_input: Box::new(|_| panic!("admission cannot read the body")),
                };
                assert!(!calendar.has_launch_proof(&ordinary));
                assert!(!calendar.has_launch_proof(&side));
                assert_eq!(
                    calendar.has_launch_proof(&calendar_proof),
                    matches!(
                        caller,
                        SavedInputCaller::Calendar | SavedInputCaller::CalendarStatus
                    )
                );
                assert_eq!(
                    calendar.has_launch_proof(&manual_proof),
                    caller == SavedInputCaller::CalendarManual
                );
                assert!(calendar.uses_funded_input());
                assert_eq!(
                    calendar.requires_publication_permit(),
                    mode == SavedInputMode::Bind
                );
                assert_eq!(calendar.input_capacity().unwrap(), SAVED_INPUT_FRAME_LIMIT);
            }
        }
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let source = r#"{"request":{"turn_id":"turn"}}"#;
        let digest = Digest::hash(source.as_bytes());
        let context = r#"{"kind":"tobkiri.saved.input-projection.v1","resolved_chat_references":null,"target_settings":{},"task_context":null}"#;
        let body = format!(
            r#"{{"projection":{{"accepted_digest":"{digest}","context":{context}}},"source":{source}}}"#
        );
        assert!(
            decode_saved_input_request(body.as_bytes(), SavedInputMode::Restore, &budget).is_err()
        );
        let (decoded, observed, projection) =
            decode_saved_input_request(body.as_bytes(), SavedInputMode::Bind, &budget).unwrap();
        assert_eq!(decoded, source);
        assert_eq!(observed.source_digest, digest);
        assert_eq!(observed.turn_id.as_bytes(), b"turn");
        let projection = projection.unwrap();
        assert_eq!(projection.accepted_digest, digest);
        assert_eq!(projection.context.as_bytes(), context.as_bytes());
        let read = format!(r#"{{"projection":null,"source":{source}}}"#);
        assert!(
            decode_saved_input_request(read.as_bytes(), SavedInputMode::Bind, &budget).is_err()
        );
        assert!(
            decode_saved_input_request(read.as_bytes(), SavedInputMode::Restore, &budget)
                .unwrap()
                .2
                .is_none()
        );
        assert!(decode_saved_input_request(
            format!(r#"{{"source":{source}}}"#).as_bytes(),
            SavedInputMode::Restore,
            &budget
        )
        .is_err());
        assert_eq!(
            encode_saved_input_reply(None, &budget).unwrap().as_bytes(),
            br#"{"accepted":null}"#
        );
    }

    #[test]
    fn application_presentation_funds_only_its_exact_role_and_declared_input() {
        use crate::host_contract::ExecutionProfileIdentity;
        use ApplicationPresentationRole::{Catalog, Commands, Settings};

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unverified =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        for role in [Settings, Catalog, Commands] {
            let proof = VerifiedRegistryLaunch::test_application_presentation_proof(
                identity.clone(),
                "catalog",
                role,
            );
            for candidate in [Settings, Catalog, Commands] {
                let request = NativeRegistryRequest::ApplicationPresentation {
                    role: candidate,
                    input_bytes: APPLICATION_PRESENTATION_INPUT_LIMIT,
                    receive_input: Box::new(|_| panic!("admission cannot read the body")),
                };
                assert_eq!(request.has_launch_proof(&proof), candidate == role);
                assert!(!request.has_launch_proof(&unverified));
                assert!(!request.requires_publication_permit());
                assert_eq!(
                    request.input_capacity().unwrap(),
                    APPLICATION_PRESENTATION_INPUT_LIMIT
                );
            }
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (
                APPLICATION_PRESENTATION_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let request = NativeRegistryRequest::ApplicationPresentation {
                role: Settings,
                input_bytes,
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            assert_eq!(
                request
                    .input_capacity()
                    .unwrap_err()
                    .downcast::<SavedOrchestrationStepError>()
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn model_access_projection_funds_input_under_its_exact_read_only_proof() {
        use crate::host_contract::ExecutionProfileIdentity;
        use ModelAccessProjectionPhase::{Policy, PrepareCatalog, ProjectCatalog};
        use OriginalProviderSnapshotRole::{ModelAccessCatalog, ModelAccessRead};

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let roles = [ModelAccessRead, ModelAccessCatalog];
        let raw_proofs = roles.map(|role| {
            VerifiedRegistryLaunch::test_provider_snapshot_proof(identity.clone(), "catalog", role)
        });
        let projection_proofs = roles.map(|role| {
            VerifiedRegistryLaunch::test_model_access_projection_proof(
                identity.clone(),
                "catalog",
                role,
            )
        });
        for (phase, expected_role) in [
            (Policy, ModelAccessRead),
            (PrepareCatalog, ModelAccessCatalog),
            (ProjectCatalog, ModelAccessCatalog),
        ] {
            let make_request = |input_bytes| NativeRegistryRequest::ModelAccessProjection {
                phase,
                input_bytes,
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            let request = make_request(MODEL_ACCESS_PROJECTION_INPUT_LIMIT);
            assert_eq!(phase.role(), expected_role);
            for ((role, raw_proof), projection_proof) in
                roles.into_iter().zip(&raw_proofs).zip(&projection_proofs)
            {
                assert!(!request.has_launch_proof(raw_proof));
                assert_eq!(
                    request.has_launch_proof(projection_proof),
                    role == expected_role
                );
            }
            assert!(request.uses_funded_input());
            assert!(!request.requires_publication_permit());
            assert_eq!(
                request.input_capacity().unwrap(),
                MODEL_ACCESS_PROJECTION_INPUT_LIMIT
            );
        }
    }

    #[test]
    fn model_access_projection_binds_the_body_phase_and_preserves_the_original_json() {
        use ModelAccessProjectionPhase::{Policy, PrepareCatalog, ProjectCatalog};

        let body = r#"{"catalog":{"nested":{"phase":"policy","number":9007199254740993}},"provider_instance_id":"connection/work","phase":"project-catalog"}"#;
        assert_eq!(
            require_model_access_projection_phase(body.as_bytes(), ProjectCatalog).unwrap(),
            body
        );
        for phase in [Policy, PrepareCatalog] {
            assert_eq!(
                require_model_access_projection_phase(body.as_bytes(), phase),
                Err(SavedOrchestrationStepError::Invalid)
            );
        }
        for invalid in [
            b"null".as_slice(),
            br#"["policy"]"#,
            br#"{"catalog":{"phase":"policy"}}"#,
            br#"{"phase":"policy","phase":"prepare-catalog"}"#,
            br#"{"phase":"policy","ph\u0061se":"prepare-catalog"}"#,
            br#"{"phase":"policy"}{}"#,
            b"{\"phase\":\"policy\",\"provider_instance_id\":\"\xff\"}",
        ] {
            assert_eq!(
                require_model_access_projection_phase(invalid, Policy),
                Err(SavedOrchestrationStepError::Invalid)
            );
        }
    }

    #[test]
    fn workflow_messages_job_requires_its_own_proof_before_funding() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_conversation_complete_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_workflow_messages_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::WorkflowMessages {
            input_bytes,
            receive_input: Box::new(|_| panic!("admission cannot read the body")),
        };
        let valid = request(WORKFLOW_MESSAGES_FRAME_LIMIT);
        assert!(!valid.has_launch_proof(&other));
        assert!(valid.has_launch_proof(&proof));
        assert!(valid.uses_funded_input());
        assert!(!valid.requires_publication_permit());
        assert_eq!(
            valid.input_capacity().unwrap(),
            WORKFLOW_MESSAGES_FRAME_LIMIT
        );
        let error = request(WORKFLOW_MESSAGES_FRAME_LIMIT + 1)
            .input_capacity()
            .unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&SavedOrchestrationStepError::Capacity)
        );
    }

    #[test]
    fn conversation_complete_funds_only_the_admitted_read_only_phases() {
        use crate::host_contract::ExecutionProfileIdentity;
        use ConversationCompletePhase::{Finish, Prepare};

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_conversation_complete_proof(identity, "catalog");
        for (phase, operation, capacity) in [
            (Prepare, "prepare", 1024 * 1024),
            (Finish, "finish", 512 * 1024),
        ] {
            let request = |input_bytes| NativeRegistryRequest::ConversationComplete {
                phase,
                input_bytes,
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            assert_eq!(phase.operation(), operation);
            assert!(!request(capacity).has_launch_proof(&other));
            assert!(request(capacity).has_launch_proof(&proof));
            assert!(request(capacity).uses_funded_input());
            assert!(!request(capacity).requires_publication_permit());
            assert_eq!(request(capacity).input_capacity().unwrap(), capacity);
            for (invalid, expected) in [
                (0, SavedOrchestrationStepError::Invalid),
                (capacity + 1, SavedOrchestrationStepError::Capacity),
            ] {
                let error = request(invalid).input_capacity().unwrap_err();
                assert_eq!(error.downcast_ref(), Some(&expected));
            }
        }
    }

    #[test]
    fn conversation_complete_requires_a_canonical_object_before_entering_wasm() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for input in [
            r#"{"messages":[{"content":"猫","role":"user"}],"model":"local"}"#,
            r#"{"status":"ok","value":{"content":"猫","usage":{"total_tokens":2}}}"#,
        ] {
            assert!(
                require_canonical_conversation_complete_input(input.as_bytes(), &budget).is_ok()
            );
        }
        for input in [
            b"null".as_slice(),
            b"[]",
            b" {}",
            br#"{"model":"local","messages":[]}"#,
            br#"{"messages":[],"messages":[]}"#,
            br#"{"a":9007199254740992}"#,
            br#"{"a":0.5}"#,
            br#"{"model":"\u732b"}"#,
            b"{\"model\":\"\xff\"}",
        ] {
            let error = require_canonical_conversation_complete_input(input, &budget).unwrap_err();
            assert_eq!(
                error.downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }
    }

    #[test]
    fn application_presentation_body_cannot_cross_the_signed_role() {
        use ApplicationPresentationRole::{Catalog, Commands, Settings};

        let ui = br#"{"kind":"ui","model_options":[]}"#;
        let commands = br#"{"kind":"commands"}"#;
        assert!(require_application_presentation_input_role(ui, Settings).is_ok());
        assert!(require_application_presentation_input_role(ui, Catalog).is_ok());
        assert!(require_application_presentation_input_role(commands, Commands).is_ok());
        for (body, role) in [
            (ui.as_slice(), Commands),
            (commands.as_slice(), Settings),
            (commands.as_slice(), Catalog),
        ] {
            let error = require_application_presentation_input_role(body, role).unwrap_err();
            assert!(matches!(
                error.downcast_ref(),
                Some(NativeArtifactError::Denied)
            ));
        }
        for body in [
            br#"{}"#.as_slice(),
            br#"{"kind":"ui","kind":"commands"}"#,
            b"{\"\xff\":1}",
        ] {
            let error = require_application_presentation_input_role(body, Settings).unwrap_err();
            assert_eq!(
                error.downcast::<SavedOrchestrationStepError>().unwrap(),
                SavedOrchestrationStepError::Invalid
            );
        }
    }

    #[test]
    fn saved_orchestration_returns_only_bounded_original_object_bytes() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let output = r#" {"kind":"intent", "sample":"日本語"} "#;
        let reply =
            decode_bounded_data_reply(output, SAVED_ORCHESTRATION_FRAME_LIMIT, &budget).unwrap();
        assert_eq!(reply.wire.as_bytes(), output.as_bytes());
        assert!(reply.document.is_none());
        for invalid in ["null", "[]", "{broken}", "{} {}"] {
            assert!(
                decode_bounded_data_reply(invalid, SAVED_ORCHESTRATION_FRAME_LIMIT, &budget)
                    .is_err()
            );
        }
        let oversized = format!(
            "{{\"data\":\"{}\"}}",
            "a".repeat(SAVED_ORCHESTRATION_FRAME_LIMIT)
        );
        let Err(error) =
            decode_bounded_data_reply(&oversized, SAVED_ORCHESTRATION_FRAME_LIMIT, &budget)
        else {
            panic!("accepted an oversized result");
        };
        assert_eq!(
            error.downcast::<SavedOrchestrationStepError>().unwrap(),
            SavedOrchestrationStepError::Capacity
        );
    }

    #[test]
    fn confirmation_request_only_accepts_its_role_proof_and_accounts_for_terminal() {
        use crate::host_contract::ExecutionProfileIdentity;
        use OriginalSavedReceiptRole::SavedTurn;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let make_request = |caller, size| NativeRegistryRequest::ConversationConfirmation {
            caller,
            conversation_id: "conversation".into(),
            terminal: vec![b' '; size],
        };
        for granted in OriginalSavedReceiptRole::RECEIPT_CALLERS {
            let confirmation = VerifiedRegistryLaunch::test_conversation_confirmation_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            let receipt = VerifiedRegistryLaunch::test_saved_receipt_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            let read = VerifiedRegistryLaunch::test_turn_read_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            for caller in OriginalSavedReceiptRole::RECEIPT_CALLERS {
                let request = make_request(caller, CONVERSATION_CONFIRMATION_LIMIT);
                assert_eq!(request.has_launch_proof(&confirmation), caller == granted);
                assert!(!request.has_launch_proof(&receipt));
                assert!(!request.has_launch_proof(&read));
                assert!(request.requires_publication_permit());
                assert_eq!(
                    request.input_capacity().unwrap(),
                    CONVERSATION_CONFIRMATION_LIMIT + "conversation".len(),
                );
            }
        }
        assert!(make_request(SavedTurn, 0).input_capacity().is_err());
        assert!(make_request(SavedTurn, CONVERSATION_CONFIRMATION_LIMIT + 1)
            .input_capacity()
            .is_err());
    }

    #[test]
    fn turn_read_requires_its_own_role_proof_and_has_no_publication_permit() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        for (granted, settlement_caller) in [
            (
                OriginalSavedReceiptRole::SavedTurn,
                SettlementCaller::SavedTurn,
            ),
            (
                OriginalSavedReceiptRole::SavedReconcile,
                SettlementCaller::SavedReconcile,
            ),
            (
                OriginalSavedReceiptRole::SideChatTurn,
                SettlementCaller::SideChatTurn,
            ),
            (
                OriginalSavedReceiptRole::SideChatReconcile,
                SettlementCaller::SideChatReconcile,
            ),
        ] {
            let read = VerifiedRegistryLaunch::test_turn_read_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            let writer = VerifiedRegistryLaunch::test_conversation_confirmation_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            let receipt = VerifiedRegistryLaunch::test_saved_receipt_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            let settlement = VerifiedRegistryLaunch::test_turn_settlement_proof(
                identity.clone(),
                "catalog:fixture",
                settlement_caller,
            );
            assert!(!read.permits_conversation_confirmation(granted));
            for caller in OriginalSavedReceiptRole::RECEIPT_CALLERS {
                let request = NativeRegistryRequest::TurnRead {
                    caller,
                    turn_id: "turn".to_owned(),
                };
                assert_eq!(request.has_launch_proof(&read), caller == granted);
                assert!(!request.has_launch_proof(&writer));
                assert!(!request.has_launch_proof(&receipt));
                assert!(!request.has_launch_proof(&settlement));
                assert!(!request.requires_publication_permit());
                assert_eq!(request.input_capacity().unwrap(), "turn".len());
            }
        }
    }

    #[test]
    fn confirmation_preserves_the_four_owner_fields_and_distinguishes_no_op() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let owner = r#"{"store_revision":9007199254740993, "confirmed":true,"conversation_id":"conv","conversation_revision":4}"#;
        let replacement = r#"{"conversations": {}, "revision": 9007199254740993}"#;
        let decode = |owner: &str, next_document: Option<&str>| {
            let staged = serde_json::json!({"owner_result": owner, "next_document": next_document});
            let staged =
                CoreValue::parse_guest(&serde_json::to_vec(&staged).unwrap(), &budget).unwrap();
            decode_conversation_confirmation_reply(staged, "conv", &budget)
        };
        let promoted = decode(owner, Some(replacement)).unwrap();
        assert_eq!(promoted.wire.as_bytes(), owner.as_bytes());
        assert_eq!(
            promoted.document.unwrap().as_bytes(),
            replacement.as_bytes()
        );
        let replay = decode(owner, None).unwrap();
        assert_eq!(replay.wire.as_bytes(), owner.as_bytes());
        assert!(replay.document.is_none());

        let declined = owner.replace(":true", ":false");
        let no_op = decode(&declined, None).unwrap();
        assert_eq!(no_op.wire.as_bytes(), declined.as_bytes());
        assert!(no_op.document.is_none());
        assert!(decode(&declined, Some(replacement)).is_err());
        assert!(decode(owner, Some("[]")).is_err());
        assert!(decode(&owner.replace("\"conv\"", "\"another\""), Some(replacement)).is_err());
        assert!(decode(&format!(r#"{{"extra":null,{}"#, &owner[1..]), None).is_err());
        let oversized = format!("{}{}", " ".repeat(CONVERSATION_CONFIRMATION_LIMIT), owner);
        let Err(error) = decode(&oversized, None) else {
            panic!("accepted an oversized owner result");
        };
        assert!(error.is::<ConversationWriteRequiresLegacyRead>());
    }

    #[test]
    fn append_requires_its_own_launch_proof_and_funds_the_raw_request() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let confirmation = VerifiedRegistryLaunch::test_conversation_confirmation_proof(
            identity.clone(),
            "catalog:fixture",
            OriginalSavedReceiptRole::SavedTurn,
        );
        let operation = |caller, capacity| NativeRegistryRequest::ConversationAppend {
            caller,
            request: vec![b' '; capacity],
            expected_revision: 2,
        };
        let callers = [
            ConversationAppendCaller::SavedTurn,
            ConversationAppendCaller::SideChat,
        ];
        for granted in callers {
            let proof = VerifiedRegistryLaunch::test_conversation_append_proof_for(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            for caller in callers {
                let append = operation(caller, CONVERSATION_APPEND_LIMIT);
                assert_eq!(append.has_launch_proof(&proof), caller == granted);
                assert!(!append.has_launch_proof(&confirmation));
                assert!(append.requires_publication_permit());
                assert_eq!(append.input_capacity().unwrap(), CONVERSATION_APPEND_LIMIT);
                assert!(operation(caller, 0).input_capacity().is_err());
                assert!(operation(caller, CONVERSATION_APPEND_LIMIT + 1)
                    .input_capacity()
                    .is_err());
            }
        }
    }

    #[test]
    fn append_preserves_the_exact_owner_result_and_requires_replacement() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let owner = r#"{"message": {"id":"会話", "precise":9007199254740993}, "action":"message_appended","conversation_revision":3,"store_revision":9007199254740993}"#;
        let replacement = r#"{"conversations": {}, "revision": 9007199254740993}"#;
        let decode = |owner: &str, next_document: Option<&str>| {
            let staged = serde_json::json!({"owner_result": owner, "next_document": next_document});
            let staged =
                CoreValue::parse_guest(&serde_json::to_vec(&staged).unwrap(), &budget).unwrap();
            decode_conversation_append_reply(staged, 2, &budget)
        };
        let appended = decode(owner, Some(replacement)).unwrap();
        assert_eq!(appended.wire.as_bytes(), owner.as_bytes());
        assert_eq!(
            appended.document.unwrap().as_bytes(),
            replacement.as_bytes()
        );
        assert!(decode(owner, None).is_err());
        assert!(decode(owner, Some("[]")).is_err());
        for invalid in [
            owner.replace("message_appended", "message_updated"),
            owner.replace(
                r#""conversation_revision":3"#,
                r#""conversation_revision":4"#,
            ),
            owner.replace(
                r#""store_revision":9007199254740993"#,
                r#""store_revision":0"#,
            ),
            owner.replace(r#"{"id":"会話", "precise":9007199254740993}"#, "null"),
            format!(r#"{{"extra":null,{}"#, &owner[1..]),
        ] {
            assert!(decode(&invalid, Some(replacement)).is_err());
        }
        let oversized = format!("{}{}", " ".repeat(CONVERSATION_APPEND_LIMIT), owner);
        let Err(error) = decode(&oversized, Some(replacement)) else {
            panic!("accepted an oversized owner result");
        };
        assert!(error.is::<ConversationWriteRequiresLegacyRead>());
    }

    #[test]
    fn model_save_accounts_for_both_input_buffers() {
        let mut request = Vec::with_capacity(32);
        request.extend(b"{}");
        let mut provider = Vec::with_capacity(64);
        provider.extend(b"{}");
        let expected = request.capacity() + provider.capacity();
        assert_eq!(
            NativeRegistryRequest::ModelSave { request, provider }
                .input_capacity()
                .unwrap(),
            expected
        );
        assert!(NativeRegistryRequest::ModelSave {
            request: b"{}".to_vec(),
            provider: Vec::new(),
        }
        .input_capacity()
        .is_err());
    }

    #[test]
    fn model_save_sends_the_opaque_owner_result_and_keeps_the_document_local() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let owner = r#"{"z": 9007199254740993, "a": NaN}"#;
        let document = "{\"private\":true}\n";
        let staged = serde_json::json!({
            "result": {"public": true},
            "owner_result": owner,
            "document": document,
        });
        let staged =
            CoreValue::parse_guest(&serde_json::to_vec(&staged).unwrap(), &budget).unwrap();
        let reply = decode_model_save_reply(staged, &budget).unwrap();
        assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
        assert_eq!(reply.document.unwrap().as_bytes(), document.as_bytes());
    }

    #[test]
    fn model_save_distinguishes_a_no_op_from_an_invalid_document() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let no_op = CoreValue::parse_guest(
            br#"{"result":{},"owner_result":"{}","document":null}"#,
            &budget,
        )
        .unwrap();
        assert!(decode_model_save_reply(no_op, &budget)
            .unwrap()
            .document
            .is_none());
        let invalid = CoreValue::parse_guest(
            br#"{"result":{},"owner_result":"{}","document":"{}"}"#,
            &budget,
        )
        .unwrap();
        assert!(decode_model_save_reply(invalid, &budget).is_err());
    }

    #[test]
    fn conversation_get_keeps_the_original_owner_result_and_has_no_document() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let owner =
            r#"{"conversation": {"id": "会話", "precise": 9007199254740993, "number": NaN}}"#;
        let output = serde_json::json!({"owner_result": owner});
        let output =
            CoreValue::parse_guest(&serde_json::to_vec(&output).unwrap(), &budget).unwrap();
        let snapshot = decode_owner_read_reply(
            output.clone(),
            &budget,
            PROVIDER_SNAPSHOT_REPLY_LIMIT,
            ProviderSnapshotRequiresLegacyRead,
        )
        .unwrap();
        assert_eq!(snapshot.wire.as_bytes(), owner.as_bytes());
        assert!(snapshot.document.is_none());
        assert!(!snapshot.projected_local_chat);
        assert!(provider_snapshot_error(NativeArtifactError::TooLarge)
            .is::<ProviderSnapshotRequiresLegacyRead>());
        for error in [NativeArtifactError::Denied, NativeArtifactError::Integrity] {
            assert!(!provider_snapshot_error(error).is::<ProviderSnapshotRequiresLegacyRead>());
        }
        let reply = decode_conversation_read_reply(output, &budget).unwrap();
        assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
        let row = r#"{"id":"child","precise":9007199254740993,"cost":-0.0}"#;
        let linked = serde_json::json!({
            "owner_result": format!(r#"{{"conversation":{row},"parent_context":{{"id":"parent"}}}}"#),
            "parent_read": r#"{"conversation":{"messages":["private parent history"]}}"#,
        });
        let output =
            CoreValue::parse_guest(&serde_json::to_vec(&linked).unwrap(), &budget).unwrap();
        let child = decode_linked_child_reply(output, &budget).unwrap();
        assert_eq!(
            child.wire.as_str().unwrap(),
            format!(r#"{{"conversation":{row}}}"#)
        );
        assert!(child.document.is_none());
        assert!(reply.document.is_none());
        let linked = serde_json::json!({
            "owner_result": owner,
            "parent_read": r#"{"conversation":{"messages":["private parent history"]}}"#,
        });
        let output =
            CoreValue::parse_guest(&serde_json::to_vec(&linked).unwrap(), &budget).unwrap();
        let reply = decode_conversation_read_reply(output, &budget).unwrap();
        assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
    }

    #[test]
    fn linked_conversation_context_requires_its_own_read_proof() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let receipt = VerifiedRegistryLaunch::test_saved_receipt_proof(
            identity.clone(),
            "catalog:fixture",
            OriginalSavedReceiptRole::SavedTurn,
        );
        let linked = VerifiedRegistryLaunch::test_linked_conversation_context_proof(
            identity,
            "catalog:fixture",
        );
        let request = NativeRegistryRequest::LinkedConversationContext {
            conversation_id: "child".into(),
        };
        assert!(!request.has_launch_proof(&receipt));
        assert!(request.has_launch_proof(&linked));
        assert!(!request.requires_publication_permit());
        assert!(!request.uses_funded_input());
        assert_eq!(request.input_capacity().unwrap(), "child".len());
        for mode in [
            LinkedConversationReadMode::Retain,
            LinkedConversationReadMode::Reuse,
            LinkedConversationReadMode::RetainForRecheck,
            LinkedConversationReadMode::RecheckChild,
            LinkedConversationReadMode::RecheckParent,
        ] {
            let request = NativeRegistryRequest::LinkedConversationRead {
                conversation_id: "child".into(),
                nonce: *b"0123456789abcdef0123456789abcdef",
                mode,
            };
            assert!(!request.has_launch_proof(&receipt));
            assert!(request.has_launch_proof(&linked));
            assert!(!request.requires_publication_permit());
        }

        let listener = Arc::new(());
        let other_listener = Arc::new(());
        let nonce = *b"0123456789abcdef0123456789abcdef";
        let now = Instant::now();
        let slot = Mutex::new(None);
        let take = |listener: &Arc<()>, nonce: &[u8; 32], mode| {
            PendingLinkedConversationRead::take(&slot, listener, nonce, mode, |state| *state)
        };
        for expected in [
            LinkedConversationReadMode::Reuse,
            LinkedConversationReadMode::RecheckChild,
            LinkedConversationReadMode::RecheckParent,
        ] {
            *slot.lock().unwrap() = Some(PendingLinkedConversationRead {
                deadline: now + Duration::from_secs(60),
                listener: listener.clone(),
                nonce,
                state: expected,
            });
            assert!(take(&other_listener, &nonce, expected).is_none());
            assert!(take(&listener, b"fedcba9876543210fedcba9876543210", expected).is_none());
            assert!(take(&listener, &nonce, LinkedConversationReadMode::Retain).is_none());
            assert_eq!(take(&listener, &nonce, expected).unwrap().state, expected);
            assert!(take(&listener, &nonce, expected).is_none());
        }
        *slot.lock().unwrap() = Some(PendingLinkedConversationRead {
            deadline: now,
            listener: listener.clone(),
            nonce,
            state: LinkedConversationReadMode::RecheckParent,
        });
        assert!(take(&listener, &nonce, LinkedConversationReadMode::RecheckParent).is_none());
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn saved_receipt_keeps_null_and_opaque_original_evidence_without_a_document() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for owner in [
            r#"{"receipt": null}"#,
            r#"{"receipt": {"message_id": "保存", "precise": 9007199254740993, "cost": -0.0}}"#,
        ] {
            let output = serde_json::json!({"owner_result": owner});
            let output =
                CoreValue::parse_guest(&serde_json::to_vec(&output).unwrap(), &budget).unwrap();
            let reply = decode_conversation_read_reply(output, &budget).unwrap();
            assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
            assert!(reply.document.is_none());
        }
    }

    #[test]
    fn saved_receipt_request_requires_its_own_caller_proof() {
        use crate::host_contract::ExecutionProfileIdentity;
        use OriginalSavedReceiptRole::{
            SavedReconcile, SavedTurn, SideChatReconcile, SideChatTurn,
        };

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let conversation = NativeRegistryRequest::ConversationGet {
            caller: ConversationReadCaller::SavedTurn,
            conversation_id: "stored".into(),
        };
        let list = NativeRegistryRequest::ConversationList;
        let proof = VerifiedRegistryLaunch::test_conversation_list_proof(
            identity.clone(),
            "catalog:fixture",
        );
        assert!(list.has_launch_proof(&proof));
        assert!(!list.requires_publication_permit());
        assert_eq!(list.input_capacity().unwrap(), 0);
        assert!(!conversation.has_launch_proof(&proof));
        let callers = [SavedTurn, SavedReconcile, SideChatTurn, SideChatReconcile];
        for granted in callers {
            let proof = VerifiedRegistryLaunch::test_saved_receipt_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            assert!(!conversation.has_launch_proof(&proof));
            assert!(!list.has_launch_proof(&proof));
            for caller in callers {
                let request = NativeRegistryRequest::ConversationReceipt {
                    caller,
                    turn_id: "turn".into(),
                };
                assert_eq!(request.has_launch_proof(&proof), caller == granted);
                assert!(!request.requires_publication_permit());
                assert!(!request.uses_funded_input());
                assert_eq!(request.input_capacity().unwrap(), "turn".len());
            }
            for caller in callers {
                let read = NativeRegistryRequest::TurnRead {
                    caller,
                    turn_id: "turn".into(),
                };
                let confirmation = NativeRegistryRequest::ConversationConfirmation {
                    caller,
                    conversation_id: "stored".into(),
                    terminal: b"{}".to_vec(),
                };
                assert!(!read.has_launch_proof(&proof));
                assert!(!confirmation.has_launch_proof(&proof));
            }
        }
    }

    #[test]
    fn conversation_get_bounds_the_owner_result_and_rejects_invalid_shapes() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"owner_result": {"conversation": {}}}),
            serde_json::json!({"owner_result": "null"}),
            serde_json::json!({"owner_result": "[{}]"}),
        ] {
            let invalid =
                CoreValue::parse_guest(&serde_json::to_vec(&invalid).unwrap(), &budget).unwrap();
            let Err(error) = decode_conversation_read_reply(invalid, &budget) else {
                panic!("accepted an invalid owner result");
            };
            assert!(!error.is::<ConversationRegistryRequiresLegacyRead>());
        }

        let prefix = r#"{"conversation":{"content":""#;
        let suffix = r#""}}"#;
        for extra in [0, 1] {
            let padding =
                "a".repeat(CONVERSATION_READ_REPLY_LIMIT - prefix.len() - suffix.len() + extra);
            let owner = format!("{prefix}{padding}{suffix}");
            let output = serde_json::json!({"owner_result": owner});
            let output =
                CoreValue::parse_guest(&serde_json::to_vec(&output).unwrap(), &budget).unwrap();
            let result = decode_conversation_read_reply(output, &budget);
            if extra == 0 {
                assert_eq!(result.unwrap().wire.len(), CONVERSATION_READ_REPLY_LIMIT);
            } else {
                let Err(error) = result else {
                    panic!("accepted an oversized owner result");
                };
                assert!(error.is::<ConversationRegistryRequiresLegacyRead>());
            }
        }
    }

    #[test]
    fn conversation_get_distinguishes_capacity_from_native_io_failure() {
        assert!(conversation_registry_error(NativeArtifactError::TooLarge)
            .is::<ConversationRegistryRequiresLegacyRead>());
        let error = NativeArtifactError::Execution(NativeDataIoError::Unavailable);
        assert!(matches!(
            conversation_registry_error(error).downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Execution(
                NativeDataIoError::Unavailable
            ))
        ));
    }

    #[test]
    fn turn_start_requires_its_own_caller_proof_and_publication_permit() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let append = VerifiedRegistryLaunch::test_conversation_append_proof_for(
            identity.clone(),
            "catalog:fixture",
            ConversationAppendCaller::SideChat,
        );
        let callers = [
            SavedTurnStartCaller::SavedTurn,
            SavedTurnStartCaller::SideChat,
            SavedTurnStartCaller::Calendar,
            SavedTurnStartCaller::CalendarManual,
        ];
        let input_only = [
            SavedTurnStartCaller::Calendar,
            SavedTurnStartCaller::CalendarManual,
        ]
        .map(|caller| {
            VerifiedRegistryLaunch::test_calendar_saved_input_proof(
                identity.clone(),
                "catalog",
                caller,
            )
        });
        for granted in callers {
            let proof = VerifiedRegistryLaunch::test_turn_start_proof_for(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            for caller in callers
                .into_iter()
                .chain([SavedTurnStartCaller::CalendarStatus])
            {
                for action in [SavedTurnStartAction::Begin, SavedTurnStartAction::Claim] {
                    let [turn_id, conversation_id, input_digest, source_digest] =
                        ["turn", "conv", "input", "source"].map(str::to_owned);
                    let expected_capacity =
                        [&turn_id, &conversation_id, &input_digest, &source_digest]
                            .into_iter()
                            .map(String::capacity)
                            .sum::<usize>();
                    let request = NativeRegistryRequest::TurnStart {
                        caller,
                        action,
                        turn_id,
                        conversation_id,
                        conversation_revision: 2,
                        input_digest,
                        source_digest,
                        calendar_source_key: None,
                    };
                    let expected = caller == granted
                        || (caller == SavedTurnStartCaller::CalendarStatus
                            && granted == SavedTurnStartCaller::Calendar);
                    assert_eq!(request.has_launch_proof(&proof), expected);
                    assert!(!request.has_launch_proof(&append));
                    assert!(input_only
                        .iter()
                        .all(|proof| !request.has_launch_proof(proof)));
                    assert!(request.requires_publication_permit());
                    assert_eq!(request.input_capacity().unwrap(), expected_capacity);

                    let [keyed_turn_id, keyed_conversation_id, keyed_input_digest, keyed_source_digest] =
                        ["turn", "conv", "input", "source"].map(str::to_owned);
                    let key = "job/path:1".to_owned();
                    let expected_keyed_capacity = [
                        &keyed_turn_id,
                        &keyed_conversation_id,
                        &keyed_input_digest,
                        &keyed_source_digest,
                        &key,
                    ]
                    .into_iter()
                    .map(String::capacity)
                    .sum::<usize>();
                    let keyed_request = NativeRegistryRequest::TurnStart {
                        caller,
                        action,
                        turn_id: keyed_turn_id,
                        conversation_id: keyed_conversation_id,
                        conversation_revision: 2,
                        input_digest: keyed_input_digest,
                        source_digest: keyed_source_digest,
                        calendar_source_key: Some(key),
                    };
                    let expected_keyed = matches!(
                        caller,
                        SavedTurnStartCaller::Calendar
                            | SavedTurnStartCaller::CalendarManual
                            | SavedTurnStartCaller::CalendarStatus
                    ) && proof.permits_scheduled_source_ledger(caller);
                    assert_eq!(keyed_request.has_launch_proof(&proof), expected_keyed);
                    assert_eq!(
                        keyed_request.input_capacity().unwrap(),
                        expected_keyed_capacity
                    );
                }
            }
        }
    }

    #[test]
    fn turn_settlement_requires_its_exact_caller_proof_and_publication_permit() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision:fixture".into(),
            activation_id: "activation:fixture".into(),
            plan_digest: "sha256:fixture".into(),
        };
        let start = VerifiedRegistryLaunch::test_turn_start_proof_for(
            identity.clone(),
            "catalog:fixture",
            SavedTurnStartCaller::SideChat,
        );
        let callers = [
            (SettlementCaller::SavedTurn, None),
            (SettlementCaller::SavedReconcile, Some(2)),
            (SettlementCaller::SideChatTurn, None),
            (SettlementCaller::SideChatReconcile, Some(2)),
        ];
        for (granted, _) in callers {
            let proof = VerifiedRegistryLaunch::test_turn_settlement_proof(
                identity.clone(),
                "catalog:fixture",
                granted,
            );
            for (caller, expected_revision) in callers {
                let [turn_id, input_digest, result_reference] =
                    ["turn", "input", "{}"].map(str::to_owned);
                let expected_capacity = [&turn_id, &input_digest, &result_reference]
                    .into_iter()
                    .map(String::capacity)
                    .sum::<usize>();
                let request = NativeRegistryRequest::TurnSettlement {
                    caller,
                    turn_id,
                    input_digest,
                    expected_revision,
                    result_reference,
                };
                assert_eq!(request.has_launch_proof(&proof), caller == granted);
                assert!(!request.has_launch_proof(&start));
                assert!(request.requires_publication_permit());
                assert_eq!(request.input_capacity().unwrap(), expected_capacity);
            }
        }
    }

    #[test]
    fn turn_start_reply_preserves_original_row_bytes_and_enforces_the_row_limit() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let prefix = r#"{"text": "日本語","padding":""#;
        let suffix = r#""}"#;
        let padding = "a".repeat(TURN_READ_REPLY_LIMIT - prefix.len() - suffix.len());
        let row = format!("{prefix}{padding}{suffix}");
        let row = CoreBuffer::copy_from(row.as_bytes(), &budget).unwrap();
        for (claimed, prefix) in [
            (false, b"{\"claimed\":false,\"turn\":".as_slice()),
            (true, b"{\"claimed\":true,\"turn\":".as_slice()),
        ] {
            let reply = encode_turn_start_reply(&row, claimed, &budget).unwrap();
            let reply = reply.as_bytes();
            assert!(reply.len() <= TURN_START_REPLY_LIMIT);
            assert_eq!(
                reply.strip_prefix(prefix).unwrap().strip_suffix(b"}"),
                Some(row.as_bytes()),
            );
        }
        let oversized =
            CoreBuffer::copy_from(&vec![b' '; TURN_READ_REPLY_LIMIT + 1], &budget).unwrap();
        assert!(matches!(
            encode_turn_start_reply(&oversized, false, &budget),
            Err(LegacySavedTurnSettlementError::Capacity)
        ));
    }

    #[test]
    fn model_resolve_preserves_bounded_owner_json_without_a_document() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let prefix = r#"{"provider_metadata":{"handle":"資格", "precise":9007199254740993,"number":NaN},"padding":""#;
        let suffix = r#""}"#;
        for extra in [0, 1] {
            let padding =
                "a".repeat(MODEL_RESOLVE_REPLY_LIMIT - prefix.len() - suffix.len() + extra);
            let owner = format!("{prefix}{padding}{suffix}");
            let output = serde_json::json!({"owner_result": owner});
            let output =
                CoreValue::parse_guest(&serde_json::to_vec(&output).unwrap(), &budget).unwrap();
            let result = decode_model_resolve_reply(output, &budget);
            if extra == 0 {
                let reply = result.unwrap();
                assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
                assert!(reply.document.is_none());
            } else {
                let Err(error) = result else {
                    panic!("accepted an oversized owner result");
                };
                assert!(error.is::<ModelRegistryRequiresLegacyRead>());
            }
        }
    }

    #[test]
    fn model_resolve_distinguishes_compatibility_limits_from_io_failures() {
        assert!(model_registry_error(NativeArtifactError::TooLarge)
            .is::<ModelRegistryRequiresLegacyRead>());
        let error = NativeArtifactError::Execution(NativeDataIoError::Unavailable);
        assert!(matches!(
            model_registry_error(error).downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Execution(
                NativeDataIoError::Unavailable
            ))
        ));
    }

    #[test]
    fn polling_does_not_report_cleanup_for_a_running_worker() {
        let jobs = crate::native_runtime_jobs::Jobs::new(Arc::new(AtomicBool::new(false)));
        let (release, wait) = mpsc::sync_channel(0);
        let join = jobs
            .spawn_joinable(move |_| {
                wait.recv().unwrap();
                WorkerExit {
                    cleanup_verified: true,
                }
            })
            .unwrap();
        assert!(!join.try_join().unwrap());
        release.send(()).unwrap();
        join.join_until(Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert!(join.try_join().unwrap());
    }

    #[test]
    fn cancellation_after_physical_join_still_discards_the_buffered_result() {
        let jobs = crate::native_runtime_jobs::Jobs::new(Arc::new(AtomicBool::new(false)));
        let (send, receive) = mpsc::sync_channel(1);
        let join = jobs
            .spawn_joinable(move |_| {
                assert!(send.send(Err(anyhow!("buffered result"))).is_ok());
                WorkerExit {
                    cleanup_verified: true,
                }
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let pending = PendingProviderPrepare {
            join,
            receive,
            deadline: Arc::new(ProviderPrepareDeadline::new(deadline)),
            continue_current: Arc::new(|| Ok(())),
            cancelled: AtomicBool::new(false),
        };
        pending.join_until(deadline).unwrap();
        pending.cancel().unwrap();
        let error = pending.finish_until(deadline).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Execution(NativeDataIoError::Cancelled))
        ));
    }

    #[test]
    fn failed_readiness_keeps_registry_reader_unreached() {
        let mut reader = guarded_registry_read(
            Box::new(|_| panic!("Registry read after readiness was lost")),
            Arc::new(|| anyhow::bail!("readiness lost")),
            CoreCancellation::new(),
            Instant::now() + Duration::from_secs(10),
        );
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        assert_eq!(reader(&budget).unwrap_err().to_string(), "readiness lost");
    }

    #[test]
    fn cancelled_registry_read_does_not_return_a_document() {
        let cancel = CoreCancellation::new();
        let reader_cancel = cancel.clone();
        let reached_check = Arc::new(AtomicBool::new(false));
        let reached_read = Arc::clone(&reached_check);
        let mut reader = guarded_registry_read(
            Box::new(move |budget| {
                reached_read.store(true, Ordering::Relaxed);
                reader_cancel.cancel();
                Ok(Some(CoreBuffer::copy_from(b"{}", budget)?))
            }),
            Arc::new(|| Ok(())),
            cancel,
            Instant::now() + Duration::from_secs(10),
        );
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let error = reader(&budget).unwrap_err();
        assert!(reached_check.load(Ordering::Relaxed));
        assert!(matches!(
            error.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Execution(NativeDataIoError::Cancelled))
        ));
    }
}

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
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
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
    cancel_legacy_saved_turn_from_admitted_port, capture_legacy_saved_input_from_admitted_port,
    claim_legacy_saved_turn_from_admitted_port, compile_original_local_chat,
    execute_original_scheduled_source_ledger, invoke_original_guidance_stop_port,
    invoke_original_media_inspect_port, invoke_original_saved_input_recover_port,
    invoke_original_saved_orchestration_port, invoke_original_saved_turn_begin_port,
    invoke_original_saved_turn_cancellation_port, invoke_original_saved_turn_claim_port,
    invoke_original_saved_turn_port, invoke_original_saved_turn_read_port,
    list_original_selected_workspace_files, lock_original_ui_model_state_write,
    observe_original_local_chat_policy, post_original_local_chat,
    prepare_legacy_guidance_stop_from_admitted_port, prepare_original_ui_model_state_write,
    prepare_original_ui_preferences_write,
    project_original_local_chat, read_legacy_saved_input_from_admitted_port,
    read_legacy_saved_turn, read_original_job_dispatch_entry, read_original_media_workspace_file,
    read_original_selected_workspace_file, read_original_ui_model_state,
    read_original_ui_settings_view, search_original_selected_workspace_files,
    settle_legacy_saved_turn_from_admitted_port, settle_original_job_dispatch_status,
    stat_original_media_workspace_file, verify_original_media_workspace, LegacyLocalChatSelection,
    LegacySavedTurnSettlementError, LegacySavedTurnSettlementRequest, LegacySavedTurnStartRequest,
    OriginalFileReadFailure, OriginalFileSearchFailure, OriginalJobDispatchLedgerError,
    OriginalJobDispatchStatusRead, OriginalLocalChatCheck, OriginalLocalChatError,
    OriginalLocalChatPolicy, OriginalLocalChatRequest, OriginalMediaFileRead,
    OriginalMediaFileStat, OriginalProfileRegistry, OriginalProviderSnapshotRole,
    OriginalReviewerHealthRole, OriginalSavedInputIdentity, OriginalSavedInputOutcome,
    OriginalSavedInputProjection, OriginalSavedInputRow, OriginalSavedLocalChatRole,
    OriginalSavedTurnCheck, OriginalSavedTurnStartInput, OriginalSavedTurnStartOutcome,
    OriginalSavedTurnStartStep, OriginalScheduledLedgerOperation, OriginalUiModelStateCaller,
    OriginalUiModelStatePreparedWrite, OriginalUiModelStateRecoveryRejection,
    OriginalUiModelStateRequest, OriginalUiPreferencesPreparedWrite, OriginalUiPreferencesRejected,
    OriginalUiPreferencesRequest, OriginalUiSettingsViewError, OriginalUiSettingsViewRole,
};
use tobkiri_store::{DataRoot, StoreError};
use tobkiri_wasm::{
    verify_legacy_provider_model_access_declaration, LegacyLocalChatHttpError, NativeDataIoError,
    LEGACY_LOCAL_CHAT_REQUEST_LIMIT,
};

use super::{
    caught,
    core_session::ShellRegistryRead,
    launch_metadata::{
        reacquire_ai_routing_pack, reacquire_application_presentation_pack,
        reacquire_conversation_append_pack_for, reacquire_conversation_complete_pack,
        reacquire_conversation_confirmation_pack, reacquire_conversation_list_pack,
        reacquire_conversation_read_pack, reacquire_failover_pack, reacquire_gateway_policy_pack,
        reacquire_gateway_result_pack, reacquire_guidance_stop_pack,
        reacquire_job_dispatch_status_source, reacquire_linked_conversation_context_pack,
        reacquire_mcp_gateway_pack, reacquire_media_inspect_pack, reacquire_model_resolve_pack,
        reacquire_model_save_pack, reacquire_model_settings_pack, reacquire_provider_prepare_pack,
        reacquire_provider_snapshot_pack, reacquire_request_prepare_pack,
        reacquire_reviewer_gateway_result_pack, reacquire_saved_input_pack,
        reacquire_saved_local_chat_adapter, reacquire_saved_orchestration_pack,
        reacquire_saved_receipt_pack, reacquire_shell_policy_pack, reacquire_stream_result_pack,
        reacquire_tool_intents_pack, reacquire_turn_cancellation_pack, reacquire_turn_read_pack,
        reacquire_turn_settlement_pack, reacquire_turn_start_pack_for,
        reacquire_ui_model_state_pack, reacquire_ui_preferences_pack,
        reacquire_ui_settings_view_pack, reacquire_usage_cost_pack,
        reacquire_workflow_messages_pack, revalidate_file_list_source,
        revalidate_media_inspect_source, saved_local_chat_dispatch_bundle,
        ApplicationPresentationRole, ConversationAppendCaller, ConversationReadCaller,
        SavedInputCaller, SavedOrchestrationCaller, SavedTurnStartCaller, SettlementCaller,
        VerifiedRegistryLaunch, AI_ROUTING_OPERATION, AI_ROUTING_SHAPE, FAILOVER_OPERATION,
        FAILOVER_SHAPE, GATEWAY_POLICY_OPERATION, GATEWAY_POLICY_SHAPE, GATEWAY_RESULT_OPERATION,
        GATEWAY_RESULT_SHAPE, PROVIDER_ADAPTER_OPERATION, PROVIDER_ADAPTER_SHAPE,
        PROVIDER_POLICY_ADAPTER_VERSION, PROVIDER_POLICY_OPERATION,
        PROVIDER_REQUEST_ADAPTER_VERSION, PROVIDER_REQUEST_OPERATION, PROVIDER_REQUEST_SHAPE,
        REGISTRY_VERIFICATION_BYTES, REQUEST_PREPARE_OPERATION, REQUEST_PREPARE_SHAPE,
        STREAM_RESULT_OPERATION, STREAM_RESULT_SHAPE, TOOL_INTENTS_OPERATION, TOOL_INTENTS_SHAPE,
        USAGE_COST_OPERATION, USAGE_COST_SHAPE,
    },
    NativeRuntimeState, OriginalModelResolveRole, OriginalSavedReceiptRole,
};
use crate::{
    defaultspack_authority::{
        require_current_launch_identity, NativeApplicationSources, SignedApplicationResolver,
    },
    defaultspack_manager::{ApplicationProcessManager, ProviderPrepareListener},
    native_provider_prepare_ipc::{
        saved_orchestration_source_caller, CalendarSourceBinding, MediaWorkspaceInput,
    },
    native_runtime_jobs::{JobJoin, JobTicket, WorkerExit},
    AppConfig,
};

#[path = "native_provider_public_prepare.rs"]
mod public_prepare;

#[path = "native_model_access_effect_validation.rs"]
mod model_access_effect;

#[path = "native_model_access_publication.rs"]
mod model_access_publication;

#[path = "native_provider_remote_publication.rs"]
mod remote_publication;

#[path = "native_conversation_title_update.rs"]
mod conversation_title;

#[path = "native_saved_calculator_job.rs"]
pub(crate) mod saved_calculator;
use saved_calculator::{SavedCalculatorCaller, SavedCalculatorPhase};

type ContinueCurrent = Arc<dyn Fn() -> Result<()> + Send + Sync>;
const MODEL_SAVE_REPLY_LIMIT: usize = 1024 * 1024;
const UI_MODEL_STATE_INPUT_LIMIT: usize = 16 * 1024;
/// Maximum admitted display preference mutation bytes.
pub(crate) const UI_PREFERENCES_INPUT_LIMIT: usize = 64 * 1024;
/// Maximum original child presentation sent to the Settings view worker.
pub(crate) const UI_SETTINGS_VIEW_INPUT_LIMIT: usize = 1024 * 1024;
/// Maximum projected JSON document returned to the original Settings owner.
pub(crate) const UI_SETTINGS_VIEW_RESULT_LIMIT: usize = 4 * 1024 * 1024;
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
/// Maximum canonical input for the dedicated original Broker status port.
pub(crate) const JOB_DISPATCH_STATUS_INPUT_LIMIT: usize = 448 * 1024;
/// Maximum canonical row or final envelope returned by the original Broker status port.
pub(crate) const JOB_DISPATCH_STATUS_REPLY_LIMIT: usize = 352 * 1024;
const JOB_DISPATCH_STATUS_ROW_LIMIT: usize = 256 * 1024;
const JOB_DISPATCH_STATUS_RESULT_LIMIT: usize = 64 * 1024;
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
/// Maximum canonical Shell classification input and output.
pub(crate) const SHELL_POLICY_FRAME_LIMIT: usize = 1024 * 1024;
/// Maximum original Gateway DATA input and result JSON.
pub(crate) const AI_GATEWAY_DATA_LIMIT: usize = 1024 * 1024;
/// Maximum MCP Gateway request projection input.
pub(crate) const MCP_GATEWAY_PREPARE_INPUT_LIMIT: usize = 64 * 1024;
/// Maximum MCP Gateway result projection input and result JSON.
pub(crate) const MCP_GATEWAY_PROJECT_INPUT_LIMIT: usize = 512 * 1024;
/// Maximum encoded object returned by either MCP Gateway DATA port.
pub(crate) const MCP_GATEWAY_RESULT_LIMIT: usize = 512 * 1024;
/// Maximum original Media Inspect prepare-inspection request bytes.
pub(crate) const MEDIA_INSPECT_PREPARE_INPUT_LIMIT: usize = 64 * 1024;
/// Maximum original Media Inspect project-result request bytes.
pub(crate) const MEDIA_INSPECT_PROJECT_INPUT_LIMIT: usize = 6 * 4 * 1024 * 1024 + 64 * 1024;
/// Maximum opaque UTF-8 document returned by Media Inspect.
pub(crate) const MEDIA_INSPECT_RESULT_LIMIT: usize = 6 * 4 * 1024 * 1024 + 64 * 1024;
/// Maximum canonical directory path bytes funded for the original File list effect.
pub(crate) const FILE_LIST_INPUT_LIMIT: usize = 16 * 1024;
/// Maximum binary list reply delivered to the managed Host.
pub(crate) const FILE_LIST_REPLY_LIMIT: usize = 10 * 1024 * 1024;
/// Maximum number of entries in an original File list reply.
pub(crate) const FILE_LIST_MAX_ROWS: usize = 10_000;
/// Maximum canonical path bytes funded for the original File read effect.
pub(crate) const FILE_READ_INPUT_LIMIT: usize = 16 * 1024;
/// Maximum initial size or raw bytes returned by the original File read effect.
pub(crate) const FILE_READ_CONTENT_LIMIT: usize = 4 * 1024 * 1024;
/// Maximum binary reply, including its one-byte tag and eight-byte initial size.
pub(crate) const FILE_READ_REPLY_LIMIT: usize = FILE_READ_CONTENT_LIMIT + 9;
/// Maximum funded binary input for a selected Workspace File search.
pub(crate) const FILE_SEARCH_INPUT_LIMIT: usize = 4 + 2 * 16 * 1024;
/// Maximum binary reply from a selected Workspace File search.
pub(crate) const FILE_SEARCH_REPLY_LIMIT: usize = 10 * 1024 * 1024;
const FILE_SEARCH_PART_LIMIT: usize = 16 * 1024;
const FILE_SEARCH_PATTERN_CHAR_LIMIT: usize = 4096;
/// Maximum canonical relative path sent for the original Media File effect.
const MEDIA_DOCUMENT_FILE_PATH_LIMIT: usize = 4096;
/// Fixed byte limit for the original Media document File read.
const MEDIA_DOCUMENT_FILE_READ_LIMIT: usize = 4 * 1024 * 1024;
const MEDIA_DOCUMENT_FILE_REPLY_LIMIT: usize = MEDIA_DOCUMENT_FILE_READ_LIMIT + 8;
/// Fixed kind, size and signed nanosecond timestamp returned by native Media stat.
const MEDIA_FILE_STAT_REPLY_LIMIT: usize = 1 + 8 + 16;

const _: () =
    assert!(MEDIA_INSPECT_PROJECT_INPUT_LIMIT + MEDIA_INSPECT_RESULT_LIMIT <= 64 * 1024 * 1024);

pub(crate) fn check_workflow_messages_input_size(input_bytes: usize) -> Result<()> {
    check_pure_input_size(input_bytes, WORKFLOW_MESSAGES_FRAME_LIMIT)
}

/// Validate the size before funding and reading a Shell classification body.
pub(crate) fn check_shell_policy_input_size(input_bytes: usize) -> Result<()> {
    check_pure_input_size(input_bytes, SHELL_POLICY_FRAME_LIMIT)
}

fn check_pure_input_size(input_bytes: usize, limit: usize) -> Result<()> {
    if input_bytes == 0 {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    if input_bytes > limit {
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

/// The two original, effect-free MCP Gateway DATA operations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum McpGatewayPhase {
    PrepareCall,
    ProjectResult,
}

impl McpGatewayPhase {
    /// Bound the funded body before it is read from the managed Host.
    pub(crate) fn check_input_size(self, size: usize) -> Result<(), SavedOrchestrationStepError> {
        if size == 0 {
            return Err(SavedOrchestrationStepError::Invalid);
        }
        if size > self.input_limit() {
            return Err(SavedOrchestrationStepError::Capacity);
        }
        Ok(())
    }

    pub(crate) fn input_limit(self) -> usize {
        match self {
            Self::PrepareCall => MCP_GATEWAY_PREPARE_INPUT_LIMIT,
            Self::ProjectResult => MCP_GATEWAY_PROJECT_INPUT_LIMIT,
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::PrepareCall => "prepare-call",
            Self::ProjectResult => "project-result",
        }
    }
}

/// Original Media DATA phases and its authenticated native File effect.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MediaInspectPhase {
    PrepareInspection,
    ProjectResult,
    ReadDocumentFile,
    StatMediaFile,
}

impl MediaInspectPhase {
    /// Require the selected signed File release for each native effect phase.
    pub(crate) fn has_launch_proof(self, proof: &VerifiedRegistryLaunch) -> bool {
        match self {
            Self::ReadDocumentFile => proof.permits_media_file_read(),
            Self::StatMediaFile => proof.permits_media_file_stat(),
            Self::PrepareInspection | Self::ProjectResult => proof.permits_media_inspect(),
        }
    }

    /// Bound the funded request for this phase.
    pub(crate) fn check_input_size(self, size: usize) -> Result<(), SavedOrchestrationStepError> {
        if size == 0 {
            return Err(SavedOrchestrationStepError::Invalid);
        }
        if size > self.input_limit() {
            return Err(SavedOrchestrationStepError::Capacity);
        }
        Ok(())
    }

    pub(crate) fn input_limit(self) -> usize {
        match self {
            Self::PrepareInspection => MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
            Self::ProjectResult => MEDIA_INSPECT_PROJECT_INPUT_LIMIT,
            Self::ReadDocumentFile | Self::StatMediaFile => MEDIA_DOCUMENT_FILE_PATH_LIMIT,
        }
    }

    pub(crate) fn output_limit(self) -> usize {
        match self {
            Self::PrepareInspection => MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
            Self::ProjectResult => MEDIA_INSPECT_RESULT_LIMIT,
            Self::ReadDocumentFile => MEDIA_DOCUMENT_FILE_REPLY_LIMIT,
            Self::StatMediaFile => MEDIA_FILE_STAT_REPLY_LIMIT,
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::PrepareInspection => "prepare-inspection",
            Self::ProjectResult => "project-result",
            Self::ReadDocumentFile => "read-document-file",
            Self::StatMediaFile => "stat-media-file",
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
    ReviewerGatewayResult(OriginalReviewerHealthRole),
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
            Self::ReviewerGatewayResult(role) => proof.permits_reviewer_gateway_result(role),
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

/// Fixed operations on the captured original Job Broker status ledger.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum JobDispatchStatusOperation {
    Read,
    Settle,
}

impl JobDispatchStatusOperation {
    pub(crate) fn check_input_size(size: usize) -> Result<()> {
        ensure!(size != 0, OriginalJobDispatchLedgerError::Denied);
        ensure!(
            size <= JOB_DISPATCH_STATUS_INPUT_LIMIT,
            OriginalJobDispatchLedgerError::Capacity
        );
        Ok(())
    }
}

/// Validate canonical standard Base64 without allocating decoded storage.
pub(crate) fn job_dispatch_base64_length(encoded: &str, maximum: usize) -> Option<usize> {
    let bytes = encoded.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let data = &bytes[..bytes.len().checked_sub(padding)?];
    let sextet = |byte| match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    if !data.iter().all(|byte| sextet(*byte).is_some()) {
        return None;
    }
    if padding != 0 {
        let last = sextet(*data.last()?)?;
        if (padding == 2 && last & 15 != 0) || (padding == 1 && last & 3 != 0) {
            return None;
        }
    }
    let length = bytes
        .len()
        .checked_div(4)?
        .checked_mul(3)?
        .checked_sub(padding)?;
    (length <= maximum).then_some(length)
}

struct JobDispatchStatusRead<'a> {
    key: &'a str,
}

struct JobDispatchStatusSettle<'a> {
    key: &'a str,
    observed: &'a str,
    result: &'a str,
    status: &'a str,
}

enum JobDispatchStatusInput<'a> {
    Read(JobDispatchStatusRead<'a>),
    Settle(JobDispatchStatusSettle<'a>),
}

fn job_dispatch_key_valid(key: &str) -> bool {
    let mut bytes = key.bytes();
    key.len() <= 256
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

fn job_dispatch_field<'a>(input: &mut &'a str, prefix: &str) -> Option<&'a str> {
    let (field, tail) = input.strip_prefix(prefix)?.split_once('"')?;
    *input = tail;
    Some(field)
}

fn parse_job_dispatch_status_input(
    operation: JobDispatchStatusOperation,
    input: &[u8],
) -> Result<JobDispatchStatusInput<'_>> {
    use OriginalJobDispatchLedgerError::Denied;
    JobDispatchStatusOperation::check_input_size(input.len())?;
    let mut input = std::str::from_utf8(input).map_err(|_| Denied)?;
    let key = job_dispatch_field(&mut input, r#"{"key":""#).ok_or(Denied)?;
    ensure!(job_dispatch_key_valid(key), Denied);
    match operation {
        JobDispatchStatusOperation::Read => {
            ensure!(input == "}", Denied);
            Ok(JobDispatchStatusInput::Read(JobDispatchStatusRead { key }))
        }
        JobDispatchStatusOperation::Settle => {
            let observed = job_dispatch_field(&mut input, r#","observed":""#).ok_or(Denied)?;
            let result = job_dispatch_field(&mut input, r#","result":""#).ok_or(Denied)?;
            let status = job_dispatch_field(&mut input, r#","status":""#).ok_or(Denied)?;
            ensure!(input == "}", Denied);
            ensure!(
                matches!(
                    status,
                    "accepted"
                        | "running"
                        | "waiting"
                        | "waiting_approval"
                        | "reconciliation_required"
                        | "cancellation_pending"
                        | "unknown"
                        | "unavailable"
                        | "ok"
                        | "completed"
                        | "failed"
                        | "cancelled"
                ),
                Denied
            );
            ensure!(
                job_dispatch_base64_length(observed, JOB_DISPATCH_STATUS_ROW_LIMIT).is_some(),
                Denied
            );
            ensure!(
                job_dispatch_base64_length(result, JOB_DISPATCH_STATUS_RESULT_LIMIT).is_some(),
                Denied
            );
            Ok(JobDispatchStatusInput::Settle(JobDispatchStatusSettle {
                key,
                observed,
                result,
                status,
            }))
        }
    }
}

fn decode_job_dispatch_bytes(
    encoded: &str,
    maximum: usize,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    let length = job_dispatch_base64_length(encoded, maximum)
        .ok_or(OriginalJobDispatchLedgerError::Denied)?;
    CoreBuffer::write_exact(length, budget, |bytes| {
        let length = BASE64
            .decode_slice(encoded, bytes)
            .map_err(|_| AllocationError::Invalid)?;
        if length != bytes.len() {
            return Err(AllocationError::Invalid);
        }
        Ok(())
    })
    .map_err(|_| OriginalJobDispatchLedgerError::Capacity.into())
}

fn encode_job_dispatch_status_reply(
    reply: &OriginalJobDispatchStatusRead,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    use OriginalJobDispatchLedgerError::{Capacity, LegacyCodec};
    let (payload, prefix): (&CoreBuffer, &[u8]) = match reply {
        OriginalJobDispatchStatusRead::Observed(row) => (row, b"{\"row\":\""),
        OriginalJobDispatchStatusRead::Final(result) => {
            ensure!(!result.is_empty(), LegacyCodec);
            (result, b"{\"final\":\"")
        }
    };
    ensure!(payload.len() <= JOB_DISPATCH_STATUS_ROW_LIMIT, LegacyCodec);
    if matches!(reply, OriginalJobDispatchStatusRead::Observed(_)) && payload.as_bytes() == b"null"
    {
        return CoreBuffer::copy_from(b"{\"row\":null}", budget).map_err(|_| Capacity.into());
    }
    let encoded_length = payload.len().div_ceil(3).checked_mul(4).ok_or(Capacity)?;
    let length = encoded_length
        .checked_add(prefix.len() + 2)
        .ok_or(Capacity)?;
    ensure!(length <= JOB_DISPATCH_STATUS_REPLY_LIMIT, Capacity);
    CoreBuffer::write_exact(length, budget, |bytes| {
        bytes[..prefix.len()].copy_from_slice(prefix);
        let encoded = BASE64
            .encode_slice(payload.as_bytes(), &mut bytes[prefix.len()..length - 2])
            .map_err(|_| AllocationError::Invalid)?;
        if encoded != encoded_length {
            return Err(AllocationError::Invalid);
        }
        bytes[length - 2..].copy_from_slice(b"\"}");
        Ok(())
    })
    .map_err(|_| Capacity.into())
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
    ConversationTitleUpdate {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ProviderRemotePublication {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ProviderModelAccessPublication {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    Provider {
        request: Vec<u8>,
        apply: Option<Vec<u8>>,
    },
    ProviderPublicPrepare {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ModelAccessEffectValidation {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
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
    UiModelState {
        request: Option<Vec<u8>>,
        strategy_catalog: Option<Vec<u8>>,
    },
    UiPreferences {
        request: Vec<u8>,
    },
    ConversationGet {
        caller: ConversationReadCaller,
        conversation_id: String,
        presentation: bool,
    },
    ConversationList,
    ConversationListPresentation,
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
    JobDispatchStatus {
        operation: JobDispatchStatusOperation,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    SavedCalculator {
        phase: SavedCalculatorPhase,
        caller: SavedCalculatorCaller,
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
    TurnCancellation {
        turn_id: String,
        confirm: bool,
    },
    GuidanceStop {
        turn_id: String,
        expected_active_turn_id: Option<String>,
    },
    SavedOrchestration {
        caller: SavedOrchestrationCaller,
        calendar_source: Option<CalendarSourceBinding>,
        input: Vec<u8>,
    },
    UiSettingsView {
        role: OriginalUiSettingsViewRole,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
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
    McpGateway {
        phase: McpGatewayPhase,
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    MediaInspect {
        phase: MediaInspectPhase,
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    FileList {
        input_bytes: usize,
        recursive: bool,
        workspace: MediaWorkspaceInput,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    FileRead {
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    FileSearch {
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    WorkflowMessages {
        input_bytes: usize,
        receive_input: Box<dyn FnOnce(Instant) -> Result<Vec<u8>> + Send>,
    },
    ShellPolicy {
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
    pub(crate) const CONVERSATION_TITLE_REPLY_LIMIT: usize = conversation_title::REPLY_LIMIT;

    pub(crate) fn check_conversation_title_input_size(input_bytes: usize) -> Result<()> {
        check_pure_input_size(input_bytes, conversation_title::INPUT_LIMIT)
    }

    pub(crate) fn check_conversation_title_document_capacity(
        document: Option<&[u8]>,
        title: &[u8],
    ) -> Result<()> {
        conversation_title::check_document_capacity(document, title)
    }

    pub(crate) fn validate_conversation_title_result(output: &[u8]) -> Result<()> {
        conversation_title::validate_owner_result(output)
    }

    pub(crate) fn conversation_title_needs_original_owner(error: &anyhow::Error) -> bool {
        error.is::<conversation_title::PreclockOwnerRequired>()
            || matches!(error.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ConversationRegistryRejected(rejected))
                    if rejected.conversation_title_update_needs_original_owner())
    }

    pub(crate) const PROVIDER_REMOTE_PUBLICATION_SAVED: &'static [u8] = remote_publication::SAVED;

    pub(crate) fn check_remote_publication_input_size(input_bytes: usize) -> Result<()> {
        check_pure_input_size(input_bytes, remote_publication::INPUT_LIMIT)
    }

    pub(crate) fn check_remote_publication_document_capacity(
        document: Option<&[u8]>,
    ) -> Result<()> {
        remote_publication::check_document_capacity(document)
    }

    pub(crate) fn remote_publication_needs_original_owner(error: &anyhow::Error) -> bool {
        error.is::<remote_publication::PreclockOwnerRequired>()
            || matches!(error.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ProviderRejected(rejected))
                    if rejected.remote_provider_publication_needs_original_owner())
    }

    pub(crate) const MODEL_ACCESS_PUBLICATION_REPLY_LIMIT: usize =
        model_access_publication::REPLY_LIMIT;

    pub(crate) fn check_model_access_publication_input_size(input_bytes: usize) -> Result<()> {
        check_pure_input_size(input_bytes, model_access_publication::INPUT_LIMIT)
    }

    pub(crate) fn validate_model_access_publication_reply(raw: &[u8]) -> Result<()> {
        model_access_publication::validate_owner_result(raw)
    }

    pub(crate) fn model_access_publication_needs_original_owner(error: &anyhow::Error) -> bool {
        error.is::<model_access_publication::PreclockOwnerRequired>()
            || matches!(error.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ProviderRejected(rejected))
                    if rejected.model_access_publication_needs_original_owner())
    }

    pub(crate) const MODEL_ACCESS_EFFECT_VALID: &'static [u8] = model_access_effect::VALID;

    pub(crate) fn check_model_access_effect_input_size(input_bytes: usize) -> Result<()> {
        check_pure_input_size(input_bytes, model_access_effect::INPUT_LIMIT)
    }

    pub(crate) fn check_public_prepare_input_size(input_bytes: usize) -> Result<()> {
        check_pure_input_size(input_bytes, public_prepare::INPUT_LIMIT)
    }

    pub(crate) fn has_launch_proof(&self, proof: &VerifiedRegistryLaunch) -> bool {
        match self {
            Self::ConversationTitleUpdate { .. } => proof.permits_conversation_title_update(),
            Self::ProviderRemotePublication { .. } => proof.permits_remote_provider_publication(),
            Self::ProviderModelAccessPublication { .. } => proof.permits_model_access_publication(),
            Self::Provider { .. } => proof.provider_prepare.is_some(),
            Self::ProviderPublicPrepare { .. } => proof.permits_provider_public_prepare(),
            Self::ModelAccessEffectValidation { .. } => {
                proof.permits_model_access_effect_validation()
            }
            Self::ModelList => proof.model_settings.is_some(),
            Self::ProviderSnapshot { role } => proof.permits_provider_snapshot(*role),
            Self::ModelAccessProjection { phase, .. } => {
                proof.permits_model_access_projection(phase.role())
            }
            Self::ModelSave { .. } => proof.model_save.is_some(),
            Self::UiModelState {
                request,
                strategy_catalog,
            } => match request {
                Some(_) => proof.permits_ui_model_state_write(strategy_catalog.is_some()),
                None => strategy_catalog.is_none() && proof.permits_ui_model_state_read(),
            },
            Self::UiPreferences { .. } => proof.permits_ui_preferences(),
            Self::ConversationGet { caller, .. } => proof.permits_conversation_read(*caller),
            Self::ConversationList => proof.permits_conversation_list(),
            Self::ConversationListPresentation => proof.permits_conversation_list_presentation(),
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
            Self::JobDispatchStatus { .. } => proof.permits_job_dispatch_status(),
            Self::SavedCalculator { phase, caller, .. } => phase.has_launch_proof(*caller, proof),
            Self::TurnSettlement { caller, .. } => proof.permits_turn_settlement(*caller),
            Self::TurnCancellation { .. } => proof.permits_turn_cancellation(),
            Self::GuidanceStop { .. } => proof.permits_guidance_stop(),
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
            Self::UiSettingsView { role, .. } => proof.permits_ui_settings_view(*role),
            Self::ApplicationPresentation { role, .. } => {
                proof.permits_application_presentation(*role)
            }
            Self::ConversationComplete { .. } => proof.permits_conversation_complete(),
            Self::McpGateway { .. } => proof.permits_mcp_gateway(),
            Self::MediaInspect { phase, .. } => phase.has_launch_proof(proof),
            Self::FileList { .. } => proof.permits_file_list(),
            Self::FileRead { .. } => proof.permits_file_read(),
            Self::FileSearch { .. } => proof.permits_file_search(),
            Self::WorkflowMessages { .. } => proof.permits_workflow_messages(),
            Self::ShellPolicy { .. } => proof.permits_shell_policy(),
            Self::AiGatewayData { operation, .. } => operation.has_launch_proof(proof),
            Self::SavedLocalChat { role, .. } => proof.permits_saved_local_chat(*role),
        }
    }

    pub(crate) fn requires_publication_permit(&self) -> bool {
        if let Self::JobDispatchStatus { operation, .. } = self {
            return *operation == JobDispatchStatusOperation::Settle;
        }
        if let Self::ScheduledSourceLedger { operation, .. } = self {
            return operation.permits_write();
        }
        matches!(
            self,
            Self::ConversationTitleUpdate { .. }
                | Self::ProviderRemotePublication { .. }
                | Self::ProviderModelAccessPublication { .. }
                | Self::ModelSave { .. }
                | Self::UiModelState {
                    request: Some(_),
                    ..
                }
                | Self::UiPreferences { .. }
                | Self::ConversationConfirmation { .. }
                | Self::ConversationAppend { .. }
                | Self::TurnStart { .. }
                | Self::SavedInput {
                    mode: SavedInputMode::Bind,
                    ..
                }
                | Self::TurnSettlement { .. }
                | Self::TurnCancellation { .. }
                | Self::GuidanceStop { .. }
                | Self::SavedLocalChat { .. }
                | Self::SavedCalculator {
                    phase: SavedCalculatorPhase::Settle,
                    ..
                }
        )
    }

    fn uses_funded_input(&self) -> bool {
        matches!(
            self,
            Self::ConversationTitleUpdate { .. }
                | Self::ProviderRemotePublication { .. }
                | Self::ProviderModelAccessPublication { .. }
                | Self::ProviderPublicPrepare { .. }
                | Self::ModelAccessEffectValidation { .. }
                | Self::UiSettingsView { .. }
                | Self::ApplicationPresentation { .. }
                | Self::ConversationComplete { .. }
                | Self::McpGateway { .. }
                | Self::MediaInspect { .. }
                | Self::FileList { .. }
                | Self::FileRead { .. }
                | Self::FileSearch { .. }
                | Self::WorkflowMessages { .. }
                | Self::ShellPolicy { .. }
                | Self::ModelAccessProjection { .. }
                | Self::SavedInput { .. }
                | Self::ScheduledSourceLedger { .. }
                | Self::JobDispatchStatus { .. }
                | Self::SavedCalculator { .. }
        )
    }

    fn auxiliary_input_capacity(&self) -> Result<usize> {
        if let Self::UiModelState {
            request,
            strategy_catalog,
        } = self
        {
            ensure!(
                request.is_some() || strategy_catalog.is_none(),
                "UI Model State read cannot include a strategy catalog"
            );
            let Some(catalog) = strategy_catalog else {
                return Ok(0);
            };
            ensure!(
                !catalog.is_empty() && catalog.capacity() <= UI_MODEL_STATE_INPUT_LIMIT,
                "UI Model State strategy catalog exceeds its input envelope"
            );
            return Ok(catalog.capacity());
        }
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
            Self::ConversationTitleUpdate { input_bytes, .. } => {
                Self::check_conversation_title_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ProviderRemotePublication { input_bytes, .. } => {
                Self::check_remote_publication_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ProviderModelAccessPublication { input_bytes, .. } => {
                Self::check_model_access_publication_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ProviderPublicPrepare { input_bytes, .. } => {
                Self::check_public_prepare_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ModelAccessEffectValidation { input_bytes, .. } => {
                Self::check_model_access_effect_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ModelList
            | Self::ProviderSnapshot { .. }
            | Self::ConversationList
            | Self::ConversationListPresentation => {
                return Ok(0);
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
            Self::JobDispatchStatus { input_bytes, .. } => {
                JobDispatchStatusOperation::check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::SavedCalculator { input_bytes, phase, .. } => {
                phase.check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ModelSave { request, provider } => (request, Some(provider)),
            Self::UiModelState {
                request,
                strategy_catalog,
            } => {
                if let Some(request) = request {
                    ensure!(
                        !request.is_empty() && request.capacity() <= UI_MODEL_STATE_INPUT_LIMIT,
                        "UI Model State request exceeds its input envelope"
                    );
                    ensure!(
                        strategy_catalog.as_ref().is_none_or(|catalog| {
                            !catalog.is_empty() && catalog.capacity() <= UI_MODEL_STATE_INPUT_LIMIT
                        }),
                        "UI Model State strategy catalog exceeds its input envelope"
                    );
                    return Ok(request.capacity());
                }
                ensure!(
                    strategy_catalog.is_none(),
                    "UI Model State read cannot include a strategy catalog"
                );
                return Ok(0);
            }
            Self::UiPreferences { request } => {
                ensure!(
                    !request.is_empty() && request.capacity() <= UI_PREFERENCES_INPUT_LIMIT,
                    "UI Preferences request exceeds its input envelope"
                );
                return Ok(request.capacity());
            }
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
            Self::UiSettingsView { input_bytes, .. } => {
                ensure!(
                    (1..=UI_SETTINGS_VIEW_INPUT_LIMIT).contains(input_bytes),
                    "invalid UI Settings View body size"
                );
                return Ok(*input_bytes);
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
            Self::McpGateway {
                phase, input_bytes, ..
            } => {
                phase.check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::MediaInspect {
                phase, input_bytes, ..
            } => {
                phase.check_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::FileList { input_bytes, .. } => {
                ensure!(
                    *input_bytes != 0,
                    SavedOrchestrationStepError::Invalid
                );
                ensure!(
                    *input_bytes <= FILE_LIST_INPUT_LIMIT,
                    SavedOrchestrationStepError::Capacity
                );
                return Ok(*input_bytes);
            }
            Self::FileRead { input_bytes, .. } => {
                ensure!(*input_bytes != 0, SavedOrchestrationStepError::Invalid);
                ensure!(
                    *input_bytes <= FILE_READ_INPUT_LIMIT,
                    SavedOrchestrationStepError::Capacity
                );
                return Ok(*input_bytes);
            }
            Self::FileSearch { input_bytes, .. } => {
                check_file_search_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::WorkflowMessages { input_bytes, .. } => {
                check_workflow_messages_input_size(*input_bytes)?;
                return Ok(*input_bytes);
            }
            Self::ShellPolicy { input_bytes, .. } => {
                check_shell_policy_input_size(*input_bytes)?;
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
            Self::TurnCancellation { turn_id, .. } => return turn_input_capacity([turn_id]),
            Self::GuidanceStop {
                turn_id,
                expected_active_turn_id,
            } => {
                return turn_input_capacity(
                    std::iter::once(turn_id).chain(expected_active_turn_id.iter()),
                );
            }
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
                );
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
    UiModelStateRecovered(CoreBuffer),
    UiModelStateRecoveredRejection(OriginalUiModelStateRecoveryRejection),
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

fn quoted_legacy_json_size(raw: &[u8]) -> Option<usize> {
    raw.iter().try_fold(2_usize, |size, byte| {
        size.checked_add(match byte {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0..=0x1f => 6,
            _ => 1,
        })
    })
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
    let saved_calculator = matches!(
        &operation,
        NativeRegistryRequest::SavedCalculator {
            phase: SavedCalculatorPhase::Settle,
            ..
        }
    );
    let check_closed_worker = || {
        if saved_calculator {
            require_current_source()
        } else {
            revalidate()
        }
    };
    let model_save = matches!(&operation, NativeRegistryRequest::ModelSave { .. });
    let model_access_publication_requested = matches!(
        &operation,
        NativeRegistryRequest::ProviderModelAccessPublication { .. }
    );
    let ui_model_state_write_requested = matches!(
        &operation,
        NativeRegistryRequest::UiModelState {
            request: Some(_),
            ..
        }
    );
    let ui_preferences_write_requested =
        matches!(&operation, NativeRegistryRequest::UiPreferences { .. });
    let registry = Arc::new(Mutex::new(None));
    let registry_limit = Arc::new(AtomicBool::new(false));
    let mut linked_conversation_read = None;
    let mut core_registry_presentation = None;
    // This owner outlives the caught stage future, including an unwind, and
    // keeps its exact original lock through inspection cleanup and publication.
    let mut provider_publication_owner: Option<NativeRegistry> = None;
    let mut conversation_title_owner: Option<NativeRegistry> = None;
    let mut ui_model_state_write: Option<OriginalUiModelStatePreparedWrite> = None;
    let mut ui_preferences_write: Option<OriginalUiPreferencesPreparedWrite> = None;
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
                let mut owner = inspection.legacy_conversation_store(
                    &config.user_data_dir,
                    &identity.profile_id,
                    OriginalProfileRegistry::Conversation.directory(),
                )?;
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
            let read_core_conversation =
                async |inspection: &mut NativeArtifactInspection<_>,
                       pack: &tobkiri_core::pack::VerifiedPack,
                       read: ShellRegistryRead<'_>| {
                    let Some(active) =
                        runtime.core_registry_presentation(listener.verified_source(), read)?
                    else {
                        return Ok(None);
                    };
                    let mounted = active
                        .mounted_ui()
                        .context("Core Conversation UI is unavailable")?;
                    let source_profile = &identity.profile_id;
                    let document = inspection
                        .read_legacy_conversation_document(
                            &config.user_data_dir,
                            source_profile,
                            OriginalProfileRegistry::Conversation.directory(),
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    revalidate()?;
                    ensure!(
                        runtime.core_presentation_is_current(&active),
                        "Core Conversation caller retired"
                    );
                    let invocation = job
                        .invocation()
                        .context("Conversation invocation retired")?;
                    let output = mounted
                        .read_registry(
                            read,
                            &invocation,
                            &pack.hash,
                            source_profile,
                            document.text().map_err(conversation_registry_error)?,
                            execution_deadline,
                            &cancellation,
                        )
                        .await
                        .and_then(|wire| Ok(CoreValue::parse_guest(wire.as_bytes(), &graph)?));
                    Ok::<_, anyhow::Error>(Some((active, output)))
                };
            let (request, apply) = match operation {
                NativeRegistryRequest::UiPreferences { request } => {
                    let payload = std::str::from_utf8(&request)
                        .map_err(|_| OriginalUiPreferencesRejected::Invalid)?;
                    let pack = reacquire_ui_preferences_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.ui-preferences.source@1.0")?;
                    let stage = OpName::parse("stage-write")?;
                    let validate = OpName::parse("validate-publication")?;
                    let invocation = job
                        .invocation()
                        .context("UI Preferences invocation retired")?;
                    let port = inspection
                        .prepare_declared_read_only_pair(
                            &pack,
                            [(&shape, &stage), (&shape, &validate)],
                            &profile,
                            execution_deadline,
                        )
                        .await?;
                    let prepared = prepare_original_ui_preferences_write(
                        port,
                        &invocation,
                        &config.user_data_dir,
                        OriginalUiPreferencesRequest {
                            payload,
                            deadline: execution_deadline,
                        },
                        &graph,
                        revalidate,
                        |wake| tokio::time::sleep_until(wake.into()),
                    )
                    .await?;
                    // Hold the Store transaction until the component has finished cleanup.
                    ui_preferences_write = Some(prepared);
                    return Ok(PreparedReply {
                        wire: CoreBuffer::copy_from(b"null", &graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::UiModelState {
                    request,
                    strategy_catalog,
                } => {
                    let is_write = request.is_some();
                    let uses_catalog = strategy_catalog.is_some();
                    let pack = reacquire_ui_model_state_pack(
                        &inspection,
                        listener.verified_source(),
                        is_write,
                        uses_catalog,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.ui-model-state.source@1.0")?;
                    let invocation = job
                        .invocation()
                        .context("UI Model State invocation retired")?;
                    let caller = OriginalUiModelStateCaller {
                        profile: &identity.profile_id,
                        principal: "shell.tauri.default",
                    };
                    if let Some(request) = request {
                        let payload = std::str::from_utf8(&request)
                            .context("UI Model State request is not UTF-8")?;
                        let strategy_catalog = strategy_catalog
                            .as_deref()
                            .map(std::str::from_utf8)
                            .transpose()
                            .context("UI Model State strategy catalog is not UTF-8")?;
                        let locked = lock_original_ui_model_state_write(
                            &invocation,
                            &config.user_data_dir,
                            execution_deadline,
                            revalidate,
                            |wake| tokio::time::sleep_until(wake.into()),
                        )
                        .await?;
                        let stage = OpName::parse("stage-state")?;
                        let recovery = OpName::parse("stage-recovery")?;
                        let port = inspection
                            .prepare_declared_read_only_pair(
                                &pack,
                                [(&shape, &stage), (&shape, &recovery)],
                                &profile,
                                execution_deadline,
                            )
                            .await?;
                        revalidate()?;
                        let prepared = prepare_original_ui_model_state_write(
                            port,
                            locked,
                            caller,
                            OriginalUiModelStateRequest {
                                payload,
                                strategy_catalog,
                            },
                            &graph,
                        )
                        .await?;
                        ui_model_state_write = Some(prepared);
                        // Keep the owner result private until cleanup and publication finish.
                        return Ok(PreparedReply {
                            wire: CoreBuffer::copy_from(b"null", &graph)?,
                            document: None,
                            projected_local_chat: false,
                        });
                    }
                    let read = OpName::parse("read-state")?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack,
                            &shape,
                            &read,
                            &profile,
                            execution_deadline,
                            0,
                        )
                        .await?;
                    revalidate()?;
                    let output = read_original_ui_model_state(
                        port,
                        &invocation,
                        &config.user_data_dir,
                        caller,
                        &graph,
                    )
                    .await?;
                    return Ok(PreparedReply {
                        wire: output,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::Provider { request, apply } => (request, apply),
                NativeRegistryRequest::ConversationTitleUpdate {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("Conversation title input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let request = conversation_title::decode(&input)?;
                    let pack = super::launch_metadata::reacquire_conversation_title_update_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    conversation_title_owner = Some(inspection.legacy_conversation_store(
                        &config.user_data_dir,
                        &identity.profile_id,
                        OriginalProfileRegistry::Conversation.directory(),
                    )?);
                    let observed = conversation_title_owner
                        .as_mut()
                        .unwrap()
                        .observe_locked(&graph, || {
                            checkpoint()
                                .and_then(|()| continue_current())
                                .and_then(|()| checkpoint())
                                .map_err(publication_checkpoint_error)
                        })
                        .map_err(conversation_title::before_stage_read_error)?;
                    NativeRegistryRequest::check_conversation_title_document_capacity(
                        observed.as_ref().map(CoreBuffer::as_bytes),
                        request.title.as_bytes(),
                    )?;
                    revalidate()?;
                    let staged = inspection
                        .stage_legacy_conversation_title_update(
                            &pack,
                            conversation_title_owner.as_ref().unwrap(),
                            request.request,
                        )
                        .await?;
                    revalidate()?;
                    return conversation_title::replacement(staged, &graph);
                }
                NativeRegistryRequest::ProviderRemotePublication {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("remote publication input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let payload = remote_publication::decode(&input, &graph)?;
                    let pack = super::launch_metadata::reacquire_remote_provider_publication_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    provider_publication_owner = Some(inspection.legacy_provider_registry(
                        &config.user_data_dir,
                        &identity.profile_id,
                        OriginalProfileRegistry::Provider.directory(),
                    )?);
                    let observed = provider_publication_owner
                        .as_mut()
                        .unwrap()
                        .observe_locked(&graph, || {
                            checkpoint()
                                .and_then(|()| continue_current())
                                .and_then(|()| checkpoint())
                                .map_err(publication_checkpoint_error)
                        })
                        .map_err(remote_publication::before_stage_read_error)?;
                    NativeRegistryRequest::check_remote_publication_document_capacity(
                        observed.as_ref().map(CoreBuffer::as_bytes),
                    )?;
                    revalidate()?;
                    let staged = inspection
                        .stage_legacy_remote_provider_publication(
                            &pack,
                            provider_publication_owner.as_ref().unwrap(),
                            payload.prepared_record,
                            payload.credential_handle.as_str().unwrap(),
                            payload.expected_revision,
                        )
                        .await?;
                    revalidate()?;
                    let document = remote_publication::replacement(staged, &graph)?;
                    return Ok(PreparedReply {
                        wire: CoreBuffer::copy_from(remote_publication::SAVED, &graph)?,
                        document: Some(document),
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::ProviderModelAccessPublication {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("Model Access publication input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let payload = model_access_publication::decode(&input)?;
                    let pack = super::launch_metadata::reacquire_model_access_publication_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let owner =
                        provider_publication_owner.insert(inspection.legacy_provider_registry(
                            &config.user_data_dir,
                            &identity.profile_id,
                            OriginalProfileRegistry::Provider.directory(),
                        )?);
                    let observed = owner
                        .observe_locked(&graph, || {
                            checkpoint()
                                .and_then(|()| continue_current())
                                .and_then(|()| checkpoint())
                                .map_err(publication_checkpoint_error)
                        })
                        .map_err(model_access_publication::before_stage_read_error)?;
                    model_access_publication::check_document_capacity(
                        observed.as_ref().map(CoreBuffer::as_bytes),
                        &identity.profile_id,
                        &payload,
                    )?;
                    revalidate()?;
                    let staged = inspection
                        .stage_legacy_provider_model_access_publication(
                            &pack,
                            owner,
                            payload.provider_instance_id,
                            payload.policy,
                            payload.expected_revision,
                        )
                        .await?;
                    revalidate()?;
                    return model_access_publication::replacement(
                        staged,
                        &identity.profile_id,
                        payload.provider_instance_id,
                        &graph,
                    );
                }
                NativeRegistryRequest::ModelAccessEffectValidation {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("Model Access effect input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let payload = model_access_effect::decode(&input)?;
                    let pack = super::launch_metadata::reacquire_model_access_effect_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    // Validation consumes no Registry read, port authority or
                    // publication permit. Keep the exact funded JSON bytes alive.
                    inspection
                        .validate_legacy_provider_model_access_effect(
                            &pack,
                            payload.request(),
                            payload.plan(),
                        )
                        .await?;
                    revalidate()?;
                    return Ok(PreparedReply {
                        wire: CoreBuffer::copy_from(model_access_effect::VALID, &graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::ProviderPublicPrepare {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("public Provider prepare input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    let (request, digest) = public_prepare::decode(&input, &graph)?;
                    let pack = super::launch_metadata::reacquire_provider_public_prepare_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let target = inspection.legacy_provider_registry(
                        &config.user_data_dir,
                        &identity.profile_id,
                        OriginalProfileRegistry::Provider.directory(),
                    )?;
                    // Both observations execute the original physical reader with
                    // a fresh Host lease/cancel/deadline check on either side.
                    let read = observe_registry(target, None)?;
                    let output = inspection
                        .invoke_live_legacy_provider_public_prepare(
                            &pack,
                            &identity.profile_id,
                            &request,
                            digest
                                .as_str()
                                .context("public Provider digest is not a string")?,
                            read,
                        )
                        .await?;
                    revalidate()?;
                    return Ok(PreparedReply {
                        wire: output.encode_guest(&graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::ProviderSnapshot { role } => {
                    let pack = reacquire_provider_snapshot_pack(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let read = ShellRegistryRead::ProviderSettings;
                    let presentation = match role {
                        OriginalProviderSnapshotRole::ShellSettings => {
                            runtime.core_registry_presentation(listener.verified_source(), read)?
                        }
                        _ => None,
                    };
                    if let Some(presentation) = presentation {
                        let mounted = presentation
                            .mounted_ui()
                            .context("Core Provider Settings presentation is unavailable")?;
                        let document = inspection
                            .read_legacy_provider_document(
                                &config.user_data_dir,
                                &identity.profile_id,
                                OriginalProfileRegistry::Provider.directory(),
                            )
                            .await
                            .map_err(provider_snapshot_error)?;
                        revalidate()?;
                        ensure!(
                            runtime.core_presentation_is_current(&presentation),
                            "Core Provider Settings caller retired"
                        );
                        let invocation = job
                            .invocation()
                            .context("Provider Settings invocation retired")?;
                        let result = mounted
                            .read_registry(
                                read,
                                &invocation,
                                &pack.hash,
                                &identity.profile_id,
                                document.text().map_err(provider_snapshot_error)?,
                                execution_deadline,
                                &cancellation,
                            )
                            .await;
                        core_registry_presentation = Some(presentation);
                        let output = CoreValue::parse_guest(result?.as_bytes(), &graph)?;
                        return decode_owner_read_reply(
                            output,
                            &graph,
                            PROVIDER_SNAPSHOT_REPLY_LIMIT,
                            ProviderSnapshotRequiresLegacyRead,
                        );
                    }
                    let output = if role.is_health() {
                        inspection
                            .read_legacy_provider_health(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                                OriginalProfileRegistry::Provider.directory(),
                            )
                            .await
                    } else {
                        inspection
                            .read_legacy_provider_snapshot(
                                &pack,
                                &config.user_data_dir,
                                &identity.profile_id,
                                OriginalProfileRegistry::Provider.directory(),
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
                            OriginalProfileRegistry::Provider.directory(),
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
                    let read = ShellRegistryRead::ModelSettings;
                    if let Some(presentation) =
                        runtime.core_registry_presentation(listener.verified_source(), read)?
                    {
                        let mounted = presentation
                            .mounted_ui()
                            .context("Core Model Settings presentation is unavailable")?;
                        let document = inspection
                            .read_legacy_model_document(
                                &config.user_data_dir,
                                &identity.profile_id,
                                OriginalProfileRegistry::Model.directory(),
                            )
                            .await
                            .map_err(model_registry_error)?;
                        revalidate()?;
                        ensure!(
                            runtime.core_presentation_is_current(&presentation),
                            "Core Settings caller retired"
                        );
                        let invocation = job.invocation().context("Settings invocation retired")?;
                        let wire = mounted
                            .read_registry(
                                read,
                                &invocation,
                                &pack.hash,
                                &identity.profile_id,
                                document.text().map_err(model_registry_error)?,
                                execution_deadline,
                                &cancellation,
                            )
                            .await;
                        core_registry_presentation = Some(presentation);
                        return Ok(PreparedReply {
                            wire: wire?,
                            document: None,
                            projected_local_chat: false,
                        });
                    }
                    let output = inspection
                        .list_legacy_model_settings(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            OriginalProfileRegistry::Model.directory(),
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
                    let target = inspection.legacy_model_registry(
                        &config.user_data_dir,
                        &identity.profile_id,
                        OriginalProfileRegistry::Model.directory(),
                    )?;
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
                    presentation,
                } => {
                    let pack = reacquire_conversation_read_pack(
                        &inspection,
                        listener.verified_source(),
                        caller,
                        checkpoint,
                    )?;
                    revalidate()?;
                    if caller == ConversationReadCaller::Shell {
                        let read = ShellRegistryRead::Conversation {
                            id: &conversation_id,
                        };
                        if let Some((active, result)) =
                            read_core_conversation(&mut inspection, &pack, read).await?
                        {
                            core_registry_presentation = Some(active);
                            return if presentation {
                                decode_conversation_presentation(result?, &graph)
                            } else {
                                decode_conversation_read_reply(result?, &graph)
                            };
                        }
                    }
                    let output = inspection
                        .get_legacy_conversation(
                            &pack,
                            &config.user_data_dir,
                            &identity.profile_id,
                            OriginalProfileRegistry::Conversation.directory(),
                            &conversation_id,
                        )
                        .await
                        .map_err(conversation_registry_error)?;
                    return decode_conversation_read_reply(output, &graph);
                }
                request @ (NativeRegistryRequest::ConversationList
                | NativeRegistryRequest::ConversationListPresentation) => {
                    let presentation =
                        matches!(request, NativeRegistryRequest::ConversationListPresentation);
                    let pack = reacquire_conversation_list_pack(
                        &inspection,
                        listener.verified_source(),
                        presentation,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let root = &config.user_data_dir;
                    let profile = &identity.profile_id;
                    let directory = OriginalProfileRegistry::Conversation.directory();
                    if presentation {
                        let read = ShellRegistryRead::ConversationList;
                        if let Some((active, result)) =
                            read_core_conversation(&mut inspection, &pack, read).await?
                        {
                            core_registry_presentation = Some(active);
                            return decode_conversation_presentation(result?, &graph);
                        }
                    }
                    let output = if presentation {
                        inspection
                            .present_legacy_conversation_list(&pack, root, profile, directory)
                            .await
                    } else {
                        inspection
                            .list_legacy_conversations(&pack, root, profile, directory)
                            .await
                    }
                    .map_err(conversation_registry_error)?;
                    if presentation {
                        return decode_conversation_presentation(output, &graph);
                    }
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
                                OriginalProfileRegistry::Conversation.directory(),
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
                                OriginalProfileRegistry::Conversation.directory(),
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
                                    &pack,
                                    root,
                                    profile,
                                    OriginalProfileRegistry::Conversation.directory(),
                                    id,
                                    candidate,
                                )
                                .await
                                .map_err(conversation_registry_error)?;
                            (output, None)
                        }
                        Some(LinkedConversationReadState::ConfirmParent(prepared)) => {
                            let (output, confirmed) = inspection
                                .confirm_legacy_linked_conversation_parent(
                                    &pack,
                                    root,
                                    profile,
                                    OriginalProfileRegistry::Conversation.directory(),
                                    id,
                                    prepared,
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
                                    &pack,
                                    root,
                                    profile,
                                    OriginalProfileRegistry::Conversation.directory(),
                                    id,
                                    confirmed,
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
                                .get_legacy_conversation(
                                    &pack,
                                    root,
                                    profile,
                                    OriginalProfileRegistry::Conversation.directory(),
                                    id,
                                )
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
                            OriginalProfileRegistry::Conversation.directory(),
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
                            OriginalProfileRegistry::Conversation.directory(),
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
                            OriginalProfileRegistry::Model.directory(),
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
                            return Err(LegacySavedTurnSettlementError::Storage.into());
                        }
                        OriginalSavedInputOutcome::LegacyFallback => {
                            return Err(LegacySavedTurnSettlementError::RequiresLegacyCodec.into());
                        }
                    };
                    return Ok(PreparedReply {
                        wire: encode_saved_input_reply(reply.as_ref(), &graph)?,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::SavedCalculator {
                    phase: phase @ (SavedCalculatorPhase::Evaluate | SavedCalculatorPhase::Validate),
                    caller,
                    input_bytes,
                    receive_input,
                } => {
                    let funding = input_funding
                        .take()
                        .context("saved Calculator input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        SavedOrchestrationStepError::Invalid
                    );
                    let wire = saved_calculator::run_read_only(
                        &mut inspection,
                        listener.verified_source(),
                        &checkpoint,
                        &revalidate,
                        execution_deadline,
                        phase,
                        caller,
                        (input, funding),
                    )
                    .await?;
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::SavedCalculator {
                    phase: SavedCalculatorPhase::Settle,
                    input_bytes,
                    receive_input,
                    ..
                } => {
                    let _funding = input_funding
                        .take()
                        .context("saved Calculator input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        "saved Calculator body differs from its funded length"
                    );
                    let request = saved_calculator::parse(&input)?;
                    revalidate()?;
                    let authority = super::launch_metadata::reacquire_saved_calculator(
                        &inspection, listener.verified_source(), checkpoint,
                    )?;
                    let permit = publish_permit
                        .take()
                        .context("saved Calculator publication permit is missing")?;
                    let invocation = job.invocation().context("saved Calculator invocation retired")?;
                    permit()?;
                    require_current_source()?;
                    // Until AuthorityStore is closed, keep all checks local.
                    // The remote guard reads the same legacy Authority DB.
                    let owner = saved_calculator::Owner::new(&app, &checkpoint);
                    let settlement = tokio::task::block_in_place(|| authority.settle(
                        &owner, &invocation, &cancellation, execution_deadline, request,
                    ))?;
                    super::launch_metadata::reacquire_saved_calculator(
                        &inspection, listener.verified_source(), checkpoint,
                    )?;
                    require_current_source()?;
                    let wire = saved_calculator::encode(&settlement, &graph)?;
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::JobDispatchStatus {
                    operation,
                    input_bytes,
                    receive_input,
                } => {
                    let revalidate_status = || {
                        revalidate()?;
                        reacquire_job_dispatch_status_source(
                            &inspection,
                            listener.verified_source(),
                            checkpoint,
                        )?;
                        revalidate()
                    };
                    checkpoint()?;
                    reacquire_job_dispatch_status_source(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("job dispatch status input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        OriginalJobDispatchLedgerError::Denied
                    );
                    revalidate_status()?;
                    let request = parse_job_dispatch_status_input(operation, &input)?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let guard = |phase| match phase {
                        OriginalSavedTurnCheck::Live => revalidate(),
                        OriginalSavedTurnCheck::Publish => {
                            revalidate_status()?;
                            let permit = publish_permit
                                .as_ref()
                                .context("job dispatch status publication permit is missing")?;
                            permit()?;
                            revalidate_status()
                        }
                    };
                    let reply = tokio::task::block_in_place(|| match request {
                        JobDispatchStatusInput::Read(request) => read_original_job_dispatch_entry(
                            &data,
                            &profile,
                            request.key,
                            &graph,
                            execution_deadline,
                            guard,
                        ),
                        JobDispatchStatusInput::Settle(request) => {
                            let observed = decode_job_dispatch_bytes(
                                request.observed,
                                JOB_DISPATCH_STATUS_ROW_LIMIT,
                                &graph,
                            )?;
                            let result = decode_job_dispatch_bytes(
                                request.result,
                                JOB_DISPATCH_STATUS_RESULT_LIMIT,
                                &graph,
                            )?;
                            settle_original_job_dispatch_status(
                                &data,
                                &profile,
                                request.key,
                                observed.as_bytes(),
                                request.status,
                                result.as_bytes(),
                                &graph,
                                execution_deadline,
                                guard,
                            )
                            .map(OriginalJobDispatchStatusRead::Observed)
                        }
                    })?;
                    revalidate_status()?;
                    let wire = encode_job_dispatch_status_reply(&reply, &graph)?;
                    return Ok(PreparedReply {
                        wire,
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
                            &pack, &shape, &operation, &profile, execution_deadline, 3,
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
                NativeRegistryRequest::TurnCancellation { turn_id, confirm } => {
                    let (pack, shape) = reacquire_turn_cancellation_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let operation = OpName::parse(if confirm { "confirm" } else { "request" })?;
                    let port = inspection
                        .prepare_declared_read_only_port(
                            &pack, &shape, &operation, &profile, execution_deadline, 2,
                        )
                        .await?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let permit = Arc::clone(
                        publish_permit
                            .as_ref()
                            .context("Turn cancellation permit is missing")?,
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
                        cancel_legacy_saved_turn_from_admitted_port(
                            &data,
                            &profile,
                            &turn_id,
                            &graph,
                            execution_deadline,
                            authorize,
                            |row| {
                                handle.block_on(invoke_original_saved_turn_cancellation_port(
                                    port, row, &graph,
                                ))
                            },
                        )
                    })?;
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::GuidanceStop {
                    turn_id,
                    expected_active_turn_id,
                } => {
                    let (pack, shape) =
                        reacquire_guidance_stop_pack(&inspection, listener.verified_source(), checkpoint)?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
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
                    let permit = Arc::clone(
                        publish_permit
                            .as_ref()
                            .context("Guidance stop permit is missing")?,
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
                    let expected_active = expected_active_turn_id.as_deref();
                    let handle = tokio::runtime::Handle::current();
                    let receipt = tokio::task::block_in_place(|| {
                        prepare_legacy_guidance_stop_from_admitted_port(
                            &data,
                            &profile,
                            &turn_id,
                            expected_active,
                            &graph,
                            execution_deadline,
                            authorize,
                            |rows| {
                                handle.block_on(invoke_original_guidance_stop_port(
                                    port,
                                    &turn_id,
                                    expected_active,
                                    rows,
                                    &graph,
                                ))
                            },
                        )
                    })?;
                    let receipt = receipt.map(|result| {
                        serde_json::json!({
                            "active_turn_id": result.active_turn_id,
                            "cancelled_guidance": result.cancelled_guidance,
                        })
                    });
                    let wire = CoreBuffer::copy_from(&serde_json::to_vec(&receipt)?, &graph)
                        .map_err(|_| LegacySavedTurnSettlementError::Capacity)?;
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
                NativeRegistryRequest::UiSettingsView {
                    role,
                    input_bytes,
                    receive_input,
                } => {
                    checkpoint()?;
                    let funding = input_funding
                        .take()
                        .context("UI Settings View input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    ensure!(
                        input.len() == input_bytes && input.capacity() <= input_bytes,
                        "UI Settings View input differs from its funded length"
                    );
                    let presentation = std::str::from_utf8(&input)
                        .map_err(|_| OriginalUiSettingsViewError::Invalid)?;
                    revalidate()?;
                    let pack = reacquire_ui_settings_view_pack(
                        &inspection,
                        listener.verified_source(),
                        role,
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.ui-settings-view.source@1.0")?;
                    let operation = OpName::parse("project")?;
                    let invocation = job
                        .invocation()
                        .context("UI Settings View invocation retired")?;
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
                    let wire = read_original_ui_settings_view(
                        port,
                        &invocation,
                        &config.user_data_dir,
                        role,
                        presentation,
                        &graph,
                    )
                    .await?;
                    drop(input);
                    drop(funding);
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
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
                    require_canonical_registry_input(&input, &graph)?;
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
                NativeRegistryRequest::McpGateway {
                    phase,
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let funding = input_funding
                        .take()
                        .context("MCP Gateway input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    require_canonical_registry_input(&input, &graph)?;
                    let pack = reacquire_mcp_gateway_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.mcp-gateway.data@1.0")?;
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
                        MCP_GATEWAY_RESULT_LIMIT,
                        &graph,
                    );
                }
                NativeRegistryRequest::MediaInspect {
                    phase,
                    input_bytes,
                    workspace,
                    receive_input,
                } => {
                    require_current_source()?;
                    let funding = input_funding
                        .take()
                        .context("Media Inspect input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    if matches!(
                        phase,
                        MediaInspectPhase::ReadDocumentFile | MediaInspectPhase::StatMediaFile
                    ) {
                        ensure!(
                            phase.has_launch_proof(listener.verified_source()),
                            "admitted Media source does not permit the native File effect"
                        );
                        require_media_file_path(&input)?;
                        let profile = ProfileId::parse(&identity.profile_id)?;
                        let binding = workspace.binding();
                        let verify_source = || {
                            revalidate_media_inspect_source(
                                &inspection,
                                listener.verified_source(),
                                checkpoint,
                            )
                        };
                        verify_source()?;
                        // Authenticate immediately around the effect, keeping signed
                        // source I/O outside those two checks. Native syscalls use
                        // the local job/cancellation checkpoint throughout.
                        let reply = if phase == MediaInspectPhase::StatMediaFile {
                            run_media_file_stat(&input, &graph, revalidate, |relative| {
                                let data = DataRoot::open_existing(&config.user_data_dir)?;
                                stat_original_media_workspace_file(
                                    &data,
                                    &profile,
                                    &binding,
                                    relative,
                                    &graph,
                                    execution_deadline,
                                    checkpoint,
                                )
                            })
                        } else {
                            run_media_document_file_read(&input, &graph, revalidate, |relative| {
                                let data = DataRoot::open_existing(&config.user_data_dir)?;
                                read_original_media_workspace_file(
                                    &data,
                                    &profile,
                                    &binding,
                                    (relative, MEDIA_DOCUMENT_FILE_READ_LIMIT),
                                    &graph,
                                    execution_deadline,
                                    checkpoint,
                                )
                            })
                        };
                        verify_source()?;
                        return reply;
                    }
                    std::str::from_utf8(&input)
                        .map_err(|_| SavedOrchestrationStepError::Invalid)?;
                    revalidate()?;
                    let pack = reacquire_media_inspect_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let binding = workspace.binding();
                    let verify_workspace = || {
                        verify_original_media_workspace(
                            &data,
                            &profile,
                            &binding,
                            &graph,
                            execution_deadline,
                            checkpoint,
                        )
                    };
                    verify_workspace()?;
                    let shape = ShapeRef::parse("local.media-inspect.data@1.0")?;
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
                    let output = invoke_original_media_inspect_port(
                        port,
                        input,
                        funding,
                        phase.output_limit() as u64,
                    )
                    .await?;
                    let reply = preserve_opaque_data_reply(
                        output.as_str(),
                        phase.output_limit(),
                        &graph,
                    )?;
                    drop(output);
                    verify_workspace()?;
                    return Ok(reply);
                }
                NativeRegistryRequest::FileList {
                    input_bytes,
                    recursive,
                    workspace,
                    receive_input,
                } => {
                    require_current_source()?;
                    let _funding = input_funding
                        .take()
                        .context("File list input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    let directory = require_file_list_directory(&input)?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let binding = workspace.binding();
                    let verify_source = || {
                        revalidate_file_list_source(
                            &inspection,
                            listener.verified_source(),
                            checkpoint,
                        )
                    };
                    verify_source()?;
                    revalidate()?;
                    let outcome = list_original_selected_workspace_files(
                        &data,
                        &profile,
                        &binding,
                        (directory, recursive),
                        &graph,
                        execution_deadline,
                        checkpoint,
                    );
                    revalidate()?;
                    verify_source()?;
                    let wire = outcome?;
                    ensure!(
                        wire.as_bytes().len() <= FILE_LIST_REPLY_LIMIT,
                        SavedOrchestrationStepError::Capacity
                    );
                    return Ok(PreparedReply {
                        wire,
                        document: None,
                        projected_local_chat: false,
                    });
                }
                NativeRegistryRequest::FileRead {
                    input_bytes,
                    workspace,
                    receive_input,
                } => {
                    require_current_source()?;
                    ensure!(
                        listener.verified_source().permits_file_read(),
                        "admitted File source does not permit ordinary File read"
                    );
                    let _funding = input_funding
                        .take()
                        .context("File read input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    require_file_read_path(&input)?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let binding = workspace.binding();
                    let verify_source = || {
                        revalidate_file_list_source(
                            &inspection,
                            listener.verified_source(),
                            checkpoint,
                        )
                    };
                    let verify = || {
                        verify_source()?;
                        revalidate()
                    };
                    let reply = run_original_file_read(&input, &graph, verify, |raw_path| {
                        read_original_selected_workspace_file(
                            &data,
                            &profile,
                            &binding,
                            raw_path,
                            &graph,
                            execution_deadline,
                            checkpoint,
                        )
                    })?;
                    return Ok(reply);
                }
                NativeRegistryRequest::FileSearch {
                    input_bytes,
                    workspace,
                    receive_input,
                } => {
                    require_current_source()?;
                    ensure!(
                        listener.verified_source().permits_file_search(),
                        "admitted File source does not permit Workspace search"
                    );
                    let _funding = input_funding
                        .take()
                        .context("File search input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    require_file_search_input(&input)?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let data = DataRoot::open_existing(&config.user_data_dir)?;
                    let binding = workspace.binding();
                    let verify_source = || {
                        revalidate_file_list_source(
                            &inspection,
                            listener.verified_source(),
                            checkpoint,
                        )
                    };
                    let verify = || {
                        verify_source()?;
                        revalidate()
                    };
                    let reply =
                        run_original_file_search(&input, &graph, verify, |directory, pattern| {
                            search_original_selected_workspace_files(
                                &data,
                                &profile,
                                &binding,
                                (directory, pattern),
                                &graph,
                                execution_deadline,
                                checkpoint,
                            )
                        })?;
                    return Ok(reply);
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
                NativeRegistryRequest::ShellPolicy {
                    input_bytes,
                    receive_input,
                } => {
                    require_current_source()?;
                    let funding = input_funding
                        .take()
                        .context("Shell policy input funding is missing")?;
                    let input = receive_input(execution_deadline)?;
                    if input.len() != input_bytes || input.capacity() > input_bytes {
                        return Err(SavedOrchestrationStepError::Invalid.into());
                    }
                    revalidate()?;
                    require_canonical_registry_input(&input, &graph)?;
                    let pack = reacquire_shell_policy_pack(
                        &inspection,
                        listener.verified_source(),
                        checkpoint,
                    )?;
                    revalidate()?;
                    let profile = ProfileId::parse(&identity.profile_id)?;
                    let shape = ShapeRef::parse("local.shell-policy.data@1.0")?;
                    let operation = OpName::parse("classify")?;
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
                        SHELL_POLICY_FRAME_LIMIT,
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
                        AiGatewayDataOperation::ReviewerGatewayResult(role) => {
                            require_reviewer_gateway_result_role(&input, role)?;
                            (
                                reacquire_reviewer_gateway_result_pack(
                                    &inspection,
                                    source,
                                    role,
                                    checkpoint,
                                )?,
                                GATEWAY_RESULT_SHAPE,
                                GATEWAY_RESULT_OPERATION,
                            )
                        }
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
            let target = inspection.legacy_provider_registry(
                &config.user_data_dir,
                &identity.profile_id,
                OriginalProfileRegistry::Provider.directory(),
            )?;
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
                check_closed_worker().and_then(|()| {
                    if let Some(presentation) = &core_registry_presentation {
                        ensure!(
                            runtime.core_presentation_is_current(presentation),
                            "Core Registry caller retired"
                        );
                    }
                    let outcome = outcome.map_err(|error| anyhow!(error))?;
                    if outcome.is_err() && registry_limit.load(Ordering::Acquire) {
                        let error = if model_save {
                            NativeArtifactError::ModelRegistryLimitBeforePublish
                        } else {
                            NativeArtifactError::ProviderRegistryLimitBeforePublish
                        };
                        return Err(error.into());
                    }
                    let mut reply = outcome?;
                    if ui_preferences_write_requested {
                        let prepared = ui_preferences_write
                            .take()
                            .context("UI Preferences write lost its staged Store transaction")?;
                        let permit = publish_permit
                            .take()
                            .context("UI Preferences publication permit is missing")?;
                        permit()?;
                        let receipt = prepared
                            .finish(|| revalidate().map_err(publication_checkpoint_error))
                            .map_err(|error| anyhow!(error))?;
                        return Ok(RegistryResponse::Wire(receipt));
                    }
                    if ui_model_state_write_requested {
                        let prepared = ui_model_state_write
                            .take()
                            .context("UI Model State write lost its staged Store transaction")?;
                        let recovers_primary = prepared.recovers_primary();
                        if prepared.needs_publication() {
                            // Offer write authority after component cleanup and before the
                            // Store creates its first publication file.
                            revalidate()?;
                            let permit = publish_permit
                                .take()
                                .context("UI Model State publication permit is missing")?;
                            permit()?;
                        } else {
                            revalidate()?;
                        }
                        let written = prepared
                            .finish(|| revalidate().map_err(publication_checkpoint_error))
                            .map_err(|error| anyhow!(error))?;
                        match written {
                            Ok(receipt) if recovers_primary => {
                                return Ok(RegistryResponse::UiModelStateRecovered(receipt));
                            }
                            Ok(receipt) => reply.wire = receipt,
                            Err(rejection) => {
                                ensure!(recovers_primary);
                                return Ok(RegistryResponse::UiModelStateRecoveredRejection(
                                    rejection,
                                ));
                            }
                        }
                    }
                    if let Some(document) = reply.document {
                        let title_owner = conversation_title_owner.take();
                        let is_title = title_owner.is_some();
                        let target = if let Some(owner) =
                            title_owner.or_else(|| provider_publication_owner.take())
                        {
                            owner
                        } else {
                            registry
                                .lock()
                                .map_err(|_| anyhow!("Registry lock unavailable"))?
                                .take()
                                .context("native staging lost its Registry lock")?
                        };
                        let checkpoint_count = Cell::new(0);
                        let final_checkpoint = || {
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
                        };
                        if is_title {
                            target.publish_original_conversation_title(
                                document.as_bytes(),
                                final_checkpoint,
                            )?;
                        } else if model_access_publication_requested {
                            target.publish_original_provider_model_access(
                                document.as_bytes(),
                                final_checkpoint,
                            )?;
                        } else {
                            target.publish(document.as_bytes(), final_checkpoint)?;
                        }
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
    drop(provider_publication_owner);
    drop(conversation_title_owner);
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

fn require_reviewer_gateway_result_role(
    input: &[u8],
    role: OriginalReviewerHealthRole,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Input<'a> {
        #[serde(borrow)]
        role: &'a RawValue,
    }

    let input: Input<'_> =
        serde_json::from_slice(input).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    let expected = match role {
        OriginalReviewerHealthRole::Quote => r#""quote-generate""#,
        OriginalReviewerHealthRole::Generate => r#""generate""#,
    };
    ensure!(input.role.get() == expected, NativeArtifactError::Denied);
    Ok(())
}

fn require_canonical_registry_input(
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

fn preserve_opaque_data_reply(
    output: &str,
    limit: usize,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    if output.is_empty() || output.len() > limit {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    // WIT already guarantees UTF-8. Leave JSON shape and numeric validation to
    // the original Python owner so large integers and finite floats are kept.
    let wire = CoreBuffer::copy_from(output.as_bytes(), budget)
        .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn require_file_list_directory(input: &[u8]) -> Result<&[u8]> {
    require_canonical_workspace_path(input, FILE_LIST_INPUT_LIMIT)
}

fn require_file_read_path(input: &[u8]) -> Result<&[u8]> {
    require_canonical_workspace_path(input, FILE_READ_INPUT_LIMIT)
}

fn check_file_search_input_size(input_bytes: usize) -> Result<()> {
    if input_bytes < 6 {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    if input_bytes > FILE_SEARCH_INPUT_LIMIT {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    Ok(())
}

fn require_file_search_input(input: &[u8]) -> Result<(&[u8], &str)> {
    check_file_search_input_size(input.len())?;
    let directory_len = u32::from_be_bytes(
        input[..4]
            .try_into()
            .map_err(|_| SavedOrchestrationStepError::Invalid)?,
    ) as usize;
    if directory_len > FILE_SEARCH_PART_LIMIT {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    let directory_end = 4_usize
        .checked_add(directory_len)
        .ok_or(SavedOrchestrationStepError::Capacity)?;
    let directory = input
        .get(4..directory_end)
        .ok_or(SavedOrchestrationStepError::Invalid)?;
    require_canonical_workspace_path(directory, FILE_SEARCH_PART_LIMIT)?;
    let pattern_bytes = input
        .get(directory_end..)
        .ok_or(SavedOrchestrationStepError::Invalid)?;
    if pattern_bytes.is_empty() {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    if pattern_bytes.len() > FILE_SEARCH_PART_LIMIT {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    let pattern =
        std::str::from_utf8(pattern_bytes).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    if pattern.chars().count() > FILE_SEARCH_PATTERN_CHAR_LIMIT {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    Ok((directory, pattern))
}

fn require_canonical_workspace_path(input: &[u8], limit: usize) -> Result<&[u8]> {
    if input.is_empty() {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    if input.len() > limit {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    if input == b"." {
        return Ok(input);
    }
    if input.contains(&0)
        || input
            .split(|byte| *byte == b'/')
            .any(|component| matches!(component, b"" | b"." | b".."))
    {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    Ok(input)
}

fn run_original_file_read(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    mut revalidate: impl FnMut() -> Result<()>,
    read: impl FnOnce(&[u8]) -> Result<OriginalMediaFileRead>,
) -> Result<PreparedReply> {
    let path = require_file_read_path(input)?;
    revalidate()?;
    let outcome = read(path);
    // Source identity and the current Host lease are rechecked before a native
    // physical outcome can be converted into an ordinary File reply.
    revalidate()?;
    let read = match outcome {
        Ok(read) => read,
        Err(error) => {
            if let Some(failure) = error.downcast_ref::<OriginalFileReadFailure>() {
                return encode_original_file_read_failure(failure, path, budget);
            }
            return Err(error);
        }
    };
    if read.size > FILE_READ_CONTENT_LIMIT as u64
        || read.bytes.as_bytes().len() > FILE_READ_CONTENT_LIMIT
    {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    let length = 9_usize
        .checked_add(read.bytes.as_bytes().len())
        .ok_or(SavedOrchestrationStepError::Capacity)?;
    let wire = CoreBuffer::write_exact(length, budget, |bytes| {
        bytes[0] = 0;
        bytes[1..9].copy_from_slice(&read.size.to_be_bytes());
        bytes[9..].copy_from_slice(read.bytes.as_bytes());
        Ok(())
    })
    .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn run_original_file_search(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    mut revalidate: impl FnMut() -> Result<()>,
    search: impl FnOnce(&[u8], &str) -> Result<CoreBuffer>,
) -> Result<PreparedReply> {
    let (directory, pattern) = require_file_search_input(input)?;
    revalidate()?;
    let outcome = search(directory, pattern);
    // Revalidate the signed File source and current Host before an original
    // physical directory outcome is converted into a File reply.
    revalidate()?;
    let wire = match outcome {
        Ok(wire) => {
            if wire.as_bytes().len() > FILE_SEARCH_REPLY_LIMIT {
                return Err(SavedOrchestrationStepError::Capacity.into());
            }
            wire
        }
        Err(error) => {
            if let Some(failure) = error.downcast_ref::<OriginalFileSearchFailure>() {
                return encode_original_file_search_failure(failure, directory, budget);
            }
            return Err(error);
        }
    };
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn encode_original_file_search_failure(
    failure: &OriginalFileSearchFailure,
    directory: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let mut frame = [0_u8; 9];
    let length = match failure {
        OriginalFileSearchFailure::Io { component, errno } => {
            let errno = (*errno)
                .filter(|errno| *errno > 0)
                .and_then(|errno| u32::try_from(errno).ok())
                .context("original File search I/O failure has no positive raw errno")?;
            let component = match component {
                Some(component) => {
                    ensure!(
                        *component < directory.split(|byte| *byte == b'/').count(),
                        "original File search component index is outside the canonical directory"
                    );
                    let component = u32::try_from(*component)
                        .context("original File search component index is not representable")?;
                    ensure!(
                        component != u32::MAX,
                        "original File search component index conflicts with the none sentinel"
                    );
                    component
                }
                None => u32::MAX,
            };
            frame[0] = 1;
            frame[1..5].copy_from_slice(&errno.to_be_bytes());
            frame[5..9].copy_from_slice(&component.to_be_bytes());
            9
        }
        OriginalFileSearchFailure::NonDirectory => {
            frame[0] = 2;
            1
        }
    };
    let wire = CoreBuffer::copy_from(&frame[..length], budget)
        .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn encode_original_file_read_failure(
    failure: &OriginalFileReadFailure,
    path: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let mut frame = [0_u8; 9];
    let length = match failure {
        OriginalFileReadFailure::Io { component, errno } => {
            let errno = (*errno)
                .filter(|errno| *errno > 0)
                .and_then(|errno| u32::try_from(errno).ok())
                .context("original File read I/O failure has no positive raw errno")?;
            let component = match component {
                Some(component) => {
                    ensure!(
                        *component < path.split(|byte| *byte == b'/').count(),
                        "original File read component index is outside the canonical path"
                    );
                    let component = u32::try_from(*component)
                        .context("original File read component index is not representable")?;
                    ensure!(
                        component != u32::MAX,
                        "original File read component index conflicts with the none sentinel"
                    );
                    component
                }
                None => u32::MAX,
            };
            frame[0] = 1;
            frame[1..5].copy_from_slice(&errno.to_be_bytes());
            frame[5..9].copy_from_slice(&component.to_be_bytes());
            9
        }
        OriginalFileReadFailure::NonRegularFile => {
            frame[0] = 2;
            1
        }
        OriginalFileReadFailure::ReadBudgetExceeded => {
            frame[0] = 3;
            1
        }
    };
    let wire = CoreBuffer::copy_from(&frame[..length], budget)
        .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn require_media_file_path(input: &[u8]) -> Result<&str> {
    MediaInspectPhase::ReadDocumentFile.check_input_size(input.len())?;
    let relative = std::str::from_utf8(input).map_err(|_| SavedOrchestrationStepError::Invalid)?;
    if relative.contains(['\0', '\\'])
        || relative
            .split('/')
            .any(|component| matches!(component, "" | "." | ".."))
    {
        return Err(SavedOrchestrationStepError::Invalid.into());
    }
    Ok(relative)
}

fn run_media_document_file_read(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    mut revalidate: impl FnMut() -> Result<()>,
    read: impl FnOnce(&str) -> Result<OriginalMediaFileRead>,
) -> Result<PreparedReply> {
    let relative = require_media_file_path(input)?;
    revalidate()?;
    let outcome = read(relative);
    revalidate()?;
    let read = outcome?;
    if read.size > MEDIA_DOCUMENT_FILE_READ_LIMIT as u64
        || read.bytes.len() > MEDIA_DOCUMENT_FILE_READ_LIMIT
    {
        return Err(SavedOrchestrationStepError::Capacity.into());
    }
    // CoreBuffer is immutable. Fund exactly one framed copy; neither the raw
    // bytes nor the binary frame pass through UTF-8, JSON or Base64 conversion.
    let wire = CoreBuffer::write_exact(8 + read.bytes.len(), budget, |bytes| {
        bytes[..8].copy_from_slice(&read.size.to_be_bytes());
        bytes[8..].copy_from_slice(read.bytes.as_bytes());
        Ok(())
    })
    .map_err(|_| SavedOrchestrationStepError::Capacity)?;
    Ok(PreparedReply {
        wire,
        document: None,
        projected_local_chat: false,
    })
}

fn run_media_file_stat(
    input: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    mut revalidate: impl FnMut() -> Result<()>,
    stat: impl FnOnce(&str) -> Result<OriginalMediaFileStat>,
) -> Result<PreparedReply> {
    let relative = require_media_file_path(input)?;
    revalidate()?;
    let outcome = stat(relative);
    revalidate()?;
    let stat = outcome?;
    ensure!(stat.kind <= 2, "native Media stat returned an invalid kind");
    // Preserve the descriptor's full integers in one fixed immutable binary
    // frame, including negative or greater-than-u64 nanosecond timestamps.
    let wire = CoreBuffer::write_exact(MEDIA_FILE_STAT_REPLY_LIMIT, budget, |bytes| {
        bytes[0] = stat.kind;
        bytes[1..9].copy_from_slice(&stat.size.to_be_bytes());
        bytes[9..25].copy_from_slice(&stat.modified_ns.to_be_bytes());
        Ok(())
    })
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
            ));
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

fn decode_conversation_presentation(
    output: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<PreparedReply> {
    let presentation = output.get_key("presentation");
    let mut reply = decode_conversation_read_reply(output, budget)?;
    let Some(presentation) = presentation else {
        return Ok(reply);
    };
    let dto = presentation
        .as_str()
        .context("native Conversation presentation returned non-string data")?;
    let prefix = b"{\"owner\":";
    let separator = b",\"presentation\":";
    if prefix.len() + reply.wire.len() + separator.len() + dto.len() + 1
        <= CONVERSATION_READ_REPLY_LIMIT
    {
        // Both objects stay opaque to the Core DATA codec, preserving the
        // owner result (including Python-width integers) for Broker audit.
        let mut wire = CoreBuffer::builder(budget, CONVERSATION_READ_REPLY_LIMIT);
        wire.append(prefix)?;
        wire.append(reply.wire.as_bytes())?;
        wire.append(separator)?;
        wire.append(dto.as_bytes())?;
        wire.append(b"}")?;
        reply.wire = wire.finish()?;
    }
    Ok(reply)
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
    fn conversation_title_job_requires_independent_proof_funding_and_final_publication() {
        let identity = crate::host_contract::ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let proof = VerifiedRegistryLaunch::test_conversation_title_update_proof(
            identity.clone(),
            "catalog",
        );
        let others = [
            VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_remote_provider_publication_proof(
                identity.clone(),
                "catalog",
            ),
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_model_access_effect_validation_proof(
                identity.clone(),
                "catalog",
            ),
            VerifiedRegistryLaunch::test_provider_snapshot_proof(
                identity,
                "catalog",
                OriginalProviderSnapshotRole::ModelAccessRead,
            ),
        ];
        let request = |input_bytes| NativeRegistryRequest::ConversationTitleUpdate {
            input_bytes,
            receive_input: Box::new(|_| panic!("body cannot arrive before admission funding")),
        };
        for bytes in [1, conversation_title::INPUT_LIMIT] {
            let operation = request(bytes);
            assert!(operation.has_launch_proof(&proof));
            for other in &others {
                assert!(!operation.has_launch_proof(other));
            }
            assert!(operation.uses_funded_input());
            assert!(operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), bytes);
            assert_eq!(operation.auxiliary_input_capacity().unwrap(), 0);
            assert_eq!(operation.envelope_capacity().unwrap(), bytes);
        }
        for bytes in [0, conversation_title::INPUT_LIMIT + 1] {
            assert!(request(bytes).input_capacity().is_err());
        }
        // A later generic publication limit cannot claim pre-clock fallback.
        assert!(
            !NativeRegistryRequest::conversation_title_needs_original_owner(
                &NativeArtifactError::ProviderRegistryLimitBeforePublish.into()
            )
        );
    }

    #[test]
    fn remote_provider_publication_job_requires_post_ack_scope_funding_and_publication() {
        let identity = crate::host_contract::ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let proof = VerifiedRegistryLaunch::test_remote_provider_publication_proof(
            identity.clone(),
            "catalog",
        );
        let others = [
            VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_model_access_effect_validation_proof(
                identity.clone(),
                "catalog",
            ),
            VerifiedRegistryLaunch::test_provider_snapshot_proof(
                identity,
                "catalog",
                OriginalProviderSnapshotRole::ModelAccessRead,
            ),
        ];
        let request = |input_bytes| NativeRegistryRequest::ProviderRemotePublication {
            input_bytes,
            receive_input: Box::new(|_| panic!("body cannot arrive before admission funding")),
        };
        for bytes in [1, remote_publication::INPUT_LIMIT] {
            let operation = request(bytes);
            assert!(operation.has_launch_proof(&proof));
            for other in &others {
                assert!(!operation.has_launch_proof(other));
            }
            assert!(operation.uses_funded_input());
            assert!(operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), bytes);
            assert_eq!(operation.auxiliary_input_capacity().unwrap(), 0);
            assert_eq!(operation.envelope_capacity().unwrap(), bytes);
        }
        for bytes in [0, remote_publication::INPUT_LIMIT + 1] {
            assert!(request(bytes).input_capacity().is_err());
        }
        // A later generic publication limit cannot claim pre-clock fallback.
        assert!(
            !NativeRegistryRequest::remote_publication_needs_original_owner(
                &NativeArtifactError::ProviderRegistryLimitBeforePublish.into()
            )
        );
    }

    #[test]
    fn model_access_effect_job_requires_the_coordinator_and_only_funds_validation() {
        use crate::host_contract::ExecutionProfileIdentity;
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unrelated = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let public_prepare =
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity.clone(), "catalog");
        let effect = VerifiedRegistryLaunch::test_model_access_effect_validation_proof(
            identity.clone(),
            "catalog",
        );
        let legacy_model_reads = [
            OriginalProviderSnapshotRole::ModelAccessRead,
            OriginalProviderSnapshotRole::ModelAccessCatalog,
        ]
        .map(|role| {
            VerifiedRegistryLaunch::test_provider_snapshot_proof(identity.clone(), "catalog", role)
        });
        let request = |input_bytes| NativeRegistryRequest::ModelAccessEffectValidation {
            input_bytes,
            receive_input: Box::new(|_| panic!("validation cannot read before admission funding")),
        };
        for input_bytes in [1, model_access_effect::INPUT_LIMIT] {
            let operation = request(input_bytes);
            assert!(!operation.has_launch_proof(&unrelated));
            assert!(!operation.has_launch_proof(&public_prepare));
            for read in &legacy_model_reads {
                assert!(!operation.has_launch_proof(read));
            }
            assert!(operation.has_launch_proof(&effect));
            assert!(operation.uses_funded_input());
            assert!(!operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), input_bytes);
            assert_eq!(operation.auxiliary_input_capacity().unwrap(), 0);
            assert_eq!(operation.envelope_capacity().unwrap(), input_bytes);
        }
        for input_bytes in [0, model_access_effect::INPUT_LIMIT + 1] {
            assert!(request(input_bytes).input_capacity().is_err());
        }
    }

    #[test]
    fn public_provider_prepare_job_requires_exact_lineage_funding_and_no_write_permit() {
        use crate::host_contract::ExecutionProfileIdentity;
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let old = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let public =
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::ProviderPublicPrepare {
            input_bytes,
            receive_input: Box::new(|_| panic!("input cannot be received during admission")),
        };
        for input_bytes in [1, public_prepare::INPUT_LIMIT] {
            let operation = request(input_bytes);
            assert!(!operation.has_launch_proof(&old));
            assert!(operation.has_launch_proof(&public));
            assert!(operation.uses_funded_input());
            assert!(!operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), input_bytes);
            assert_eq!(operation.auxiliary_input_capacity().unwrap(), 0);
            assert_eq!(operation.envelope_capacity().unwrap(), input_bytes);
        }
        for input_bytes in [0, public_prepare::INPUT_LIMIT + 1] {
            assert!(request(input_bytes).input_capacity().is_err());
        }
    }

    #[test]
    fn ui_model_state_operations_require_their_exact_signed_route_and_bound_inputs() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unrelated = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let read_only = VerifiedRegistryLaunch::test_ui_model_state_proof(
            identity.clone(),
            "catalog",
            true,
            false,
            false,
        );
        let write_only = VerifiedRegistryLaunch::test_ui_model_state_proof(
            identity.clone(),
            "catalog",
            false,
            true,
            false,
        );
        let with_catalog = VerifiedRegistryLaunch::test_ui_model_state_proof(
            identity,
            "catalog",
            true,
            true,
            true,
        );
        let read = || NativeRegistryRequest::UiModelState {
            request: None,
            strategy_catalog: None,
        };
        let write = |strategy_catalog| NativeRegistryRequest::UiModelState {
            request: Some(br#"{"profile_id":"profile"}"#.to_vec()),
            strategy_catalog,
        };

        assert!(!read_only.permits_ui_model_state());
        assert!(!write_only.permits_ui_model_state());
        assert!(with_catalog.permits_ui_model_state());
        assert!(read().has_launch_proof(&read_only));
        assert!(!read().has_launch_proof(&write_only));
        assert!(!read().has_launch_proof(&unrelated));
        assert!(!read().requires_publication_permit());
        assert_eq!(read().input_capacity().unwrap(), 0);

        let direct_payload = br#"{"profile_id":"profile"}"#.to_vec();
        let direct_capacity = direct_payload.capacity();
        let direct_write = NativeRegistryRequest::UiModelState {
            request: Some(direct_payload),
            strategy_catalog: None,
        };
        assert!(direct_write.has_launch_proof(&write_only));
        assert!(direct_write.requires_publication_permit());
        assert!(!direct_write.uses_funded_input());
        assert_eq!(
            direct_write.input_capacity().unwrap(),
            direct_capacity
        );

        let catalog_payload = br#"{"profile_id":"profile"}"#.to_vec();
        let catalog = br#"{"strategies":[{"strategy_reference":"x"}]}"#.to_vec();
        let expected_envelope = catalog_payload.capacity() + catalog.capacity();
        let catalog_write = NativeRegistryRequest::UiModelState {
            request: Some(catalog_payload),
            strategy_catalog: Some(catalog),
        };
        assert!(!catalog_write.has_launch_proof(&write_only));
        assert!(catalog_write.has_launch_proof(&with_catalog));
        assert_eq!(catalog_write.envelope_capacity().unwrap(), expected_envelope);

        let invalid_read = NativeRegistryRequest::UiModelState {
            request: None,
            strategy_catalog: Some(b"{}".to_vec()),
        };
        assert!(!invalid_read.has_launch_proof(&with_catalog));
        assert!(invalid_read.input_capacity().is_err());
        assert!(write(Some(vec![0; UI_MODEL_STATE_INPUT_LIMIT + 1]))
            .input_capacity()
            .is_err());
    }

    #[test]
    fn ui_preferences_requires_its_own_proof_permit_and_bounded_input() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unrelated = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let model = VerifiedRegistryLaunch::test_ui_model_state_proof(
            identity.clone(),
            "catalog",
            true,
            true,
            true,
        );
        let preferences = VerifiedRegistryLaunch::test_ui_preferences_proof(identity, "catalog");
        let request = |request| NativeRegistryRequest::UiPreferences { request };
        let valid = request(vec![b' '; UI_PREFERENCES_INPUT_LIMIT]);
        assert!(valid.has_launch_proof(&preferences));
        assert!(!valid.has_launch_proof(&model));
        assert!(!valid.has_launch_proof(&unrelated));
        let model_write = NativeRegistryRequest::UiModelState {
            request: Some(b"{}".to_vec()),
            strategy_catalog: None,
        };
        assert!(!model_write.has_launch_proof(&preferences));
        assert!(valid.requires_publication_permit());
        assert!(!valid.uses_funded_input());
        assert_eq!(
            valid.envelope_capacity().unwrap(),
            UI_PREFERENCES_INPUT_LIMIT
        );
        assert!(request(Vec::new()).input_capacity().is_err());
        let mut overallocated = Vec::with_capacity(UI_PREFERENCES_INPUT_LIMIT + 1);
        overallocated.push(b'{');
        assert!(request(overallocated).input_capacity().is_err());
    }

    #[test]
    fn ui_settings_view_funds_each_signed_read_without_a_publication_permit() {
        use crate::host_contract::ExecutionProfileIdentity;
        use OriginalUiSettingsViewRole::{FullCatalog, ReviewerSettings, Settings};

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unrelated =
            VerifiedRegistryLaunch::test_ui_preferences_proof(identity.clone(), "catalog");
        let request = |role, input_bytes| NativeRegistryRequest::UiSettingsView {
            role,
            input_bytes,
            receive_input: Box::new(|_| unreachable!()),
        };
        let roles = [Settings, FullCatalog, ReviewerSettings];
        for role in roles {
            let proof = VerifiedRegistryLaunch::test_ui_settings_view_proof(
                identity.clone(),
                "catalog",
                role == Settings,
                role == FullCatalog,
                role == ReviewerSettings,
            );
            let valid = request(role, UI_SETTINGS_VIEW_INPUT_LIMIT);
            assert!(valid.has_launch_proof(&proof));
            assert!(!valid.has_launch_proof(&unrelated));
            assert!(valid.uses_funded_input());
            assert!(!valid.requires_publication_permit());
            assert_eq!(
                valid.envelope_capacity().unwrap(),
                UI_SETTINGS_VIEW_INPUT_LIMIT,
            );
            for invalid in [0, UI_SETTINGS_VIEW_INPUT_LIMIT + 1] {
                assert!(request(role, invalid).envelope_capacity().is_err());
            }
            for other in roles.into_iter().filter(|other| *other != role) {
                assert!(!request(other, 1).has_launch_proof(&proof));
            }
        }
    }

    #[test]
    fn job_dispatch_status_jobs_require_the_dedicated_source_and_funded_input() {
        use crate::host_contract::ExecutionProfileIdentity;
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let dedicated =
            VerifiedRegistryLaunch::test_job_dispatch_status_proof(identity.clone(), "catalog");
        let calendar = VerifiedRegistryLaunch::test_turn_start_proof_for(
            identity,
            "catalog",
            SavedTurnStartCaller::Calendar,
        );
        for operation in [
            JobDispatchStatusOperation::Read,
            JobDispatchStatusOperation::Settle,
        ] {
            let request = |input_bytes| NativeRegistryRequest::JobDispatchStatus {
                operation,
                input_bytes,
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            let valid = request(JOB_DISPATCH_STATUS_INPUT_LIMIT);
            assert!(valid.has_launch_proof(&dedicated));
            assert!(!valid.has_launch_proof(&calendar));
            assert!(valid.uses_funded_input());
            assert_eq!(
                valid.input_capacity().unwrap(),
                JOB_DISPATCH_STATUS_INPUT_LIMIT
            );
            assert_eq!(
                valid.requires_publication_permit(),
                operation == JobDispatchStatusOperation::Settle
            );
            for invalid in [0, JOB_DISPATCH_STATUS_INPUT_LIMIT + 1] {
                assert!(request(invalid).input_capacity().is_err());
            }
        }
    }

    #[test]
    fn job_dispatch_status_input_is_canonical_exact_and_bounded() {
        use JobDispatchStatusOperation::{Read, Settle};
        assert!(matches!(
            parse_job_dispatch_status_input(Read, br#"{"key":"a:._-0"}"#).unwrap(),
            JobDispatchStatusInput::Read(request) if request.key == "a:._-0"
        ));
        for invalid in [
            br#"{}"#.as_slice(),
            br#"{"key":""}"#,
            br#"{"key":"-a"}"#,
            br#"{"key":"../a"}"#,
            r#"{"key":"猫"}"#.as_bytes(),
            br#"{"key": "a"}"#,
            br#"{"key":"a","extra":null}"#,
            br#"{"key":"a","key":"a"}"#,
            br#"{"key":"\u0061"}"#,
            br#"["a"]"#,
        ] {
            assert!(parse_job_dispatch_status_input(Read, invalid).is_err());
        }
        let long_key = format!(r#"{{"key":"{}"}}"#, "a".repeat(257));
        assert!(parse_job_dispatch_status_input(Read, long_key.as_bytes()).is_err());
        let valid = r#"{"key":"a","observed":"e30=","result":"e30=","status":"completed"}"#;
        assert!(matches!(
            parse_job_dispatch_status_input(Settle, valid.as_bytes()).unwrap(),
            JobDispatchStatusInput::Settle(request) if request.status == "completed"
        ));
        for invalid in [
            valid.replace("completed", "dispatch"),
            valid.replace("e30=", "e31="),
            valid.replace("e30=", "e30"),
            valid.replace(r#""observed":"e30=","#, ""),
            valid.replace(r#""result":"e30=","#, r#""result":"e30=","result":"e30=","#),
            valid.replace(
                r#""key":"a","observed":"e30=""#,
                r#""observed":"e30=","key":"a""#,
            ),
            valid.replace(
                r#""status":"completed""#,
                r#""status":"completed","caller":"calendar-status""#,
            ),
        ] {
            assert!(
                parse_job_dispatch_status_input(Settle, invalid.as_bytes()).is_err(),
                "{invalid}"
            );
        }
        for (field, maximum) in [
            ("observed", JOB_DISPATCH_STATUS_ROW_LIMIT),
            ("result", JOB_DISPATCH_STATUS_RESULT_LIMIT),
        ] {
            let encoded = BASE64.encode(vec![b'a'; maximum + 1]);
            let oversized = valid.replace(
                &format!(r#""{field}":"e30=""#),
                &format!(r#""{field}":"{encoded}""#),
            );
            assert!(parse_job_dispatch_status_input(Settle, oversized.as_bytes()).is_err());
        }
    }

    #[test]
    fn job_dispatch_status_codecs_keep_opaque_bytes_and_release_funding() {
        use std::sync::atomic::AtomicU64;
        struct CountingBudget(AtomicU64);
        impl AllocationBudget for CountingBudget {
            fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
                self.0.fetch_add(request.bytes, Ordering::SeqCst);
                Ok(())
            }
            fn release(&self, bytes: u64) {
                self.0.fetch_sub(bytes, Ordering::SeqCst);
            }
        }
        struct DenyBudget;
        impl AllocationBudget for DenyBudget {
            fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
                Err(AllocationError::Limit)
            }
            fn release(&self, _: u64) {}
        }
        let counted = Arc::new(CountingBudget(AtomicU64::new(0)));
        let budget: Arc<dyn AllocationBudget> = counted.clone();
        {
            let opaque = br#"{"value":NaN,"huge":123456789012345678901234567890}"#;
            let row = OriginalJobDispatchStatusRead::Observed(
                CoreBuffer::copy_from(opaque, &budget).unwrap(),
            );
            let wire = encode_job_dispatch_status_reply(&row, &budget).unwrap();
            let reply: serde_json::Value = serde_json::from_slice(wire.as_bytes()).unwrap();
            let decoded = decode_job_dispatch_bytes(
                reply["row"].as_str().unwrap(),
                JOB_DISPATCH_STATUS_ROW_LIMIT,
                &budget,
            )
            .unwrap();
            assert_eq!(decoded.as_bytes(), opaque);
            assert!(
                counted.0.load(Ordering::SeqCst)
                    >= (opaque.len() + wire.len() + decoded.len()) as u64
            );
            let missing = OriginalJobDispatchStatusRead::Observed(
                CoreBuffer::copy_from(b"null", &budget).unwrap(),
            );
            assert_eq!(
                encode_job_dispatch_status_reply(&missing, &budget)
                    .unwrap()
                    .as_bytes(),
                br#"{"row":null}"#
            );
            for payload in [opaque.as_slice(), b"null"] {
                let final_result = OriginalJobDispatchStatusRead::Final(
                    CoreBuffer::copy_from(payload, &budget).unwrap(),
                );
                let wire = encode_job_dispatch_status_reply(&final_result, &budget).unwrap();
                assert_eq!(
                    wire.as_bytes(),
                    format!(r#"{{"final":"{}"}}"#, BASE64.encode(payload)).as_bytes()
                );
                let reply: serde_json::Value = serde_json::from_slice(wire.as_bytes()).unwrap();
                let decoded = decode_job_dispatch_bytes(
                    reply["final"].as_str().unwrap(),
                    JOB_DISPATCH_STATUS_ROW_LIMIT,
                    &budget,
                )
                .unwrap();
                assert_eq!(decoded.as_bytes(), payload);
            }
            for length in [
                JOB_DISPATCH_STATUS_ROW_LIMIT,
                JOB_DISPATCH_STATUS_ROW_LIMIT + 1,
            ] {
                for reply in [
                    OriginalJobDispatchStatusRead::Observed(
                        CoreBuffer::copy_from(&vec![b'a'; length], &budget).unwrap(),
                    ),
                    OriginalJobDispatchStatusRead::Final(
                        CoreBuffer::copy_from(&vec![b'a'; length], &budget).unwrap(),
                    ),
                ] {
                    let encoded = encode_job_dispatch_status_reply(&reply, &budget);
                    if length == JOB_DISPATCH_STATUS_ROW_LIMIT {
                        assert!(encoded.unwrap().len() <= JOB_DISPATCH_STATUS_REPLY_LIMIT);
                    } else {
                        assert!(matches!(
                            encoded
                                .unwrap_err()
                                .downcast_ref::<OriginalJobDispatchLedgerError>(),
                            Some(OriginalJobDispatchLedgerError::LegacyCodec)
                        ));
                    }
                }
            }
            let empty_final =
                OriginalJobDispatchStatusRead::Final(CoreBuffer::copy_from(b"", &budget).unwrap());
            assert!(matches!(
                encode_job_dispatch_status_reply(&empty_final, &budget)
                    .unwrap_err()
                    .downcast_ref::<OriginalJobDispatchLedgerError>(),
                Some(OriginalJobDispatchLedgerError::LegacyCodec)
            ));
            for (encoded, expected) in [
                ("", Some(0)),
                ("Zg==", Some(1)),
                ("Zm8=", Some(2)),
                ("Zm9v", Some(3)),
                ("Zh==", None),
                ("Zm9=", None),
                ("Zg", None),
                ("Zg==\n", None),
                ("_w==", None),
                ("====", None),
            ] {
                assert_eq!(job_dispatch_base64_length(encoded, 3), expected);
            }
            let deny: Arc<dyn AllocationBudget> = Arc::new(DenyBudget);
            assert!(matches!(
                decode_job_dispatch_bytes("e30=", 2, &deny)
                    .unwrap_err()
                    .downcast_ref::<OriginalJobDispatchLedgerError>(),
                Some(OriginalJobDispatchLedgerError::Capacity)
            ));
            assert!(matches!(
                encode_job_dispatch_status_reply(&row, &deny)
                    .unwrap_err()
                    .downcast_ref::<OriginalJobDispatchLedgerError>(),
                Some(OriginalJobDispatchLedgerError::Capacity)
            ));
            let final_result = OriginalJobDispatchStatusRead::Final(
                CoreBuffer::copy_from(opaque, &budget).unwrap(),
            );
            assert!(matches!(
                encode_job_dispatch_status_reply(&final_result, &deny)
                    .unwrap_err()
                    .downcast_ref::<OriginalJobDispatchLedgerError>(),
                Some(OriginalJobDispatchLedgerError::Capacity)
            ));
        }
        assert_eq!(counted.0.load(Ordering::SeqCst), 0);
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
    fn shell_policy_job_requires_its_own_proof_before_funding() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_conversation_complete_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_shell_policy_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::ShellPolicy {
            input_bytes,
            receive_input: Box::new(|_| panic!("admission cannot read the body")),
        };
        let valid = request(SHELL_POLICY_FRAME_LIMIT);
        assert!(!valid.has_launch_proof(&other));
        assert!(valid.has_launch_proof(&proof));
        assert!(valid.uses_funded_input());
        assert!(!valid.requires_publication_permit());
        assert_eq!(valid.input_capacity().unwrap(), SHELL_POLICY_FRAME_LIMIT);
        let error = request(SHELL_POLICY_FRAME_LIMIT + 1)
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
    fn mcp_gateway_funds_only_its_two_admitted_read_only_phases() {
        use crate::host_contract::ExecutionProfileIdentity;
        use McpGatewayPhase::{PrepareCall, ProjectResult};

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_mcp_gateway_proof(identity, "catalog");
        for (phase, operation, capacity) in [
            (PrepareCall, "prepare-call", 64 * 1024),
            (ProjectResult, "project-result", 512 * 1024),
        ] {
            let request = |input_bytes| NativeRegistryRequest::McpGateway {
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
    fn media_inspect_funds_only_its_verified_phases_and_pins_native_file_reads() {
        use crate::host_contract::ExecutionProfileIdentity;
        use MediaInspectPhase::{
            PrepareInspection, ProjectResult, ReadDocumentFile, StatMediaFile,
        };

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other = VerifiedRegistryLaunch::test_mcp_gateway_proof(identity.clone(), "catalog");
        let legacy =
            VerifiedRegistryLaunch::test_legacy_media_inspect_proof(identity.clone(), "catalog");
        let raw_only =
            VerifiedRegistryLaunch::test_media_file_read_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_media_inspect_proof(identity, "catalog");
        for (phase, operation, input_limit, output_limit) in [
            (
                PrepareInspection,
                "prepare-inspection",
                MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
                MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
            ),
            (
                ProjectResult,
                "project-result",
                MEDIA_INSPECT_PROJECT_INPUT_LIMIT,
                MEDIA_INSPECT_RESULT_LIMIT,
            ),
            (
                ReadDocumentFile,
                "read-document-file",
                MEDIA_DOCUMENT_FILE_PATH_LIMIT,
                MEDIA_DOCUMENT_FILE_REPLY_LIMIT,
            ),
            (
                StatMediaFile,
                "stat-media-file",
                MEDIA_DOCUMENT_FILE_PATH_LIMIT,
                MEDIA_FILE_STAT_REPLY_LIMIT,
            ),
        ] {
            let request = |input_bytes| NativeRegistryRequest::MediaInspect {
                phase,
                input_bytes,
                workspace: MediaWorkspaceInput::fixture(),
                receive_input: Box::new(|_| panic!("admission cannot read the body")),
            };
            assert_eq!(phase.operation(), operation);
            assert_eq!(phase.input_limit(), input_limit);
            assert_eq!(phase.output_limit(), output_limit);
            assert!(!request(input_limit).has_launch_proof(&other));
            assert!(request(input_limit).has_launch_proof(&proof));
            assert_eq!(
                request(input_limit).has_launch_proof(&legacy),
                matches!(phase, PrepareInspection | ProjectResult)
            );
            assert_eq!(
                request(input_limit).has_launch_proof(&raw_only),
                phase != StatMediaFile
            );
            assert!(request(input_limit).uses_funded_input());
            assert!(!request(input_limit).requires_publication_permit());
            assert_eq!(request(input_limit).input_capacity().unwrap(), input_limit);
            for (invalid, expected) in [
                (0, SavedOrchestrationStepError::Invalid),
                (input_limit + 1, SavedOrchestrationStepError::Capacity),
            ] {
                let error = request(invalid).input_capacity().unwrap_err();
                assert_eq!(error.downcast_ref(), Some(&expected));
            }
        }
        assert!(MEDIA_INSPECT_PROJECT_INPUT_LIMIT + MEDIA_INSPECT_RESULT_LIMIT <= 64 * 1024 * 1024);
    }

    #[test]
    fn file_list_funds_only_its_verified_selected_workspace_read() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_list_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::FileList {
            input_bytes,
            recursive: true,
            workspace: MediaWorkspaceInput::fixture(),
            receive_input: Box::new(|_| panic!("admission cannot read the body")),
        };

        for input_bytes in [1, FILE_LIST_INPUT_LIMIT] {
            let operation = request(input_bytes);
            assert!(!operation.has_launch_proof(&other));
            assert!(operation.has_launch_proof(&proof));
            assert!(operation.uses_funded_input());
            assert!(!operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), input_bytes);
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (
                FILE_LIST_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let error = request(input_bytes).input_capacity().unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&expected));
        }

        for path in [
            b"".as_slice(),
            b"/workspace",
            b"workspace/",
            b"./workspace",
            b"../workspace",
            b"workspace//child",
            b"workspace/./child",
            b"workspace/../child",
            b"workspace\0child",
        ] {
            let error = require_file_list_directory(path).unwrap_err();
            assert_eq!(
                error.downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }
        assert_eq!(require_file_list_directory(b".").unwrap(), b".");
        assert_eq!(
            require_file_list_directory(b"nested/\xff-directory").unwrap(),
            b"nested/\xff-directory"
        );
        assert_eq!(
            require_file_list_directory(&vec![b'x'; FILE_LIST_INPUT_LIMIT])
                .unwrap()
                .len(),
            FILE_LIST_INPUT_LIMIT
        );
        let error =
            require_file_list_directory(&vec![b'x'; FILE_LIST_INPUT_LIMIT + 1]).unwrap_err();
        assert_eq!(
            error.downcast_ref(),
            Some(&SavedOrchestrationStepError::Capacity)
        );
    }

    #[test]
    fn file_read_funds_only_its_read_enabled_selected_workspace_effect() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other = VerifiedRegistryLaunch::test_file_list_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_read_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::FileRead {
            input_bytes,
            workspace: MediaWorkspaceInput::fixture(),
            receive_input: Box::new(|_| panic!("admission cannot read the body")),
        };

        for input_bytes in [1, FILE_READ_INPUT_LIMIT] {
            let operation = request(input_bytes);
            assert!(!operation.has_launch_proof(&other));
            assert!(operation.has_launch_proof(&proof));
            assert!(operation.uses_funded_input());
            assert!(!operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), input_bytes);
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (
                FILE_READ_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let error = request(input_bytes).input_capacity().unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&expected));
        }
    }

    #[test]
    fn file_search_funds_only_its_separately_verified_workspace_effect() {
        use crate::host_contract::ExecutionProfileIdentity;

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let file_list = VerifiedRegistryLaunch::test_file_list_proof(identity.clone(), "catalog");
        let file_read = VerifiedRegistryLaunch::test_file_read_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_search_proof(identity, "catalog");
        let request = |input_bytes| NativeRegistryRequest::FileSearch {
            input_bytes,
            workspace: MediaWorkspaceInput::fixture(),
            receive_input: Box::new(|_| panic!("admission cannot read the body")),
        };

        for input_bytes in [6, FILE_SEARCH_INPUT_LIMIT] {
            let operation = request(input_bytes);
            assert!(!operation.has_launch_proof(&file_list));
            assert!(!operation.has_launch_proof(&file_read));
            assert!(operation.has_launch_proof(&proof));
            assert!(operation.uses_funded_input());
            assert!(!operation.requires_publication_permit());
            assert_eq!(operation.input_capacity().unwrap(), input_bytes);
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (5, SavedOrchestrationStepError::Invalid),
            (
                FILE_SEARCH_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let error = request(input_bytes).input_capacity().unwrap_err();
            assert_eq!(error.downcast_ref(), Some(&expected));
        }
    }

    fn encode_file_search_input(directory: &[u8], pattern: &[u8]) -> Vec<u8> {
        let mut input = Vec::with_capacity(4 + directory.len() + pattern.len());
        input.extend_from_slice(&(directory.len() as u32).to_be_bytes());
        input.extend_from_slice(directory);
        input.extend_from_slice(pattern);
        input
    }

    #[test]
    fn file_search_input_preserves_canonical_raw_directory_and_bounds_utf8_pattern() {
        let raw_directory = b"nested/\xff-directory";
        let input = encode_file_search_input(raw_directory, "needle 🎯".as_bytes());
        let (directory, pattern) = require_file_search_input(&input).unwrap();
        assert_eq!(directory, raw_directory);
        assert_eq!(pattern, "needle 🎯");

        for directory in [b".".as_slice(), b"nested\\directory", b"nested/\xff"] {
            let input = encode_file_search_input(directory, b"needle");
            assert_eq!(require_file_search_input(&input).unwrap().0, directory);
        }
        for directory in [
            b"".as_slice(),
            b"/workspace",
            b"workspace/",
            b"./workspace",
            b"../workspace",
            b"workspace//child",
            b"workspace/./child",
            b"workspace/../child",
            b"workspace\0child",
        ] {
            let input = encode_file_search_input(directory, b"needle");
            assert_eq!(
                require_file_search_input(&input)
                    .unwrap_err()
                    .downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }

        let max_directory = vec![b'x'; FILE_SEARCH_PART_LIMIT];
        let max_pattern = "🎯".repeat(FILE_SEARCH_PATTERN_CHAR_LIMIT);
        let max_input = encode_file_search_input(&max_directory, max_pattern.as_bytes());
        assert_eq!(max_input.len(), FILE_SEARCH_INPUT_LIMIT);
        assert_eq!(
            require_file_search_input(&max_input)
                .unwrap()
                .1
                .chars()
                .count(),
            FILE_SEARCH_PATTERN_CHAR_LIMIT
        );
        for (input, expected) in [
            (Vec::new(), SavedOrchestrationStepError::Invalid),
            (
                encode_file_search_input(b".", b""),
                SavedOrchestrationStepError::Invalid,
            ),
            (
                encode_file_search_input(b".", b"\xff"),
                SavedOrchestrationStepError::Invalid,
            ),
            (
                encode_file_search_input(
                    b".",
                    "x".repeat(FILE_SEARCH_PATTERN_CHAR_LIMIT + 1).as_bytes(),
                ),
                SavedOrchestrationStepError::Capacity,
            ),
            (
                encode_file_search_input(b".", &vec![b'x'; FILE_SEARCH_PART_LIMIT + 1]),
                SavedOrchestrationStepError::Capacity,
            ),
            (
                {
                    let mut input = ((FILE_SEARCH_PART_LIMIT + 1) as u32).to_be_bytes().to_vec();
                    input.extend_from_slice(b".");
                    input.extend_from_slice(b"needle");
                    input
                },
                SavedOrchestrationStepError::Capacity,
            ),
            (
                {
                    let mut input = 9_u32.to_be_bytes().to_vec();
                    input.extend_from_slice(b".needle");
                    input
                },
                SavedOrchestrationStepError::Invalid,
            ),
        ] {
            assert_eq!(
                require_file_search_input(&input)
                    .unwrap_err()
                    .downcast_ref(),
                Some(&expected)
            );
        }

        let mut too_short = encode_file_search_input(b".", b"x");
        too_short.pop();
        assert_eq!(
            require_file_search_input(&too_short)
                .unwrap_err()
                .downcast_ref(),
            Some(&SavedOrchestrationStepError::Invalid)
        );
    }

    #[test]
    fn file_search_frames_success_and_typed_physical_directory_outcomes() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let input = encode_file_search_input(b"nested/dir", b"needle");
        let checks = Cell::new(0);
        let result = run_original_file_search(
            &input,
            &budget,
            || {
                checks.set(checks.get() + 1);
                Ok(())
            },
            |directory, pattern| {
                assert_eq!(directory, b"nested/dir");
                assert_eq!(pattern, "needle");
                Ok(CoreBuffer::copy_from(&[0, 0, 0, 0, 0], &budget)?)
            },
        )
        .unwrap();
        assert_eq!(checks.get(), 2);
        assert_eq!(result.wire.as_bytes(), &[0, 0, 0, 0, 0]);
        assert!(result.document.is_none());
        assert!(!result.projected_local_chat);

        let result = run_original_file_search(
            &input,
            &budget,
            || Ok(()),
            |_, _| {
                Err(OriginalFileSearchFailure::Io {
                    component: Some(1),
                    errno: Some(13),
                }
                .into())
            },
        )
        .unwrap();
        assert_eq!(result.wire.as_bytes()[0], 1);
        assert_eq!(&result.wire.as_bytes()[1..5], &13_u32.to_be_bytes());
        assert_eq!(&result.wire.as_bytes()[5..9], &1_u32.to_be_bytes());

        let result = run_original_file_search(
            &input,
            &budget,
            || Ok(()),
            |_, _| {
                Err(OriginalFileSearchFailure::Io {
                    component: None,
                    errno: Some(2),
                }
                .into())
            },
        )
        .unwrap();
        assert_eq!(&result.wire.as_bytes()[5..9], &u32::MAX.to_be_bytes());

        let result = run_original_file_search(
            &input,
            &budget,
            || Ok(()),
            |_, _| Err(OriginalFileSearchFailure::NonDirectory.into()),
        )
        .unwrap();
        assert_eq!(result.wire.as_bytes(), &[2]);

        let checks = Cell::new(0);
        let stale = run_original_file_search(
            &input,
            &budget,
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 2 {
                    anyhow::bail!("source changed")
                }
                Ok(())
            },
            |_, _| Err(OriginalFileSearchFailure::NonDirectory.into()),
        );
        assert!(stale.is_err());
        assert_eq!(checks.get(), 2);
    }

    #[test]
    fn file_read_path_accepts_raw_canonical_posix_bytes_and_is_bounded() {
        for path in [
            b".".as_slice(),
            b"note.txt",
            b"nested/\xff-note",
            b"nested\\note.txt",
        ] {
            assert_eq!(require_file_read_path(path).unwrap(), path);
        }
        for path in [
            b"".as_slice(),
            b"/note.txt",
            b"note.txt/",
            b"..",
            b"./note.txt",
            b"nested/../note.txt",
            b"nested//note.txt",
            b"nested/./note.txt",
            b"note\0.txt",
        ] {
            let error = require_file_read_path(path).unwrap_err();
            assert_eq!(
                error.downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }
        let maximum = vec![b'x'; FILE_READ_INPUT_LIMIT];
        assert_eq!(
            require_file_read_path(&maximum).unwrap().len(),
            FILE_READ_INPUT_LIMIT
        );
        let too_large = vec![b'x'; FILE_READ_INPUT_LIMIT + 1];
        assert_eq!(
            require_file_read_path(&too_large)
                .unwrap_err()
                .downcast_ref(),
            Some(&SavedOrchestrationStepError::Capacity)
        );
    }

    #[test]
    fn file_read_frames_authenticated_success_and_typed_physical_outcomes() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let checks = Cell::new(0);
        let raw_path = b"nested/\xff-file";
        let result = run_original_file_read(
            raw_path,
            &budget,
            || {
                checks.set(checks.get() + 1);
                Ok(())
            },
            |path| {
                assert_eq!(path, raw_path);
                Ok(OriginalMediaFileRead {
                    size: 7,
                    bytes: CoreBuffer::copy_from(b"\xff\0a", &budget)?,
                })
            },
        )
        .unwrap();
        assert_eq!(checks.get(), 2);
        assert_eq!(result.wire.as_bytes()[0], 0);
        assert_eq!(&result.wire.as_bytes()[1..9], &7_u64.to_be_bytes());
        assert_eq!(&result.wire.as_bytes()[9..], b"\xff\0a");
        assert!(result.document.is_none());
        assert!(!result.projected_local_chat);

        for (failure, expected) in [
            (OriginalFileReadFailure::NonRegularFile, vec![2]),
            (OriginalFileReadFailure::ReadBudgetExceeded, vec![3]),
        ] {
            let checks = Cell::new(0);
            let result = run_original_file_read(
                b"note.txt",
                &budget,
                || {
                    checks.set(checks.get() + 1);
                    Ok(())
                },
                |_| Err(failure.into()),
            )
            .unwrap();
            assert_eq!(checks.get(), 2);
            assert_eq!(result.wire.as_bytes(), expected);
        }

        let result = run_original_file_read(
            b"nested/note.txt",
            &budget,
            || Ok(()),
            |_| {
                Err(OriginalFileReadFailure::Io {
                    component: Some(1),
                    errno: Some(13),
                }
                .into())
            },
        )
        .unwrap();
        assert_eq!(result.wire.as_bytes()[0], 1);
        assert_eq!(&result.wire.as_bytes()[1..5], &13_u32.to_be_bytes());
        assert_eq!(&result.wire.as_bytes()[5..9], &1_u32.to_be_bytes());

        let result = run_original_file_read(
            b"note.txt",
            &budget,
            || Ok(()),
            |_| {
                Err(OriginalFileReadFailure::Io {
                    component: None,
                    errno: Some(2),
                }
                .into())
            },
        )
        .unwrap();
        assert_eq!(&result.wire.as_bytes()[5..9], &u32::MAX.to_be_bytes());
    }

    #[test]
    fn file_read_never_frames_invalid_or_stale_physical_outcomes() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for (component, errno) in [
            (Some(0), None),
            (Some(0), Some(0)),
            (Some(usize::MAX), Some(2)),
        ] {
            let checks = Cell::new(0);
            let result = run_original_file_read(
                b"note.txt",
                &budget,
                || {
                    checks.set(checks.get() + 1);
                    Ok(())
                },
                |_| Err(OriginalFileReadFailure::Io { component, errno }.into()),
            );
            assert!(result.is_err());
            assert_eq!(checks.get(), 2);
        }

        let checks = Cell::new(0);
        let result = run_original_file_read(
            b"note.txt",
            &budget,
            || {
                let current = checks.get();
                checks.set(current + 1);
                ensure!(current != 1, "source or live authority changed");
                Ok(())
            },
            |_| Err(OriginalFileReadFailure::NonRegularFile.into()),
        );
        assert!(matches!(result, Err(error)
            if error.to_string() == "source or live authority changed"));
        assert_eq!(checks.get(), 2);

        let called = Cell::new(false);
        assert!(run_original_file_read(
            b"../note.txt",
            &budget,
            || { panic!("invalid paths cannot revalidate") },
            |_| {
                called.set(true);
                Ok(OriginalMediaFileRead {
                    size: 0,
                    bytes: CoreBuffer::copy_from(b"", &budget)?,
                })
            }
        )
        .is_err());
        assert!(!called.get());
    }

    #[test]
    fn media_inspect_raw_reply_preserves_large_integers_and_float_text() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let output = r#"{"modified_ns":1798557845123456789,"ratio":1.5,"safe":true}"#;
        let reply = preserve_opaque_data_reply(output, MEDIA_INSPECT_RESULT_LIMIT, &budget)
            .expect("bounded opaque JSON text");
        assert_eq!(reply.wire.as_bytes(), output.as_bytes());
        assert!(reply.document.is_none());
        assert!(!reply.projected_local_chat);
    }

    #[test]
    fn media_file_path_requires_bounded_canonical_relative_utf8() {
        for input in [
            b"".as_slice(),
            b"\xff",
            b"/note.txt",
            b"note.txt/",
            b".",
            b"..",
            b"./note.txt",
            b"nested/../note.txt",
            b"nested//note.txt",
            b"nested/./note.txt",
            b"note\0.txt",
            b"nested\\note.txt",
        ] {
            let error = require_media_file_path(input).unwrap_err();
            assert_eq!(
                error.downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }
        for path in ["note.txt", "nested/note.txt", "資料/メモ.txt"] {
            assert_eq!(require_media_file_path(path.as_bytes()).unwrap(), path);
        }
        let maximum = vec![b'x'; MEDIA_DOCUMENT_FILE_PATH_LIMIT];
        assert!(require_media_file_path(&maximum).is_ok());
        let too_large = vec![b'x'; MEDIA_DOCUMENT_FILE_PATH_LIMIT + 1];
        assert_eq!(
            require_media_file_path(&too_large)
                .unwrap_err()
                .downcast_ref(),
            Some(&SavedOrchestrationStepError::Capacity)
        );
    }

    #[test]
    fn media_file_runner_authenticates_around_one_binary_read_and_keeps_stat_size() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for (size, raw) in [
            (0, b"".as_slice()),
            (3, b"\xff\0a"),
            (MEDIA_DOCUMENT_FILE_READ_LIMIT as u64, b"short"),
        ] {
            let step = Cell::new(0);
            let reply = run_media_document_file_read(
                b"nested/note.txt",
                &budget,
                || {
                    assert!(matches!(step.get(), 0 | 2));
                    step.set(step.get() + 1);
                    Ok(())
                },
                |relative| {
                    assert_eq!(relative, "nested/note.txt");
                    assert_eq!(step.get(), 1);
                    step.set(2);
                    Ok(OriginalMediaFileRead {
                        size,
                        bytes: CoreBuffer::copy_from(raw, &budget)?,
                    })
                },
            )
            .unwrap();
            assert_eq!(step.get(), 3);
            assert_eq!(&reply.wire.as_bytes()[..8], &size.to_be_bytes());
            assert_eq!(&reply.wire.as_bytes()[8..], raw);
            assert!(reply.document.is_none());
            assert!(!reply.projected_local_chat);
        }
    }

    #[test]
    fn media_file_runner_refuses_revocation_invalid_paths_and_read_overflow() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for fail_at in [0, 1] {
            let checks = Cell::new(0);
            let read = Cell::new(false);
            let result = run_media_document_file_read(
                b"note.txt",
                &budget,
                || {
                    let current = checks.replace(checks.get() + 1);
                    ensure!(current != fail_at, "revoked");
                    Ok(())
                },
                |_| {
                    read.set(true);
                    Ok(OriginalMediaFileRead {
                        size: 0,
                        bytes: CoreBuffer::copy_from(b"", &budget)?,
                    })
                },
            );
            assert!(matches!(result, Err(error) if error.to_string() == "revoked"));
            assert_eq!(read.get(), fail_at == 1);
        }
        assert!(run_media_document_file_read(
            b"../note.txt",
            &budget,
            || panic!("invalid paths cannot authenticate or read"),
            |_| panic!("invalid paths cannot read")
        )
        .is_err());
        let checks = Cell::new(0);
        let result = run_media_document_file_read(
            b"note.txt",
            &budget,
            || {
                checks.set(checks.get() + 1);
                Ok(())
            },
            |_| Err(anyhow!("read failed")),
        );
        assert!(matches!(result, Err(error) if error.to_string() == "read failed"));
        assert_eq!(checks.get(), 2);
        for (size, length) in [
            (MEDIA_DOCUMENT_FILE_READ_LIMIT as u64 + 1, 0),
            (0, MEDIA_DOCUMENT_FILE_READ_LIMIT + 1),
        ] {
            let result = run_media_document_file_read(
                b"note.txt",
                &budget,
                || Ok(()),
                |_| {
                    Ok(OriginalMediaFileRead {
                        size,
                        bytes: CoreBuffer::copy_from(&vec![0; length], &budget)?,
                    })
                },
            );
            assert!(matches!(result, Err(error)
                if error.downcast_ref() == Some(&SavedOrchestrationStepError::Capacity)));
        }
    }

    #[test]
    fn media_file_stat_runner_authenticates_one_effect_and_preserves_full_integers() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for (kind, size, modified_ns) in [
            (0, 0, 0),
            (1, u64::MAX, i128::MAX),
            (2, MEDIA_DOCUMENT_FILE_READ_LIMIT as u64 + 1, i128::MIN),
            (1, 9_007_199_254_740_993, -1),
        ] {
            let step = Cell::new(0);
            let reply = run_media_file_stat(
                "資料/メモ.txt".as_bytes(),
                &budget,
                || {
                    assert!(matches!(step.get(), 0 | 2));
                    step.set(step.get() + 1);
                    Ok(())
                },
                |relative| {
                    assert_eq!(relative, "資料/メモ.txt");
                    assert_eq!(step.get(), 1);
                    step.set(2);
                    Ok(OriginalMediaFileStat {
                        kind,
                        size,
                        modified_ns,
                    })
                },
            )
            .unwrap();
            assert_eq!(step.get(), 3);
            let bytes = reply.wire.as_bytes();
            assert_eq!(bytes.len(), 25);
            assert_eq!(bytes[0], kind);
            assert_eq!(&bytes[1..9], &size.to_be_bytes());
            assert_eq!(&bytes[9..25], &modified_ns.to_be_bytes());
            assert!(reply.document.is_none());
            assert!(!reply.projected_local_chat);
        }
    }

    #[test]
    fn media_file_stat_runner_rejects_revocation_invalid_paths_and_invalid_kind() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for fail_at in [0, 1] {
            let checks = Cell::new(0);
            let stat = Cell::new(false);
            let result = run_media_file_stat(
                b"note.txt",
                &budget,
                || {
                    let current = checks.replace(checks.get() + 1);
                    ensure!(current != fail_at, "revoked");
                    Ok(())
                },
                |_| {
                    stat.set(true);
                    Ok(OriginalMediaFileStat {
                        kind: 1,
                        size: 0,
                        modified_ns: 0,
                    })
                },
            );
            assert!(matches!(result, Err(error) if error.to_string() == "revoked"));
            assert_eq!(stat.get(), fail_at == 1);
        }
        for input in [b"../note.txt".as_slice(), b"\xff", b"nested//note.txt"] {
            assert!(run_media_file_stat(
                input,
                &budget,
                || panic!("invalid paths cannot authenticate or stat"),
                |_| panic!("invalid paths cannot stat")
            )
            .is_err());
        }
        let checks = Cell::new(0);
        let result = run_media_file_stat(
            b"note.txt",
            &budget,
            || {
                checks.set(checks.get() + 1);
                Ok(())
            },
            |_| Err(anyhow!("stat failed")),
        );
        assert!(matches!(result, Err(error) if error.to_string() == "stat failed"));
        assert_eq!(checks.get(), 2);
        for kind in [3, u8::MAX] {
            assert!(run_media_file_stat(
                b"note.txt",
                &budget,
                || Ok(()),
                |_| Ok(OriginalMediaFileStat {
                    kind,
                    size: 0,
                    modified_ns: 0,
                }),
            )
            .is_err());
        }
    }

    #[test]
    fn reviewer_gateway_result_requires_its_exact_role_in_the_body() {
        use OriginalReviewerHealthRole::{Generate, Quote};

        let quote = br#"{"role":"quote-generate","value":{"price":1e-300}}"#;
        let generate = br#"{"role":"generate","request_id":"req","candidate":{},"value":{}}"#;
        assert!(require_reviewer_gateway_result_role(quote, Quote).is_ok());
        assert!(require_reviewer_gateway_result_role(generate, Generate).is_ok());
        assert!(require_reviewer_gateway_result_role(quote, Generate).is_err());
        assert!(require_reviewer_gateway_result_role(generate, Quote).is_err());
        for role in OriginalReviewerHealthRole::ALL {
            for body in [
                br#"{"role":"quote-stream","value":{}}"#.as_slice(),
                br#"{"role":"stream","value":{}}"#,
                br#"{"value":{}}"#,
                br#"{"role":"quote-generate","role":"generate","value":{}}"#,
            ] {
                assert!(require_reviewer_gateway_result_role(body, role).is_err());
            }
        }
    }

    #[test]
    fn mcp_gateway_requires_canonical_bounded_objects_before_entering_wasm() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for input in [
            r#"{"arguments":{"value":42},"connection_id":"mcp_fixture","tool":"ping"}"#,
            r#"{"status":"ok","value":{"is_error":false,"result":"ok"}}"#,
            r#"{"error":{"code":"NOT_FOUND","message":"missing"},"status":"error"}"#,
        ] {
            assert!(require_canonical_registry_input(input.as_bytes(), &budget).is_ok());
        }
        for input in [
            b"null".as_slice(),
            b"[]",
            b" {}",
            br#"{"tool":"ping","connection_id":"mcp_fixture","arguments":{}}"#,
            br#"{"arguments":{"value":1.5},"connection_id":"mcp_fixture","tool":"ping"}"#,
            br#"{"arguments":{"value":9007199254740992},"connection_id":"mcp_fixture","tool":"ping"}"#,
            br#"{"arguments":{},"arguments":{},"connection_id":"mcp_fixture","tool":"ping"}"#,
        ] {
            let error = require_canonical_registry_input(input, &budget).unwrap_err();
            assert_eq!(
                error.downcast_ref(),
                Some(&SavedOrchestrationStepError::Invalid)
            );
        }
    }

    #[test]
    fn conversation_complete_requires_a_canonical_object_before_entering_wasm() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for input in [
            r#"{"messages":[{"content":"猫","role":"user"}],"model":"local"}"#,
            r#"{"status":"ok","value":{"content":"猫","usage":{"total_tokens":2}}}"#,
        ] {
            assert!(require_canonical_registry_input(input.as_bytes(), &budget).is_ok());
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
            let error = require_canonical_registry_input(input, &budget).unwrap_err();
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
    fn conversation_list_presentation_keeps_the_exact_owner_json_and_is_optional() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let owner = r#"{"revision": 123456789012345678901234567890, "conversations": []}"#;
        let presentation =
            r#"{"conversations":[],"total":0,"store_revision":123456789012345678901234567890}"#;
        for (value, expected) in [
            (serde_json::json!({"owner_result": owner}), owner.to_owned()),
            (
                serde_json::json!({"owner_result": owner, "presentation": presentation}),
                format!(r#"{{"owner":{owner},"presentation":{presentation}}}"#),
            ),
        ] {
            let value =
                CoreValue::parse_guest(&serde_json::to_vec(&value).unwrap(), &budget).unwrap();
            let reply = decode_conversation_presentation(value, &budget).unwrap();
            assert_eq!(reply.wire.as_bytes(), expected.as_bytes());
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
            presentation: false,
        };
        let list = NativeRegistryRequest::ConversationList;
        let proof = VerifiedRegistryLaunch::test_conversation_list_proof(
            identity.clone(),
            "catalog:fixture",
        );
        assert!(list.has_launch_proof(&proof));
        assert!(!list.requires_publication_permit());
        assert_eq!(list.input_capacity().unwrap(), 0);
        let presentation = NativeRegistryRequest::ConversationListPresentation;
        assert!(!presentation.has_launch_proof(&proof));
        assert!(!presentation.requires_publication_permit());
        assert_eq!(presentation.input_capacity().unwrap(), 0);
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

//! Private Registry requests and live authorization checks for the managed Host.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{Arc, Mutex, TryLockError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{de, Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use tauri::{AppHandle, Manager};
use tobkiri_core::{Digest, NativeArtifactError};
use tobkiri_harness_native::{
    LegacyLocalChatSourceError, LegacySavedTurnSettlementError, OriginalJobDispatchLedgerError,
    OriginalLocalChatError, OriginalLocalChatPolicyError, OriginalMediaWorkspaceBinding,
    OriginalProviderSnapshotRole, OriginalReviewerHealthRole, OriginalSavedLocalChatRole,
    OriginalScheduledLedgerError, OriginalScheduledLedgerOperation, OriginalUiModelStateCorrupt,
    OriginalUiModelStateRecoveryRejection, OriginalUiModelStateRejected,
    OriginalUiModelStateRequiresLegacy, OriginalUiPreferencesRejected, OriginalUiSettingsViewError,
    OriginalUiSettingsViewRole, OriginalWorkflowSnapshotCaller, OriginalWorkflowSnapshotEntry,
};
use tobkiri_wasm::{
    LegacyLocalChatHttpError, NativeDataIoError, LEGACY_LOCAL_CHAT_REQUEST_LIMIT,
    LEGACY_LOCAL_CHAT_RESPONSE_LIMIT,
};

use crate::{
    defaultspack_manager::{ApplicationProcessManager, ProviderPrepareListener},
    host_contract::ExecutionProfileIdentity,
    native_harness_bootstrap::{
        check_shell_policy_input_size, check_workflow_messages_input_size,
        job_dispatch_base64_length, saved_calculator, start_provider_prepare,
        AiGatewayDataOperation, AiGatewayDataRequiresLegacyCodec, ApplicationPresentationRole,
        ConversationAppendCaller, ConversationCompletePhase, ConversationReadCaller,
        ConversationRegistryRequiresLegacyRead, ConversationWriteRequiresLegacyRead,
        JobDispatchStatusOperation, LinkedConversationReadMode, McpGatewayPhase, MediaInspectPhase,
        ModelAccessProjectionPhase, ModelRegistryRequiresLegacyRead, NativeRegistryRequest,
        OriginalModelResolveRole, OriginalSavedReceiptRole, PendingProviderPrepare,
        ProviderPrepareDeadline, ProviderSnapshotRequiresLegacyRead, RegistryResponse,
        SavedInputCaller, SavedInputMode, SavedLocalChatRequiresLegacyRequest,
        SavedOrchestrationCaller, SavedOrchestrationStepError, SavedTurnStartAction,
        SavedTurnStartCaller, ScheduledSourceLedgerCaller, SettlementCaller,
        TurnSettlementRequiresLegacyCodec, TurnStartRequiresLegacyCodec, VerifiedRegistryLaunch,
        AI_GATEWAY_DATA_LIMIT, APPLICATION_PRESENTATION_INPUT_LIMIT,
        APPLICATION_PRESENTATION_RESULT_LIMIT, CONVERSATION_APPEND_LIMIT,
        CONVERSATION_COMPLETE_RESULT_LIMIT, CONVERSATION_CONFIRMATION_LIMIT,
        CONVERSATION_READ_REPLY_LIMIT, FILE_LIST_INPUT_LIMIT, FILE_LIST_MAX_ROWS,
        FILE_LIST_REPLY_LIMIT, FILE_READ_CONTENT_LIMIT, FILE_READ_INPUT_LIMIT,
        FILE_READ_REPLY_LIMIT, FILE_SEARCH_INPUT_LIMIT, FILE_SEARCH_REPLY_LIMIT,
        JOB_DISPATCH_STATUS_REPLY_LIMIT, MCP_GATEWAY_RESULT_LIMIT, MODEL_RESOLVE_REPLY_LIMIT,
        PROVIDER_SNAPSHOT_REPLY_LIMIT, SAVED_INPUT_FRAME_LIMIT, SAVED_ORCHESTRATION_FRAME_LIMIT,
        SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT, SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT,
        SHELL_POLICY_FRAME_LIMIT, TURN_READ_REPLY_LIMIT, TURN_START_REPLY_LIMIT,
        UI_PREFERENCES_INPUT_LIMIT, UI_SETTINGS_VIEW_INPUT_LIMIT, UI_SETTINGS_VIEW_RESULT_LIMIT,
        WORKFLOW_MESSAGES_FRAME_LIMIT,
    },
    shell_handoff::{process_identity, LauncherProcessIdentity},
};
use saved_calculator::{SavedCalculatorCaller, SavedCalculatorPhase};

const START: u8 = 1;
const CHECK: u8 = 2;
const LIVE: u8 = 3;
const PLAN: u8 = 7;
const FAILURE: u8 = 8;
const CANCEL: u8 = 9;
const INAPPLICABLE: u8 = 10;
const PUBLISH_CHECK: u8 = 11;
const PUBLISH_PERMIT: u8 = 12;
const START_APPEND: u8 = 13;
const BODY_READY: u8 = 14;
const ORCHESTRATION_INPUT: u8 = 15;
const SAVED_LOCAL_CHAT_INPUT: u8 = 16;
const DISPATCH_CHECK: u8 = 17;
const DISPATCH_PERMIT: u8 = 18;
const PROJECTED_LOCAL_CHAT: u8 = 19;
const START_UI_PREFERENCES: u8 = 20;
const JSON_LIMIT: usize = 16 * 1024;
const MODEL_RESULT_LIMIT: usize = 1024 * 1024;
const UI_PREFERENCES_START_LIMIT: usize = UI_PREFERENCES_INPUT_LIMIT + JSON_LIMIT;
const UI_PREFERENCES_RESULT_LIMIT: usize = UI_PREFERENCES_INPUT_LIMIT + 64;
const SAVED_RECEIPT_TURN_ID_MAX_CHARS: usize = 2048;
const TURN_READ_ID_MAX_CHARS: usize = 256;
const MAX_SAFE_JSON_REVISION: u64 = (1 << 53) - 1;
const TURN_SETTLEMENT_RESULT_LIMIT: usize = 1024 * 1024;
const TURN_SETTLEMENT_REFERENCE_LIMIT: usize = 2 * 1024;
const GUIDANCE_STOP_RESULT_LIMIT: usize = 1024;
const FILE_SEARCH_MAX_ROWS: usize = 10_000;
const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const CLEANUP_WAIT: Duration = Duration::from_secs(10);
const MAX_HORIZON: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start<'a> {
    identity: Identity,
    runtime_instance: String,
    security_epoch: u64,
    deadline_ns: u64,
    #[serde(default, deserialize_with = "deserialize_present")]
    request: Option<Request>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    provider_public_prepare: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    model_access_effect_validation: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    provider_remote_publication: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    provider_model_access_publication: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    conversation_title_update: Option<FundedReadOnlyStart>,
    #[serde(borrow, default, deserialize_with = "deserialize_optional_object")]
    apply: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "deserialize_present")]
    model_list: Option<ModelList>,
    #[serde(borrow, default, deserialize_with = "deserialize_present")]
    model_save: Option<ModelSave<'a>>,
    #[serde(borrow, default, deserialize_with = "deserialize_present")]
    ui_model_state: Option<UiModelState<'a>>,
    #[serde(borrow, default, deserialize_with = "deserialize_present_object")]
    ui_preferences: Option<UiPreferences<'a>>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    conversation_get: Option<ConversationGet>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    conversation_list: Option<ConversationList>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    conversation_receipt: Option<ConversationReceipt>,
    #[serde(borrow, default, deserialize_with = "deserialize_present")]
    conversation_confirmation: Option<ConversationConfirmation<'a>>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    model_resolve: Option<ModelResolve>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    turn_read: Option<TurnRead>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    turn_start: Option<TurnStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    saved_input: Option<SavedInputStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    scheduled_source_ledger: Option<ScheduledSourceLedgerStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    job_dispatch_status: Option<JobDispatchStatusStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    saved_calculator: Option<SavedCalculatorStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    turn_settlement: Option<TurnSettlement>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    turn_cancellation: Option<TurnCancellation>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    guidance_stop: Option<GuidanceStop>,
    #[serde(borrow, default, deserialize_with = "deserialize_present")]
    conversation_append: Option<ConversationAppend<'a>>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    saved_orchestration: Option<SavedOrchestrationStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    application_presentation: Option<ApplicationPresentationStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    ui_settings_view: Option<UiSettingsViewStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    conversation_complete: Option<ConversationCompleteStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    mcp_gateway: Option<McpGatewayStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    media_inspect: Option<MediaInspectStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    file_list: Option<FileListStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    file_read: Option<FileReadStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    file_search: Option<FileSearchStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    workflow_messages: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    shell_policy: Option<FundedReadOnlyStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    saved_local_chat: Option<SavedLocalChatStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    ai_route: Option<AiRoutingStart>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    provider_snapshot: Option<ProviderSnapshot>,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    model_access_projection: Option<ModelAccessProjectionStart>,
}

enum RequestStart {
    ConversationTitleUpdate {
        input_bytes: usize,
    },
    ProviderRemotePublication {
        input_bytes: usize,
    },
    ProviderModelAccessPublication {
        input_bytes: usize,
    },
    ModelAccessEffectValidation {
        input_bytes: usize,
    },
    ProviderPublicPrepare {
        input_bytes: usize,
    },
    Inline(NativeRegistryRequest),
    SavedInput(SavedInputStart),
    ScheduledSourceLedger(ScheduledSourceLedgerStart),
    JobDispatchStatus(JobDispatchStatusStart),
    SavedCalculator(SavedCalculatorStart),
    SavedOrchestration {
        caller: SavedOrchestrationCaller,
        input_bytes: usize,
        calendar_source: Option<CalendarSourceBinding>,
    },
    ApplicationPresentation {
        role: ApplicationPresentationRole,
        input_bytes: usize,
    },
    UiSettingsView {
        role: OriginalUiSettingsViewRole,
        input_bytes: usize,
    },
    ConversationComplete {
        phase: ConversationCompletePhase,
        input_bytes: usize,
    },
    McpGateway {
        phase: McpGatewayPhase,
        input_bytes: usize,
    },
    MediaInspect {
        phase: MediaInspectPhase,
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
    },
    FileList {
        input_bytes: usize,
        recursive: bool,
        workspace: MediaWorkspaceInput,
    },
    FileRead {
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
    },
    FileSearch {
        input_bytes: usize,
        workspace: MediaWorkspaceInput,
    },
    WorkflowMessages {
        input_bytes: usize,
    },
    ShellPolicy {
        input_bytes: usize,
    },
    ModelAccessProjection {
        phase: ModelAccessProjectionPhase,
        input_bytes: usize,
    },
    SavedLocalChat(SavedLocalChatStart),
    AiGatewayData {
        operation: AiGatewayDataOperation,
        input_bytes: usize,
    },
}

impl RequestStart {
    fn has_launch_proof(&self, proof: &VerifiedRegistryLaunch) -> bool {
        match self {
            Self::ConversationTitleUpdate { .. } => proof.permits_conversation_title_update(),
            Self::ProviderRemotePublication { .. } => proof.permits_remote_provider_publication(),
            Self::ProviderModelAccessPublication { .. } => proof.permits_model_access_publication(),
            Self::Inline(operation) => operation.has_launch_proof(proof),
            Self::ProviderPublicPrepare { .. } => proof.permits_provider_public_prepare(),
            Self::ModelAccessEffectValidation { .. } => {
                proof.permits_model_access_effect_validation()
            }
            Self::SavedInput(input) => proof.permits_saved_input_for(input.caller),
            Self::ScheduledSourceLedger(start) => {
                proof.permits_scheduled_source_ledger(start.caller.turn_start_caller())
            }
            Self::JobDispatchStatus(_) => proof.permits_job_dispatch_status(),
            Self::SavedCalculator(start) => start.phase.has_launch_proof(start.caller, proof),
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
            Self::UiSettingsView { role, .. } => proof.permits_ui_settings_view(*role),
            Self::ConversationComplete { .. } => proof.permits_conversation_complete(),
            Self::McpGateway { .. } => proof.permits_mcp_gateway(),
            Self::MediaInspect { phase, .. } => phase.has_launch_proof(proof),
            Self::FileList { .. } => proof.permits_file_list(),
            Self::FileRead { .. } => proof.permits_file_read(),
            Self::FileSearch { .. } => proof.permits_file_search(),
            Self::WorkflowMessages { .. } => proof.permits_workflow_messages(),
            Self::ShellPolicy { .. } => proof.permits_shell_policy(),
            Self::ModelAccessProjection { phase, .. } => {
                proof.permits_model_access_projection(phase.role())
            }
            Self::AiGatewayData { operation, .. } => operation.has_launch_proof(proof),
            Self::SavedLocalChat(chat) => proof.permits_saved_local_chat(chat.role),
        }
    }

    fn reject_missing_launch_proof(
        &self,
        stream: &mut UnixStream,
        deadline: Instant,
    ) -> Result<()> {
        let (tag, payload): (u8, &[u8]) = match self {
            Self::ConversationTitleUpdate { .. }
            | Self::ProviderRemotePublication { .. }
            | Self::ProviderModelAccessPublication { .. }
            | Self::ModelAccessEffectValidation { .. }
            | Self::ProviderPublicPrepare { .. }
            | Self::UiSettingsView { .. }
            | Self::ConversationComplete { .. }
            | Self::McpGateway { .. }
            | Self::MediaInspect { .. }
            | Self::FileList { .. }
            | Self::FileRead { .. }
            | Self::FileSearch { .. }
            | Self::WorkflowMessages { .. }
            | Self::ShellPolicy { .. }
            | Self::ModelAccessProjection { .. }
            | Self::SavedOrchestration {
                caller:
                    SavedOrchestrationCaller::Calendar
                    | SavedOrchestrationCaller::CalendarManual
                    | SavedOrchestrationCaller::CalendarStatus,
                ..
            }
            | Self::SavedInput(_)
            | Self::ScheduledSourceLedger(_)
            | Self::JobDispatchStatus(_)
            | Self::SavedCalculator(_)
            | Self::Inline(
                NativeRegistryRequest::UiModelState { .. }
                | NativeRegistryRequest::UiPreferences { .. }
                | NativeRegistryRequest::TurnCancellation { .. }
                | NativeRegistryRequest::GuidanceStop { .. },
            ) => (FAILURE, b"denied"),
            Self::ApplicationPresentation { .. } => (FAILURE, b"unavailable"),
            _ => (INAPPLICABLE, &[]),
        };
        send_frame(stream, tag, payload, deadline)
    }
}

fn operation_needs_active_host(request: &RequestStart) -> bool {
    matches!(
        request,
        RequestStart::ConversationTitleUpdate { .. }
            | RequestStart::ProviderRemotePublication { .. }
            | RequestStart::ProviderModelAccessPublication { .. }
            | RequestStart::ModelAccessEffectValidation { .. }
            | RequestStart::ProviderPublicPrepare { .. }
            | RequestStart::SavedOrchestration { .. }
            | RequestStart::SavedInput(_)
            | RequestStart::ScheduledSourceLedger(_)
            | RequestStart::JobDispatchStatus(_)
            | RequestStart::SavedCalculator(_)
            | RequestStart::ApplicationPresentation { .. }
            | RequestStart::UiSettingsView { .. }
            | RequestStart::ConversationComplete { .. }
            | RequestStart::McpGateway { .. }
            | RequestStart::MediaInspect { .. }
            | RequestStart::FileList { .. }
            | RequestStart::FileRead { .. }
            | RequestStart::FileSearch { .. }
            | RequestStart::WorkflowMessages { .. }
            | RequestStart::ShellPolicy { .. }
            | RequestStart::ModelAccessProjection { .. }
            | RequestStart::AiGatewayData { .. }
            | RequestStart::SavedLocalChat(_)
            | RequestStart::Inline(
                NativeRegistryRequest::ProviderSnapshot { .. }
                    | NativeRegistryRequest::UiModelState { .. }
                    | NativeRegistryRequest::UiPreferences { .. }
                    | NativeRegistryRequest::ConversationList
                    | NativeRegistryRequest::ConversationListPresentation
                    | NativeRegistryRequest::TurnRead { .. }
                    | NativeRegistryRequest::LinkedConversationContext { .. }
                    | NativeRegistryRequest::LinkedConversationRead { .. }
                    | NativeRegistryRequest::TurnStart { .. }
                    | NativeRegistryRequest::TurnSettlement { .. }
                    | NativeRegistryRequest::TurnCancellation { .. }
                    | NativeRegistryRequest::GuidanceStop { .. }
                    | NativeRegistryRequest::ConversationAppend { .. }
                    | NativeRegistryRequest::ConversationConfirmation { .. }
            )
    )
}

enum BodyStart<'a> {
    SavedInput(&'a SavedInputStart),
    ScheduledSourceLedger(&'a ScheduledSourceLedgerStart),
    JobDispatchStatus(&'a JobDispatchStatusStart),
    SavedCalculator(&'a SavedCalculatorStart),
    SavedOrchestration(&'a SavedOrchestrationStart),
    ApplicationPresentation(&'a ApplicationPresentationStart),
    UiSettingsView(&'a UiSettingsViewStart),
    ConversationComplete(&'a ConversationCompleteStart),
    WorkflowMessages(&'a FundedReadOnlyStart),
    ShellPolicy(&'a FundedReadOnlyStart),
    ModelAccessProjection(&'a ModelAccessProjectionStart),
    SavedLocalChat(&'a SavedLocalChatStart),
    AiRouting(&'a AiRoutingStart),
}

impl Start<'_> {
    fn request_start(&self) -> Result<RequestStart> {
        if let Some(validation) = &self.conversation_title_update {
            ensure!(
                self.provider_remote_publication.is_none()
                    && self.provider_model_access_publication.is_none()
                    && self.model_access_effect_validation.is_none()
                    && self.request.is_none()
                    && self.provider_public_prepare.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.turn_start.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.turn_settlement.is_none()
                    && self.turn_cancellation.is_none()
                    && self.guidance_stop.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.file_search.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            NativeRegistryRequest::check_conversation_title_input_size(validation.input_bytes)?;
            return Ok(RequestStart::ConversationTitleUpdate {
                input_bytes: validation.input_bytes,
            });
        }
        if let Some(publication) = self
            .provider_remote_publication
            .as_ref()
            .or(self.provider_model_access_publication.as_ref())
        {
            ensure!(
                (self.provider_remote_publication.is_none()
                    || self.provider_model_access_publication.is_none())
                    && self.conversation_title_update.is_none()
                    && self.model_access_effect_validation.is_none()
                    && self.request.is_none()
                    && self.provider_public_prepare.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.turn_start.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.turn_settlement.is_none()
                    && self.turn_cancellation.is_none()
                    && self.guidance_stop.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.file_search.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            if self.provider_model_access_publication.is_some() {
                NativeRegistryRequest::check_model_access_publication_input_size(
                    publication.input_bytes,
                )?;
                return Ok(RequestStart::ProviderModelAccessPublication {
                    input_bytes: publication.input_bytes,
                });
            }
            NativeRegistryRequest::check_remote_publication_input_size(publication.input_bytes)?;
            return Ok(RequestStart::ProviderRemotePublication {
                input_bytes: publication.input_bytes,
            });
        }
        if let Some(validation) = &self.model_access_effect_validation {
            ensure!(
                self.provider_remote_publication.is_none()
                    && self.conversation_title_update.is_none()
                    && self.request.is_none()
                    && self.provider_public_prepare.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.turn_start.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.turn_settlement.is_none()
                    && self.turn_cancellation.is_none()
                    && self.guidance_stop.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.file_search.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            NativeRegistryRequest::check_model_access_effect_input_size(validation.input_bytes)?;
            return Ok(RequestStart::ModelAccessEffectValidation {
                input_bytes: validation.input_bytes,
            });
        }
        if let Some(public) = &self.provider_public_prepare {
            ensure!(
                self.provider_remote_publication.is_none()
                    && self.conversation_title_update.is_none()
                    && self.model_access_effect_validation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.turn_start.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.turn_settlement.is_none()
                    && self.turn_cancellation.is_none()
                    && self.guidance_stop.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.file_search.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            NativeRegistryRequest::check_public_prepare_input_size(public.input_bytes)?;
            return Ok(RequestStart::ProviderPublicPrepare {
                input_bytes: public.input_bytes,
            });
        }
        if let Some(start) = &self.turn_start {
            if let Some(key) = &start.calendar_source_key {
                ensure!(
                    matches!(
                        start.caller,
                        SavedTurnStartCaller::Calendar
                            | SavedTurnStartCaller::CalendarManual
                            | SavedTurnStartCaller::CalendarStatus
                    ),
                    "Calendar source key requires a Calendar Turn start caller"
                );
                ensure!(
                    valid_scheduled_ledger_identifier(key),
                    "invalid Calendar source key"
                );
            }
        }
        let turn_mutation = match (
            &self.turn_start,
            &self.turn_settlement,
            &self.turn_cancellation,
            &self.guidance_stop,
        ) {
            (None, None, None, None) => None,
            (Some(start), None, None, None) => Some(NativeRegistryRequest::TurnStart {
                caller: start.caller,
                action: start.action,
                turn_id: start.turn_id.clone(),
                conversation_id: start.conversation_id.clone(),
                conversation_revision: start.conversation_revision,
                input_digest: start.input_digest.clone(),
                source_digest: start.source_digest.clone(),
                calendar_source_key: start.calendar_source_key.clone(),
            }),
            (None, Some(settlement), None, None) => {
                ensure!(
                    !matches!(
                        settlement.caller,
                        SettlementCaller::SavedReconcile | SettlementCaller::SideChatReconcile
                    ) || settlement.expected_revision.is_some(),
                    "Turn settlement reconciliation requires an expected revision"
                );
                Some(NativeRegistryRequest::TurnSettlement {
                    caller: settlement.caller,
                    turn_id: settlement.turn_id.clone(),
                    input_digest: settlement.input_digest.clone(),
                    expected_revision: settlement.expected_revision,
                    result_reference: settlement.result_reference.clone(),
                })
            }
            (None, None, Some(cancellation), None) => {
                Some(NativeRegistryRequest::TurnCancellation {
                    turn_id: cancellation.turn_id.clone(),
                    confirm: cancellation.action == TurnCancellationAction::Confirm,
                })
            }
            (None, None, None, Some(guidance_stop)) => Some(NativeRegistryRequest::GuidanceStop {
                turn_id: guidance_stop.turn_id.clone(),
                expected_active_turn_id: guidance_stop.expected_active_turn_id.0.clone(),
            }),
            _ => bail!("native Registry start must name exactly one operation"),
        };
        if let Some(gateway) = &self.mcp_gateway {
            ensure!(
                turn_mutation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.file_search.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            gateway.phase.check_input_size(gateway.input_bytes)?;
            return Ok(RequestStart::McpGateway {
                phase: gateway.phase,
                input_bytes: gateway.input_bytes,
            });
        }
        if let Some(media) = &self.media_inspect {
            ensure!(
                turn_mutation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.file_list.is_none()
                    && self.file_search.is_none()
                    && self.file_read.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            media.phase.check_input_size(media.input_bytes)?;
            media.workspace.validate()?;
            return Ok(RequestStart::MediaInspect {
                phase: media.phase,
                input_bytes: media.input_bytes,
                workspace: media.workspace.clone(),
            });
        }
        if let Some(file_list) = &self.file_list {
            ensure!(
                turn_mutation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_search.is_none()
                    && self.file_read.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            ensure!(
                file_list.input_bytes != 0,
                SavedOrchestrationStepError::Invalid
            );
            ensure!(
                file_list.input_bytes <= FILE_LIST_INPUT_LIMIT,
                SavedOrchestrationStepError::Capacity
            );
            file_list.workspace.validate()?;
            return Ok(RequestStart::FileList {
                input_bytes: file_list.input_bytes,
                recursive: file_list.recursive,
                workspace: file_list.workspace.clone(),
            });
        }
        if let Some(file_read) = &self.file_read {
            ensure!(
                turn_mutation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_search.is_none()
                    && self.file_list.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            ensure!(
                file_read.input_bytes != 0,
                SavedOrchestrationStepError::Invalid
            );
            ensure!(
                file_read.input_bytes <= FILE_READ_INPUT_LIMIT,
                SavedOrchestrationStepError::Capacity
            );
            file_read.workspace.validate()?;
            return Ok(RequestStart::FileRead {
                input_bytes: file_read.input_bytes,
                workspace: file_read.workspace.clone(),
            });
        }
        if let Some(file_search) = &self.file_search {
            ensure!(
                turn_mutation.is_none()
                    && self.request.is_none()
                    && self.apply.is_none()
                    && self.model_list.is_none()
                    && self.model_save.is_none()
                    && self.ui_model_state.is_none()
                    && self.ui_preferences.is_none()
                    && self.conversation_get.is_none()
                    && self.conversation_list.is_none()
                    && self.conversation_receipt.is_none()
                    && self.conversation_confirmation.is_none()
                    && self.model_resolve.is_none()
                    && self.turn_read.is_none()
                    && self.saved_input.is_none()
                    && self.scheduled_source_ledger.is_none()
                    && self.job_dispatch_status.is_none()
                    && self.saved_calculator.is_none()
                    && self.conversation_append.is_none()
                    && self.saved_orchestration.is_none()
                    && self.application_presentation.is_none()
                    && self.ui_settings_view.is_none()
                    && self.conversation_complete.is_none()
                    && self.mcp_gateway.is_none()
                    && self.media_inspect.is_none()
                    && self.file_list.is_none()
                    && self.file_read.is_none()
                    && self.workflow_messages.is_none()
                    && self.shell_policy.is_none()
                    && self.saved_local_chat.is_none()
                    && self.ai_route.is_none()
                    && self.provider_snapshot.is_none()
                    && self.model_access_projection.is_none(),
                "native Registry start must name exactly one operation"
            );
            ensure!(
                file_search.input_bytes >= 6,
                SavedOrchestrationStepError::Invalid
            );
            ensure!(
                file_search.input_bytes <= FILE_SEARCH_INPUT_LIMIT,
                SavedOrchestrationStepError::Capacity
            );
            file_search.workspace.validate()?;
            return Ok(RequestStart::FileSearch {
                input_bytes: file_search.input_bytes,
                workspace: file_search.workspace.clone(),
            });
        }
        let body = match (
            &self.saved_orchestration,
            &self.application_presentation,
            &self.conversation_complete,
            &self.model_access_projection,
            &self.saved_local_chat,
            &self.ai_route,
            &self.saved_input,
            &self.workflow_messages,
            &self.scheduled_source_ledger,
            &self.job_dispatch_status,
            &self.shell_policy,
        ) {
            (None, None, None, None, None, None, None, None, None, None, None) => None,
            (Some(saved), None, None, None, None, None, None, None, None, None, None) => {
                ensure!(
                    saved.calendar_source.is_none()
                        || saved_orchestration_source_caller(saved.caller).is_some(),
                    "Calendar source binding requires a Calendar Saved Orchestration caller"
                );
                Some(BodyStart::SavedOrchestration(saved))
            }
            (None, Some(presentation), None, None, None, None, None, None, None, None, None) => {
                Some(BodyStart::ApplicationPresentation(presentation))
            }
            (None, None, Some(complete), None, None, None, None, None, None, None, None) => {
                Some(BodyStart::ConversationComplete(complete))
            }
            (None, None, None, Some(projection), None, None, None, None, None, None, None) => {
                Some(BodyStart::ModelAccessProjection(projection))
            }
            (None, None, None, None, Some(chat), None, None, None, None, None, None) => {
                Some(BodyStart::SavedLocalChat(chat))
            }
            (None, None, None, None, None, Some(routing), None, None, None, None, None) => {
                Some(BodyStart::AiRouting(routing))
            }
            (None, None, None, None, None, None, Some(input), None, None, None, None) => {
                Some(BodyStart::SavedInput(input))
            }
            (None, None, None, None, None, None, None, Some(messages), None, None, None) => {
                Some(BodyStart::WorkflowMessages(messages))
            }
            (None, None, None, None, None, None, None, None, Some(ledger), None, None) => {
                Some(BodyStart::ScheduledSourceLedger(ledger))
            }
            (None, None, None, None, None, None, None, None, None, Some(status), None) => {
                Some(BodyStart::JobDispatchStatus(status))
            }
            (None, None, None, None, None, None, None, None, None, None, Some(policy)) => {
                Some(BodyStart::ShellPolicy(policy))
            }
            _ => bail!("native Registry start must name exactly one operation"),
        };
        let body = match (body, &self.ui_settings_view, &self.saved_calculator) {
            (None, Some(view), None) => Some(BodyStart::UiSettingsView(view)),
            (None, None, Some(calculator)) => Some(BodyStart::SavedCalculator(calculator)),
            (body, None, None) => body,
            _ => bail!("native Registry start must name exactly one operation"),
        };
        let registry_inline = match (
            &self.model_list,
            &self.provider_snapshot,
            &self.conversation_list,
            &self.ui_model_state,
            &self.ui_preferences,
        ) {
            (Some(_), None, None, None, None) => Some(NativeRegistryRequest::ModelList),
            (None, Some(snapshot), None, None, None) => {
                Some(NativeRegistryRequest::ProviderSnapshot {
                    role: snapshot.role,
                })
            }
            (None, None, Some(list), None, None) => Some(match list.presentation {
                Some(ConversationListPresentationMode::ConversationList) => {
                    NativeRegistryRequest::ConversationListPresentation
                }
                None => NativeRegistryRequest::ConversationList,
            }),
            (None, None, None, Some(state), None) => {
                Some(state.operation(&self.identity.profile_id)?)
            }
            (None, None, None, None, Some(preferences)) => Some(preferences.operation()?),
            (None, None, None, None, None) => None,
            _ => bail!("native Registry start must name exactly one operation"),
        };
        let operation = match (
            &self.request,
            registry_inline,
            &self.model_save,
            &self.conversation_get,
            &self.conversation_receipt,
            &self.conversation_confirmation,
            &self.model_resolve,
            &self.turn_read,
            turn_mutation,
            &self.conversation_append,
            body,
            self.apply,
        ) {
            (Some(request), None, None, None, None, None, None, None, None, None, None, apply) => {
                let request = serde_json::to_vec(request)?;
                ensure!(
                    request.len() <= JSON_LIMIT,
                    "Provider request exceeds its envelope"
                );
                // Preserve the frozen plan's exact JSON for the Core parser.
                let apply = apply.map(|plan| plan.get().as_bytes().to_vec());
                NativeRegistryRequest::Provider { request, apply }
            }
            (None, Some(read), None, None, None, None, None, None, None, None, None, None) => read,
            (None, None, Some(save), None, None, None, None, None, None, None, None, None) => {
                NativeRegistryRequest::ModelSave {
                    request: save.request.get().as_bytes().to_vec(),
                    provider: save.provider.get().as_bytes().to_vec(),
                }
            }
            (None, None, None, Some(get), None, None, None, None, None, None, None, None) => {
                get.operation()?
            }
            (None, None, None, None, Some(receipt), None, None, None, None, None, None, None) => {
                NativeRegistryRequest::ConversationReceipt {
                    caller: receipt.caller,
                    turn_id: receipt.turn_id.clone(),
                }
            }
            (
                None,
                None,
                None,
                None,
                None,
                Some(confirmation),
                None,
                None,
                None,
                None,
                None,
                None,
            ) => confirmation.operation(&self.identity.profile_id)?,
            (None, None, None, None, None, None, Some(resolve), None, None, None, None, None) => {
                NativeRegistryRequest::ModelResolve {
                    role: resolve.role,
                    identifier: resolve.identifier.clone(),
                }
            }
            (None, None, None, None, None, None, None, Some(read), None, None, None, None) => {
                NativeRegistryRequest::TurnRead {
                    caller: read.caller,
                    turn_id: read.turn_id.clone(),
                }
            }
            (None, None, None, None, None, None, None, None, Some(operation), None, None, None) => {
                operation
            }
            (None, None, None, None, None, None, None, None, None, Some(append), None, None) => {
                append.operation()?
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::SavedInput(input)),
                None,
            ) => {
                ensure!(
                    (1..=SAVED_INPUT_FRAME_LIMIT).contains(&input.input_bytes),
                    "invalid saved input size"
                );
                return Ok(RequestStart::SavedInput(*input));
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::ScheduledSourceLedger(ledger)),
                None,
            ) => {
                if ledger.input_bytes == 0 {
                    return Err(OriginalScheduledLedgerError::Invalid.into());
                }
                if ledger.input_bytes > SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT {
                    return Err(OriginalScheduledLedgerError::Capacity.into());
                }
                return Ok(RequestStart::ScheduledSourceLedger(*ledger));
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::JobDispatchStatus(status)),
                None,
            ) => {
                JobDispatchStatusOperation::check_input_size(status.input_bytes)?;
                return Ok(RequestStart::JobDispatchStatus(*status));
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::SavedCalculator(calculator)),
                None,
            ) => {
                calculator.phase.check_input_size(calculator.input_bytes)?;
                ensure!(
                    calculator.phase != SavedCalculatorPhase::Settle
                        || calculator.caller == SavedCalculatorCaller::Ordinary,
                    "Side Chat Calculator cannot settle policy"
                );
                return Ok(RequestStart::SavedCalculator(*calculator));
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::SavedOrchestration(saved)),
                None,
            ) => {
                ensure!(
                    (1..=SAVED_ORCHESTRATION_FRAME_LIMIT).contains(&saved.input_bytes),
                    "invalid Saved Orchestration input size"
                );
                return Ok(RequestStart::SavedOrchestration {
                    caller: saved.caller,
                    input_bytes: saved.input_bytes,
                    calendar_source: saved.calendar_source.clone(),
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::ApplicationPresentation(presentation)),
                None,
            ) => {
                ensure!(
                    (1..=APPLICATION_PRESENTATION_INPUT_LIMIT).contains(&presentation.input_bytes),
                    "invalid application presentation input size"
                );
                return Ok(RequestStart::ApplicationPresentation {
                    role: presentation.role,
                    input_bytes: presentation.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::UiSettingsView(view)),
                None,
            ) => {
                ensure!(view.input_bytes != 0, SavedOrchestrationStepError::Invalid);
                ensure!(
                    view.input_bytes <= UI_SETTINGS_VIEW_INPUT_LIMIT,
                    SavedOrchestrationStepError::Capacity
                );
                return Ok(RequestStart::UiSettingsView {
                    role: view.role,
                    input_bytes: view.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::ConversationComplete(complete)),
                None,
            ) => {
                complete.phase.check_input_size(complete.input_bytes)?;
                return Ok(RequestStart::ConversationComplete {
                    phase: complete.phase,
                    input_bytes: complete.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::WorkflowMessages(messages)),
                None,
            ) => {
                check_workflow_messages_input_size(messages.input_bytes)?;
                return Ok(RequestStart::WorkflowMessages {
                    input_bytes: messages.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::ShellPolicy(messages)),
                None,
            ) => {
                check_shell_policy_input_size(messages.input_bytes)?;
                return Ok(RequestStart::ShellPolicy {
                    input_bytes: messages.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::ModelAccessProjection(projection)),
                None,
            ) => {
                ModelAccessProjectionPhase::check_input_size(projection.input_bytes)?;
                return Ok(RequestStart::ModelAccessProjection {
                    phase: projection.phase,
                    input_bytes: projection.input_bytes,
                });
            }
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::SavedLocalChat(chat)),
                None,
            ) => return Ok(RequestStart::SavedLocalChat(chat.clone())),
            (
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(BodyStart::AiRouting(routing)),
                None,
            ) => {
                ensure!(
                    (1..=AI_GATEWAY_DATA_LIMIT).contains(&routing.input_bytes),
                    "invalid AI Gateway DATA input size"
                );
                let operation = routing.operation()?;
                return Ok(RequestStart::AiGatewayData {
                    operation,
                    input_bytes: routing.input_bytes,
                });
            }
            _ => bail!("native Registry start must name exactly one operation"),
        };
        Ok(RequestStart::Inline(operation))
    }

    #[cfg(test)]
    fn operation(&self) -> Result<NativeRegistryRequest> {
        match self.request_start()? {
            RequestStart::Inline(operation) => Ok(operation),
            RequestStart::ConversationTitleUpdate { .. }
            | RequestStart::ProviderRemotePublication { .. }
            | RequestStart::ProviderModelAccessPublication { .. }
            | RequestStart::ModelAccessEffectValidation { .. }
            | RequestStart::ProviderPublicPrepare { .. }
            | RequestStart::SavedOrchestration { .. }
            | RequestStart::SavedInput(_)
            | RequestStart::ScheduledSourceLedger(_)
            | RequestStart::JobDispatchStatus(_)
            | RequestStart::SavedCalculator(_)
            | RequestStart::ApplicationPresentation { .. }
            | RequestStart::UiSettingsView { .. }
            | RequestStart::ConversationComplete { .. }
            | RequestStart::McpGateway { .. }
            | RequestStart::MediaInspect { .. }
            | RequestStart::FileList { .. }
            | RequestStart::FileRead { .. }
            | RequestStart::FileSearch { .. }
            | RequestStart::WorkflowMessages { .. }
            | RequestStart::ShellPolicy { .. }
            | RequestStart::ModelAccessProjection { .. }
            | RequestStart::SavedLocalChat(_)
            | RequestStart::AiGatewayData { .. } => {
                bail!("request needs a body")
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelList {}

#[derive(Deserialize)]
#[serde(try_from = "ProviderSnapshotWire")]
struct ProviderSnapshot {
    role: OriginalProviderSnapshotRole,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderSnapshotWire {
    role: String,
    #[serde(default, deserialize_with = "deserialize_present")]
    entry: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSave<'a> {
    #[serde(borrow, deserialize_with = "deserialize_object")]
    request: &'a RawValue,
    #[serde(borrow, deserialize_with = "deserialize_object")]
    provider: &'a RawValue,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum UiModelStateMethod {
    Read,
    Write,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiModelState<'a> {
    method: UiModelStateMethod,
    #[serde(borrow, default, deserialize_with = "deserialize_optional_object")]
    request: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "deserialize_optional_object")]
    strategy_catalog: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiModelStatePayload<'a> {
    profile_id: String,
    kind: String,
    #[serde(borrow)]
    value: &'a RawValue,
    expected_revision: u64,
    mutation_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiModelStateCatalog {
    strategies: [UiModelStateStrategy; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiModelStateStrategy {
    strategy_reference: String,
}

impl UiModelState<'_> {
    fn operation(&self, profile: &str) -> Result<NativeRegistryRequest> {
        match (self.method, self.request, self.strategy_catalog) {
            (UiModelStateMethod::Read, None, None) => Ok(NativeRegistryRequest::UiModelState {
                request: None,
                strategy_catalog: None,
            }),
            (UiModelStateMethod::Write, Some(request), strategy_catalog) => {
                let payload: UiModelStatePayload<'_> = serde_json::from_str(request.get())
                    .map_err(|_| anyhow!("invalid UI Model State request fields"))?;
                ensure!(
                    payload.profile_id == profile,
                    "UI Model State profile differs from the listener"
                );
                ensure!(
                    payload.expected_revision <= MAX_SAFE_JSON_REVISION
                        && valid_ui_model_state_identifier(&payload.mutation_id),
                    "invalid UI Model State revision or mutation"
                );
                let strategy =
                    if payload.kind == "strategy_reference" && payload.value.get() != "null" {
                        let reference = serde_json::from_str::<String>(payload.value.get())
                            .map_err(|_| anyhow!("invalid UI Model State strategy reference"))?;
                        ensure!(valid_ui_model_state_identifier(&reference));
                        Some(reference)
                    } else {
                        None
                    };
                match (strategy, strategy_catalog) {
                    (None, None) => (),
                    (Some(reference), Some(catalog)) => {
                        let catalog: UiModelStateCatalog = serde_json::from_str(catalog.get())
                            .map_err(|_| anyhow!("invalid UI Model State catalog proof"))?;
                        ensure!(
                            catalog.strategies[0].strategy_reference == reference,
                            "UI Model State strategy differs from the catalog proof"
                        );
                    }
                    _ => bail!("UI Model State catalog proof does not match the mutation"),
                }
                Ok(NativeRegistryRequest::UiModelState {
                    request: Some(request.get().as_bytes().to_vec()),
                    strategy_catalog: strategy_catalog.map(|raw| raw.get().as_bytes().to_vec()),
                })
            }
            _ => bail!("invalid UI Model State operation shape"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiPreferences<'a> {
    #[serde(borrow, deserialize_with = "deserialize_object")]
    request: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiPreferencesPayload<'a> {
    #[serde(borrow)]
    changes: &'a RawValue,
    #[serde(borrow)]
    expected_revision: &'a RawValue,
}

impl UiPreferences<'_> {
    fn operation(&self) -> Result<NativeRegistryRequest> {
        let request = self.request.get();
        ensure!(
            request.len() <= UI_PREFERENCES_INPUT_LIMIT,
            "UI Preferences request exceeds its envelope"
        );
        serde_json::from_str::<UiPreferencesPayload<'_>>(request)
            .map_err(|_| anyhow!("invalid UI Preferences request fields"))?;
        Ok(NativeRegistryRequest::UiPreferences {
            request: request.as_bytes().to_vec(),
        })
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct UiPreferencesChanges(
    #[serde(deserialize_with = "deserialize_unique_map")] BTreeMap<String, UiPreferencesSection>,
);

#[derive(Deserialize, PartialEq, Eq)]
struct UiPreferencesSection(
    #[serde(deserialize_with = "deserialize_unique_map")] BTreeMap<String, UiPreferenceValue>,
);

#[derive(Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum UiPreferenceValue {
    Boolean(bool),
    Text(String),
}

fn deserialize_unique_map<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct UniqueMap<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for UniqueMap<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with unique settings keys")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut entries: M) -> Result<Self::Value, M::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = entries.next_entry()? {
                if values.insert(key, value).is_some() {
                    return Err(de::Error::custom("duplicate UI Preferences key"));
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_map(UniqueMap(std::marker::PhantomData))
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct UiPreferencesAcknowledgement {
    values: UiPreferencesChanges,
    document_revision: u64,
}

impl UiPreferencesAcknowledgement {
    fn from_request(request: &[u8]) -> Option<Self> {
        let payload: UiPreferencesPayload<'_> = serde_json::from_slice(request).ok()?;
        let document_revision = payload
            .expected_revision
            .get()
            .parse::<u64>()
            .ok()?
            .checked_add(1)
            .filter(|revision| *revision <= MAX_SAFE_JSON_REVISION)?;
        let values = serde_json::from_str(payload.changes.get()).ok()?;
        Some(Self {
            values,
            document_revision,
        })
    }

    fn validate_reply(
        expected: Option<&Self>,
        authority: WireAuthority,
        output: &[u8],
    ) -> Result<(), &'static str> {
        if authority != WireAuthority::PublicationPermitted {
            return Err("unavailable");
        }
        let (limit, overflow_code) = ReplyRole::UiPreferences.result_limit(authority);
        if output.len() > limit {
            return Err(overflow_code);
        }
        let output: &RawValue =
            serde_json::from_slice(output).map_err(|_| "publication-unconfirmed")?;
        if !output.get().starts_with('{') {
            return Err("publication-unconfirmed");
        }
        let actual: Self =
            serde_json::from_str(output.get()).map_err(|_| "publication-unconfirmed")?;
        if Some(&actual) != expected {
            return Err("publication-unconfirmed");
        }
        Ok(())
    }
}

fn valid_ui_model_state_identifier(value: &str) -> bool {
    (8..=256).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationGet {
    #[serde(deserialize_with = "deserialize_conversation_caller")]
    caller: ConversationReadCaller,
    conversation_id: String,
    #[serde(default)]
    linked_context: bool,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    linked_parent: Option<LinkedParent>,
    #[serde(default, deserialize_with = "deserialize_present")]
    presentation: Option<ConversationRecordPresentationMode>,
}

#[derive(Deserialize)]
enum ConversationRecordPresentationMode {
    #[serde(rename = "conversation_record")]
    ConversationRecord,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationList {
    #[serde(default, deserialize_with = "deserialize_present")]
    presentation: Option<ConversationListPresentationMode>,
}

#[derive(Clone, Copy, Deserialize)]
enum ConversationListPresentationMode {
    #[serde(rename = "conversation_list")]
    ConversationList,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkedParent {
    mode: LinkedConversationReadMode,
    nonce: String,
}

impl ConversationGet {
    fn operation(&self) -> Result<NativeRegistryRequest> {
        let presentation = self.presentation.is_some();
        ensure!(
            !presentation
                || (self.caller == ConversationReadCaller::Shell
                    && !self.linked_context
                    && self.linked_parent.is_none()),
            "Conversation record presentation requires an ordinary Shell read"
        );
        ensure!(
            !(self.linked_context && self.linked_parent.is_some()),
            "linked Conversation read modes are mutually exclusive"
        );
        if self.linked_context || self.linked_parent.is_some() {
            ensure!(
                self.caller == ConversationReadCaller::SavedOrchestration,
                "linked Conversation reads require the Saved Orchestration caller"
            );
            let mut bytes = self.conversation_id.bytes();
            ensure!(
                self.conversation_id.len() <= 256
                    && bytes
                        .next()
                        .is_some_and(|byte| byte.is_ascii_alphanumeric())
                    && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte)),
                "invalid linked Conversation child ID"
            );
        }
        if let Some(parent) = &self.linked_parent {
            let nonce: [u8; 32] = parent
                .nonce
                .as_bytes()
                .try_into()
                .map_err(|_| anyhow!("invalid linked Conversation nonce"))?;
            ensure!(
                nonce
                    .iter()
                    .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "invalid linked Conversation nonce"
            );
            return Ok(NativeRegistryRequest::LinkedConversationRead {
                conversation_id: self.conversation_id.clone(),
                nonce,
                mode: parent.mode,
            });
        }
        if self.linked_context {
            return Ok(NativeRegistryRequest::LinkedConversationContext {
                conversation_id: self.conversation_id.clone(),
            });
        }
        Ok(NativeRegistryRequest::ConversationGet {
            caller: self.caller,
            conversation_id: self.conversation_id.clone(),
            presentation,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationReceipt {
    #[serde(deserialize_with = "deserialize_saved_caller")]
    caller: OriginalSavedReceiptRole,
    #[serde(deserialize_with = "deserialize_saved_receipt_turn_id")]
    turn_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnRead {
    #[serde(deserialize_with = "deserialize_saved_caller")]
    caller: OriginalSavedReceiptRole,
    #[serde(deserialize_with = "deserialize_turn_read_id")]
    turn_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnStart {
    #[serde(
        default = "default_turn_start_caller",
        deserialize_with = "deserialize_turn_start_caller"
    )]
    caller: SavedTurnStartCaller,
    #[serde(deserialize_with = "deserialize_turn_start_action")]
    action: SavedTurnStartAction,
    #[serde(deserialize_with = "deserialize_turn_start_id")]
    turn_id: String,
    #[serde(deserialize_with = "deserialize_turn_start_id")]
    conversation_id: String,
    #[serde(deserialize_with = "deserialize_turn_start_revision")]
    conversation_revision: u64,
    #[serde(deserialize_with = "deserialize_digest")]
    input_digest: String,
    #[serde(deserialize_with = "deserialize_digest")]
    source_digest: String,
    #[serde(default, deserialize_with = "deserialize_present")]
    calendar_source_key: Option<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedInputStart {
    #[serde(
        default = "default_saved_input_caller",
        deserialize_with = "deserialize_saved_input_caller"
    )]
    caller: SavedInputCaller,
    mode: SavedInputMode,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedInputReply<'a> {
    #[serde(borrow)]
    accepted: &'a RawValue,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduledSourceLedgerStart {
    caller: ScheduledSourceLedgerCaller,
    #[serde(deserialize_with = "deserialize_scheduled_source_ledger_operation")]
    operation: OriginalScheduledLedgerOperation,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduledSourceLedgerReply<'a> {
    #[serde(borrow)]
    value: &'a RawValue,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobDispatchStatusStart {
    operation: JobDispatchStatusOperation,
    input_bytes: usize,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedCalculatorStart {
    input_bytes: usize,
    #[serde(default)]
    phase: SavedCalculatorPhase,
    #[serde(default)]
    caller: SavedCalculatorCaller,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedCalculatorReply<'a> {
    #[serde(borrow)]
    grant_id: &'a str,
    #[serde(borrow)]
    operation_capture_digest: &'a str,
    #[serde(borrow, deserialize_with = "deserialize_object")]
    scope: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnStartReply<'a> {
    claimed: bool,
    #[serde(borrow, deserialize_with = "deserialize_object")]
    turn: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedOrchestrationStart {
    #[serde(default, deserialize_with = "deserialize_saved_orchestration_caller")]
    caller: SavedOrchestrationCaller,
    input_bytes: usize,
    #[serde(default, deserialize_with = "deserialize_present_object")]
    calendar_source: Option<CalendarSourceBinding>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CalendarSourceBinding {
    #[serde(deserialize_with = "deserialize_scheduled_ledger_identifier")]
    pub(crate) key: String,
    #[serde(deserialize_with = "deserialize_turn_start_id")]
    pub(crate) turn_id: String,
    #[serde(deserialize_with = "deserialize_digest")]
    pub(crate) source_digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationPresentationStart {
    #[serde(deserialize_with = "deserialize_application_presentation_role")]
    role: ApplicationPresentationRole,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UiSettingsViewStart {
    #[serde(deserialize_with = "deserialize_ui_settings_view_role")]
    role: OriginalUiSettingsViewRole,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationCompleteStart {
    phase: ConversationCompletePhase,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpGatewayStart {
    phase: McpGatewayPhase,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaInspectStart {
    phase: MediaInspectPhase,
    input_bytes: usize,
    workspace: MediaWorkspaceInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileListStart {
    input_bytes: usize,
    recursive: bool,
    workspace: MediaWorkspaceInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileReadStart {
    input_bytes: usize,
    workspace: MediaWorkspaceInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSearchStart {
    input_bytes: usize,
    workspace: MediaWorkspaceInput,
}

/// Selected Workspace captured by the managed Host for this Media request.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaWorkspaceInput {
    workspace_id: String,
    #[serde(rename = "access")]
    _access: MediaWorkspaceAccess,
    mount_revision: u64,
    canonical_root: String,
    root_st_dev: u64,
    root_st_ino: u64,
    root_identity: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MediaWorkspaceAccess {
    ReadOnly,
}

impl MediaWorkspaceInput {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=128).contains(&self.workspace_id.len())
                && self.workspace_id.as_bytes()[0].is_ascii_alphanumeric()
                && self
                    .workspace_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
                && self.canonical_root.len() <= 4096
                && self.canonical_root.starts_with('/')
                && !self.canonical_root.contains('\0')
                && self.root_identity.len() == 64
                && self
                    .root_identity
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid Media Inspect Workspace binding",
        );
        Ok(())
    }

    /// Borrow the binding for Host validation without adding any fields to Wasm DATA.
    pub(crate) fn binding(&self) -> OriginalMediaWorkspaceBinding<'_> {
        OriginalMediaWorkspaceBinding {
            workspace_id: &self.workspace_id,
            mount_revision: self.mount_revision,
            canonical_root: &self.canonical_root,
            root_st_dev: self.root_st_dev,
            root_st_ino: self.root_st_ino,
            root_identity: &self.root_identity,
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            workspace_id: "project:one".into(),
            _access: MediaWorkspaceAccess::ReadOnly,
            mount_revision: 3,
            canonical_root: "/private/workspace".into(),
            root_st_dev: 1,
            root_st_ino: 9_007_199_254_740_993,
            root_identity: "0".repeat(64),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FundedReadOnlyStart {
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelAccessProjectionStart {
    phase: ModelAccessProjectionPhase,
    input_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AiRoutingStart {
    #[serde(deserialize_with = "deserialize_model_resolve_role")]
    role: OriginalModelResolveRole,
    input_bytes: usize,
    #[serde(default)]
    stream_result: bool,
    #[serde(default)]
    usage_cost: bool,
    #[serde(default)]
    tool_intents: bool,
    #[serde(default)]
    pipeline: AiPipelineStart,
    #[serde(default)]
    gateway_result: bool,
    #[serde(default)]
    reviewer_quote_result: bool,
    #[serde(default)]
    reviewer_generate_result: bool,
    #[serde(default)]
    gateway_policy: bool,
}

impl AiRoutingStart {
    fn operation(&self) -> Result<AiGatewayDataOperation> {
        use AiGatewayDataOperation as Operation;
        use OriginalModelResolveRole::{Generate, QuoteGenerate, Stream};

        let role = self.role;
        let mut operations = [
            self.stream_result.then_some(Operation::StreamResult),
            self.usage_cost.then_some(Operation::UsageCost(role)),
            self.tool_intents.then_some(Operation::ToolIntents(role)),
            self.gateway_result
                .then_some(Operation::GatewayResult(role)),
            self.reviewer_quote_result
                .then_some(Operation::ReviewerGatewayResult(
                    OriginalReviewerHealthRole::Quote,
                )),
            self.reviewer_generate_result
                .then_some(Operation::ReviewerGatewayResult(
                    OriginalReviewerHealthRole::Generate,
                )),
            self.gateway_policy
                .then_some(Operation::GatewayPolicy(role)),
            match self.pipeline {
                AiPipelineStart::Off => None,
                AiPipelineStart::Prepare => Some(Operation::RequestPrepare(role)),
                AiPipelineStart::Failover => Some(Operation::Failover),
            },
        ]
        .into_iter()
        .flatten();
        let operation = operations.next().unwrap_or(Operation::Route(role));
        ensure!(
            operations.next().is_none(),
            "AI Gateway DATA request must name one operation"
        );
        let role_matches = match operation {
            Operation::StreamResult => role == Stream,
            Operation::ReviewerGatewayResult(OriginalReviewerHealthRole::Quote) => {
                role == QuoteGenerate
            }
            Operation::ReviewerGatewayResult(OriginalReviewerHealthRole::Generate) => {
                role == Generate
            }
            Operation::Failover => role == Generate,
            Operation::ToolIntents(_) | Operation::UsageCost(_) => {
                matches!(role, Generate | Stream)
            }
            Operation::Route(_)
            | Operation::RequestPrepare(_)
            | Operation::GatewayResult(_)
            | Operation::GatewayPolicy(_) => true,
        };
        ensure!(
            role_matches,
            "AI Gateway DATA operation does not match its role"
        );
        Ok(operation)
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum AiPipelineStart {
    #[default]
    #[serde(skip)]
    Off,
    Prepare,
    Failover,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLocalChatStart {
    #[serde(deserialize_with = "deserialize_saved_local_chat_role")]
    role: OriginalSavedLocalChatRole,
    connection_id: String,
    record_revision: u64,
    endpoint: String,
    input_bytes: usize,
    #[serde(default)]
    project_response: bool,
    #[serde(default)]
    compile_request: bool,
    #[serde(default)]
    compile_policy: bool,
}

impl SavedLocalChatStart {
    fn validate(&self) -> Result<(), &'static str> {
        if self.input_bytes > LEGACY_LOCAL_CHAT_REQUEST_LIMIT {
            return Err("limit-exceeded");
        }
        if self.input_bytes == 0
            || (self.compile_request && !self.project_response)
            || (self.compile_policy && !self.compile_request)
            || !(1..=256).contains(&self.connection_id.len())
            || self.record_revision == 0
            || !(1..=2048).contains(&self.endpoint.len())
        {
            return Err("invalid");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationConfirmation<'a> {
    #[serde(deserialize_with = "deserialize_saved_caller")]
    caller: OriginalSavedReceiptRole,
    #[serde(borrow, deserialize_with = "deserialize_object")]
    terminal: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationAppend<'a> {
    #[serde(
        default = "default_conversation_append_caller",
        deserialize_with = "deserialize_conversation_append_caller"
    )]
    caller: ConversationAppendCaller,
    #[serde(borrow, deserialize_with = "deserialize_object")]
    request: &'a RawValue,
}

fn default_conversation_append_caller() -> ConversationAppendCaller {
    ConversationAppendCaller::SavedTurn
}

fn deserialize_conversation_append_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<ConversationAppendCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "saved-turn" => Ok(ConversationAppendCaller::SavedTurn),
        "side-chat" => Ok(ConversationAppendCaller::SideChat),
        _ => Err(de::Error::custom("unknown Conversation append caller")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppendRequest {
    conversation_id: String,
    expected_conversation_revision: i64,
    message: AppendMessageIdentity,
    saved_input: AppendSavedInput,
}

#[derive(Deserialize)]
struct AppendMessageIdentity {
    id: String,
    role: AppendRole,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum AppendRole {
    User,
    Assistant,
}

#[derive(Deserialize)]
struct AppendSavedInput {
    request: AppendSavedIdentity,
}

#[derive(Deserialize)]
struct AppendSavedIdentity {
    conversation_id: String,
    turn_id: String,
}

impl ConversationAppend<'_> {
    fn operation(&self) -> Result<NativeRegistryRequest> {
        let raw = self.request.get();
        let request: AppendRequest = serde_json::from_str(raw)
            .map_err(|_| anyhow!("invalid Conversation append request"))?;
        let saved = request.saved_input.request;
        ensure!(
            request.conversation_id == saved.conversation_id
                && valid_saved_identifier(&request.conversation_id)
                && valid_saved_identifier(&saved.turn_id)
                && request.expected_conversation_revision > 0,
            "invalid Conversation append identity or revision"
        );
        let role = match request.message.role {
            AppendRole::User => "user",
            AppendRole::Assistant => "assistant",
        };
        // All three values are ASCII with no JSON escape characters.
        let identity =
            serde_json::to_vec(&[request.conversation_id.as_str(), &saved.turn_id, role])?;
        ensure!(
            request.message.id.strip_prefix("message:") == Some(Digest::hash(&identity).hex()),
            "invalid Conversation append message identity"
        );
        Ok(NativeRegistryRequest::ConversationAppend {
            caller: self.caller,
            // The locked owner validates the complete input and receipt evidence.
            request: raw.as_bytes().to_vec(),
            expected_revision: request.expected_conversation_revision as u64,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmationTerminal {
    id: String,
    profile_id: String,
    conversation_id: String,
    request_id: String,
    status: String,
    revision: u64,
    conversation_revision: u64,
    input_digest: String,
    result_reference: ConfirmationReference,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmationReference {
    conversation_id: String,
    conversation_revision: u64,
    user_message_id: String,
    assistant_message_id: String,
    outcome_digest: String,
}

impl ConversationConfirmation<'_> {
    fn operation(&self, profile_id: &str) -> Result<NativeRegistryRequest> {
        let raw = self.terminal.get();
        ensure!(
            raw.len() <= CONVERSATION_CONFIRMATION_LIMIT,
            "native Conversation confirmation terminal exceeds its envelope"
        );
        let terminal: ConfirmationTerminal = serde_json::from_str(raw)
            .map_err(|_| anyhow!("invalid Conversation confirmation terminal"))?;
        let reference = terminal.result_reference;
        ensure!(
            terminal.profile_id == profile_id
                && valid_saved_identifier(&terminal.id)
                && valid_saved_identifier(&terminal.conversation_id)
                && reference.conversation_id == terminal.conversation_id
                && has_hex_suffix(&terminal.request_id, "saved-turn.")
                && terminal.status == "completed"
                && terminal.revision >= 3
                && terminal.conversation_revision > 0
                && terminal.conversation_revision.checked_add(2)
                    == Some(reference.conversation_revision)
                && has_hex_suffix(&reference.user_message_id, "message:")
                && has_hex_suffix(&reference.assistant_message_id, "message:")
                && Digest::parse(&terminal.input_digest).is_ok()
                && Digest::parse(&reference.outcome_digest).is_ok(),
            "invalid Conversation confirmation terminal identity or evidence"
        );
        Ok(NativeRegistryRequest::ConversationConfirmation {
            caller: self.caller,
            conversation_id: terminal.conversation_id,
            // The guest authoritatively compares the exact owner evidence.
            terminal: raw.as_bytes().to_vec(),
        })
    }
}

fn has_hex_suffix(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelResolve {
    #[serde(deserialize_with = "deserialize_model_resolve_role")]
    role: OriginalModelResolveRole,
    #[serde(deserialize_with = "deserialize_model_identifier")]
    identifier: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnSettlement {
    #[serde(deserialize_with = "deserialize_settlement_caller")]
    caller: SettlementCaller,
    #[serde(deserialize_with = "deserialize_settlement_turn_id")]
    turn_id: String,
    #[serde(deserialize_with = "deserialize_digest")]
    input_digest: String,
    #[serde(deserialize_with = "deserialize_settlement_revision")]
    expected_revision: Option<u64>,
    #[serde(deserialize_with = "deserialize_settlement_reference")]
    result_reference: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnCancellation {
    #[serde(deserialize_with = "deserialize_turn_start_id")]
    turn_id: String,
    action: TurnCancellationAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuidanceStop {
    #[serde(deserialize_with = "deserialize_turn_start_id")]
    turn_id: String,
    #[serde(deserialize_with = "deserialize_required_optional_turn_id")]
    expected_active_turn_id: RequiredOptionalTurnId,
}

struct RequiredOptionalTurnId(Option<String>);

fn deserialize_required_optional_turn_id<'de, D>(
    deserializer: D,
) -> std::result::Result<RequiredOptionalTurnId, D::Error>
where
    D: Deserializer<'de>,
{
    let turn_id = Option::<String>::deserialize(deserializer)?;
    if turn_id
        .as_deref()
        .is_some_and(|turn_id| !valid_saved_identifier(turn_id))
    {
        return Err(de::Error::custom("invalid Guidance Stop identifier"));
    }
    Ok(RequiredOptionalTurnId(turn_id))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuidanceStopReply {
    #[serde(deserialize_with = "deserialize_required_optional_turn_id")]
    active_turn_id: RequiredOptionalTurnId,
    cancelled_guidance: u64,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TurnCancellationAction {
    Request,
    Confirm,
}

fn deserialize_settlement_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<SettlementCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "saved-turn" => Ok(SettlementCaller::SavedTurn),
        "saved-reconcile" => Ok(SettlementCaller::SavedReconcile),
        "side-chat-turn" => Ok(SettlementCaller::SideChatTurn),
        "side-chat-reconcile" => Ok(SettlementCaller::SideChatReconcile),
        _ => Err(de::Error::custom("unknown Turn settlement caller")),
    }
}

fn deserialize_settlement_turn_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let turn_id = String::deserialize(deserializer)?;
    if valid_saved_identifier(&turn_id) {
        Ok(turn_id)
    } else {
        Err(de::Error::custom("invalid Turn settlement identifier"))
    }
}

fn valid_saved_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 256
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn valid_scheduled_ledger_identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 256
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
        })
}

fn deserialize_scheduled_ledger_identifier<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if valid_scheduled_ledger_identifier(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom("invalid Calendar source key"))
    }
}

pub(crate) fn saved_orchestration_source_caller(
    caller: SavedOrchestrationCaller,
) -> Option<SavedTurnStartCaller> {
    match caller {
        SavedOrchestrationCaller::Ordinary => None,
        SavedOrchestrationCaller::Calendar => Some(SavedTurnStartCaller::Calendar),
        SavedOrchestrationCaller::CalendarManual => Some(SavedTurnStartCaller::CalendarManual),
        SavedOrchestrationCaller::CalendarStatus => Some(SavedTurnStartCaller::CalendarStatus),
    }
}

fn default_saved_input_caller() -> SavedInputCaller {
    SavedInputCaller::SavedTurn
}

fn deserialize_saved_input_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<SavedInputCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "saved-turn" => Ok(SavedInputCaller::SavedTurn),
        "calendar" => Ok(SavedInputCaller::Calendar),
        "calendar-manual" => Ok(SavedInputCaller::CalendarManual),
        "calendar-status" => Ok(SavedInputCaller::CalendarStatus),
        _ => Err(de::Error::custom("unknown saved input caller")),
    }
}

fn default_turn_start_caller() -> SavedTurnStartCaller {
    SavedTurnStartCaller::SavedTurn
}

fn deserialize_turn_start_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<SavedTurnStartCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "saved-turn" => Ok(SavedTurnStartCaller::SavedTurn),
        "side-chat" => Ok(SavedTurnStartCaller::SideChat),
        "calendar" => Ok(SavedTurnStartCaller::Calendar),
        "calendar-manual" => Ok(SavedTurnStartCaller::CalendarManual),
        "calendar-status" => Ok(SavedTurnStartCaller::CalendarStatus),
        _ => Err(de::Error::custom("unknown Turn start caller")),
    }
}

fn deserialize_turn_start_action<'de, D>(
    deserializer: D,
) -> std::result::Result<SavedTurnStartAction, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "begin" => Ok(SavedTurnStartAction::Begin),
        "claim" => Ok(SavedTurnStartAction::Claim),
        _ => Err(de::Error::custom("unknown Turn start action")),
    }
}

fn deserialize_scheduled_source_ledger_operation<'de, D>(
    deserializer: D,
) -> std::result::Result<OriginalScheduledLedgerOperation, D::Error>
where
    D: Deserializer<'de>,
{
    use OriginalScheduledLedgerOperation::*;
    match String::deserialize(deserializer)?.as_str() {
        "admit" => Ok(Admit),
        "recover-source" => Ok(RecoverSource),
        "bind-source" => Ok(BindSource),
        "has-source" => Ok(HasSource),
        "bind-destination" => Ok(BindDestination),
        "finish" => Ok(Finish),
        _ => Err(de::Error::custom(
            "unknown scheduled source ledger operation",
        )),
    }
}

fn deserialize_turn_start_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let id = String::deserialize(deserializer)?;
    if !valid_saved_identifier(&id) {
        return Err(de::Error::custom("invalid Turn start identifier"));
    }
    Ok(id)
}

fn deserialize_turn_start_revision<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let revision = u64::deserialize(deserializer)?;
    if !(1..=MAX_SAFE_JSON_REVISION).contains(&revision) {
        return Err(de::Error::custom(
            "invalid Turn start conversation revision",
        ));
    }
    Ok(revision)
}

fn deserialize_digest<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let digest = String::deserialize(deserializer)?;
    Digest::parse(&digest).map_err(de::Error::custom)?;
    Ok(digest)
}

fn deserialize_settlement_revision<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let revision = Option::deserialize(deserializer)?;
    if revision == Some(0) {
        return Err(de::Error::custom("invalid Turn settlement revision"));
    }
    Ok(revision)
}

fn deserialize_settlement_reference<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let reference = String::deserialize(deserializer)?;
    if reference.len() > TURN_SETTLEMENT_REFERENCE_LIMIT || !reference.starts_with('{') {
        return Err(de::Error::custom(
            "invalid Turn settlement reference envelope",
        ));
    }
    serde_json::from_str::<&RawValue>(&reference).map_err(de::Error::custom)?;
    // Preserve the exact owner JSON and allow whitespace within string values.
    let mut in_string = false;
    let mut escaped = false;
    for byte in reference.bytes() {
        if escaped {
            escaped = false;
        } else if in_string && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            in_string = !in_string;
        } else if !in_string && byte.is_ascii_whitespace() {
            return Err(de::Error::custom(
                "Turn settlement reference must be compact JSON",
            ));
        }
    }
    Ok(reference)
}

fn deserialize_application_presentation_role<'de, D>(
    deserializer: D,
) -> std::result::Result<ApplicationPresentationRole, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "settings" => Ok(ApplicationPresentationRole::Settings),
        "catalog" => Ok(ApplicationPresentationRole::Catalog),
        "commands" => Ok(ApplicationPresentationRole::Commands),
        _ => Err(de::Error::custom("unknown application presentation role")),
    }
}

fn deserialize_ui_settings_view_role<'de, D>(
    deserializer: D,
) -> std::result::Result<OriginalUiSettingsViewRole, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "settings" => Ok(OriginalUiSettingsViewRole::Settings),
        "full-catalog" => Ok(OriginalUiSettingsViewRole::FullCatalog),
        "reviewer-settings" => Ok(OriginalUiSettingsViewRole::ReviewerSettings),
        _ => Err(de::Error::custom("unknown UI settings view role")),
    }
}

fn deserialize_model_resolve_role<'de, D>(
    deserializer: D,
) -> std::result::Result<OriginalModelResolveRole, D::Error>
where
    D: Deserializer<'de>,
{
    let role = String::deserialize(deserializer)?;
    model_resolve_role(&role).ok_or_else(|| de::Error::custom("unknown Model Resolve role"))
}

fn model_resolve_role(role: &str) -> Option<OriginalModelResolveRole> {
    match role {
        "quote-generate" => Some(OriginalModelResolveRole::QuoteGenerate),
        "quote-stream" => Some(OriginalModelResolveRole::QuoteStream),
        "generate" => Some(OriginalModelResolveRole::Generate),
        "stream" => Some(OriginalModelResolveRole::Stream),
        _ => None,
    }
}

fn deserialize_model_identifier<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let identifier = String::deserialize(deserializer)?;
    let mut bytes = identifier.bytes();
    if identifier.len() <= 256
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
    {
        Ok(identifier)
    } else {
        Err(de::Error::custom("invalid Model Resolve identifier"))
    }
}

fn deserialize_present_object<'de, T, D>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    let object = deserialize_object(deserializer)?;
    serde_json::from_str(object.get())
        .map(Some)
        .map_err(de::Error::custom)
}

fn deserialize_saved_local_chat_role<'de, D>(
    deserializer: D,
) -> std::result::Result<OriginalSavedLocalChatRole, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "generate" => Ok(OriginalSavedLocalChatRole::Generate),
        "stream" => Ok(OriginalSavedLocalChatRole::Stream),
        "side-chat-generate" => Ok(OriginalSavedLocalChatRole::SideChatGenerate),
        "side-chat-stream" => Ok(OriginalSavedLocalChatRole::SideChatStream),
        _ => Err(de::Error::custom("unknown Saved Local Chat role")),
    }
}

impl TryFrom<ProviderSnapshotWire> for ProviderSnapshot {
    type Error = &'static str;

    fn try_from(wire: ProviderSnapshotWire) -> std::result::Result<Self, Self::Error> {
        use tobkiri_harness_native::{OriginalReviewerHealthRole, OriginalWorkflowHealthCaller};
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

        if let Some(entry) = wire.entry {
            let entry = match entry.as_str() {
                "run.advance" => Advance,
                "run.cancel" => Cancel,
                "run.selected" => Selected,
                "run.step.execute" => StepExecute,
                "run.step.resume" => StepResume,
                "run.step.retry" => StepRetry,
                _ => return Err("unknown Workflow Provider Snapshot entry"),
            };
            let workflow = |caller| Workflow { caller, entry };
            let health = |caller| WorkflowHealth { caller, entry };
            let role = match wire.role.as_str() {
                "workflow-text" => workflow(Text),
                "workflow-messages" => workflow(Messages),
                "workflow-text-adapter" => workflow(TextAdapter),
                "workflow-messages-adapter" => workflow(MessagesAdapter),
                "workflow-audio-transcribe" => workflow(AudioTranscribe),
                "workflow-audio-speech" => workflow(AudioSpeech),
                "workflow-health-text" => health(OriginalWorkflowHealthCaller::Text),
                "workflow-health-messages" => health(OriginalWorkflowHealthCaller::Messages),
                _ => return Err("Provider Snapshot entry requires a Workflow role"),
            };
            return Ok(Self { role });
        }
        let snapshot = |role| Ok(Self { role });
        match wire.role.as_str() {
            "generate" => return snapshot(Adapter(OriginalSavedLocalChatRole::Generate)),
            "stream" => return snapshot(Adapter(OriginalSavedLocalChatRole::Stream)),
            "side-chat-generate" => {
                return snapshot(Adapter(OriginalSavedLocalChatRole::SideChatGenerate))
            }
            "side-chat-stream" => {
                return snapshot(Adapter(OriginalSavedLocalChatRole::SideChatStream))
            }
            "shell-settings" => return snapshot(ShellSettings),
            "model-save" => return snapshot(ModelSave),
            "model-search" => return snapshot(ModelSearch),
            "command-datasource" => return snapshot(CommandDatasource),
            "model-access-read" => return snapshot(ModelAccessRead),
            "model-access-catalog" => return snapshot(ModelAccessCatalog),
            "conversation-complete-health" => return snapshot(ConversationCompleteHealth),
            "reviewer-health-quote" => {
                return snapshot(ReviewerHealth(OriginalReviewerHealthRole::Quote))
            }
            "reviewer-health-generate" => {
                return snapshot(ReviewerHealth(OriginalReviewerHealthRole::Generate))
            }
            _ => {}
        }
        let unknown_role = "unknown Provider Snapshot role or missing Workflow entry";
        let (wire_role, side_chat) = wire
            .role
            .strip_prefix("side-chat-")
            .map_or((wire.role.as_str(), false), |role| (role, true));
        let gateway_role = wire_role.strip_prefix("gateway-").ok_or(unknown_role)?;
        let (delivery, health) = gateway_role
            .strip_prefix("health-")
            .map_or((gateway_role, false), |role| (role, true));
        let role = model_resolve_role(delivery).ok_or(unknown_role)?;
        snapshot(if health {
            GatewayHealth { role, side_chat }
        } else {
            Gateway { role, side_chat }
        })
    }
}

fn deserialize_conversation_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<ConversationReadCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "shell" => Ok(ConversationReadCaller::Shell),
        "saved-turn" => Ok(ConversationReadCaller::SavedTurn),
        "saved-orchestration" => Ok(ConversationReadCaller::SavedOrchestration),
        _ => Err(de::Error::custom("unknown Conversation caller")),
    }
}

fn deserialize_saved_orchestration_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<SavedOrchestrationCaller, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "calendar" => Ok(SavedOrchestrationCaller::Calendar),
        "calendar-manual" => Ok(SavedOrchestrationCaller::CalendarManual),
        "calendar-status" => Ok(SavedOrchestrationCaller::CalendarStatus),
        _ => Err(de::Error::custom("unknown Saved Orchestration caller")),
    }
}

fn deserialize_saved_caller<'de, D>(
    deserializer: D,
) -> std::result::Result<OriginalSavedReceiptRole, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.as_str() {
        "saved-turn" => Ok(OriginalSavedReceiptRole::SavedTurn),
        "saved-reconcile" => Ok(OriginalSavedReceiptRole::SavedReconcile),
        "side-chat-turn" => Ok(OriginalSavedReceiptRole::SideChatTurn),
        "side-chat-reconcile" => Ok(OriginalSavedReceiptRole::SideChatReconcile),
        _ => Err(de::Error::custom("unknown saved caller")),
    }
}

fn deserialize_saved_receipt_turn_id<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let turn_id = String::deserialize(deserializer)?;
    if turn_id.chars().count() > SAVED_RECEIPT_TURN_ID_MAX_CHARS {
        return Err(de::Error::custom(
            "saved receipt turn ID exceeds its envelope",
        ));
    }
    // The legacy owner validates the original identifier after reading the document.
    Ok(turn_id)
}

fn deserialize_turn_read_id<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let turn_id = String::deserialize(deserializer)?;
    // Match the Python Turn Resource identifier envelope, including str.strip().
    let trimmed = turn_id
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}'));
    if turn_id.is_empty() || turn_id != trimmed || turn_id.chars().count() > TURN_READ_ID_MAX_CHARS
    {
        return Err(de::Error::custom("invalid Turn read identifier"));
    }
    Ok(turn_id)
}

fn deserialize_present<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn deserialize_object<'de, D>(deserializer: D) -> std::result::Result<&'de RawValue, D::Error>
where
    D: Deserializer<'de>,
{
    let plan = <&RawValue>::deserialize(deserializer)?;
    if !plan.get().starts_with('{') {
        return Err(de::Error::custom("Registry input must be an object"));
    }
    Ok(plan)
}

fn deserialize_optional_object<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<&'de RawValue>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_object(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    profile_id: String,
    profile_revision: String,
    activation_id: String,
    plan_digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Request {
    connection_name: String,
    endpoint: String,
    catalog_provider_id: Option<String>,
    display_name: Option<String>,
    capabilities: Option<Vec<String>>,
}

#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    Deadline,
    Invalid,
    Unavailable,
    Broken,
}

impl Stop {
    fn as_error(self) -> anyhow::Error {
        let error = match self {
            Self::Cancelled => NativeDataIoError::Cancelled,
            Self::Deadline => NativeDataIoError::Deadline,
            Self::Invalid => return anyhow!("invalid Registry authorization frame"),
            Self::Unavailable => NativeDataIoError::Unavailable,
            Self::Broken => NativeDataIoError::Io,
        };
        NativeArtifactError::from(error).into()
    }

    fn reply(self) -> Option<&'static str> {
        match self {
            Self::Cancelled | Self::Deadline => Some("cancelled"),
            Self::Invalid => Some("invalid"),
            Self::Unavailable => Some("unavailable"),
            Self::Broken => None,
        }
    }
}

fn validate_start_size(tag: u8, size: usize) -> Result<()> {
    let limit = match tag {
        START => JSON_LIMIT,
        START_APPEND => CONVERSATION_APPEND_LIMIT,
        START_UI_PREFERENCES => UI_PREFERENCES_START_LIMIT,
        _ => bail!("invalid native Registry start tag"),
    };
    ensure!(
        (1..=limit).contains(&size),
        "invalid native Registry start frame size"
    );
    Ok(())
}

fn parse_start(tag: u8, bytes: &[u8]) -> Result<Start<'_>> {
    let start: Start<'_> =
        serde_json::from_slice(bytes).map_err(|_| anyhow!("invalid native Registry start"))?;
    ensure!(
        (start.conversation_title_update.is_none()
            && start.provider_remote_publication.is_none()
            && start.model_access_effect_validation.is_none()
            && start.provider_public_prepare.is_none()
            && start.turn_start.is_none()
            && start.saved_local_chat.is_none()
            && start.provider_snapshot.is_none()
            && start.ui_model_state.is_none()
            && start.ui_preferences.is_none()
            && start.application_presentation.is_none()
            && start.ui_settings_view.is_none()
            && start.workflow_messages.is_none()
            && start.shell_policy.is_none()
            && start.conversation_complete.is_none()
            && start.media_inspect.is_none()
            && start.scheduled_source_ledger.is_none()
            && start.job_dispatch_status.is_none()
            && start.saved_calculator.is_none())
            || bytes.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{'),
        "native Registry start requires a named operation"
    );
    ensure!(
        ((tag == START_APPEND) == start.conversation_append.is_some())
            && ((tag == START_UI_PREFERENCES) == start.ui_preferences.is_some()),
        "native Registry start tag does not match its operation"
    );
    Ok(start)
}

/// Authenticate and check launch proof before a connection may accept its body.
pub(crate) fn admit_connection(
    app: &AppHandle,
    mut stream: UnixStream,
) -> Result<Option<AdmittedConnection>> {
    let peer = authenticate_peer(&stream)?;
    suppress_sigpipe(&stream)?;
    stream.set_nonblocking(true)?;
    let start_deadline = Instant::now() + FRAME_TIMEOUT;
    let (tag, size) = read_header(&mut stream, start_deadline)?;
    validate_start_size(tag, size)?;
    let mut bytes = vec![0; size];
    read_exact(&mut stream, &mut bytes, start_deadline)?;
    let start = parse_start(tag, &bytes)?;
    ensure!(
        start.runtime_instance.len() == 32
            && start
                .runtime_instance
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "invalid Provider prepare runtime instance"
    );
    ensure!(start.security_epoch != 0, "invalid Provider prepare epoch");
    let deadline = host_deadline(start.deadline_ns)?;
    let request = match start.request_start() {
        Ok(request) => request,
        Err(error) if start.saved_calculator.is_some() => {
            let code = ReplyRole::SavedCalculator.failure_code(WireAuthority::AwaitingLive, &error);
            send_frame(
                &mut stream,
                FAILURE,
                if code == "limit-exceeded" {
                    code
                } else {
                    "invalid"
                }
                .as_bytes(),
                deadline.min(Instant::now() + FRAME_TIMEOUT),
            )?;
            return Ok(None);
        }
        Err(error) if error.is::<OriginalJobDispatchLedgerError>() => {
            send_frame(
                &mut stream,
                FAILURE,
                job_dispatch_status_failure(WireAuthority::AwaitingLive, &error).as_bytes(),
                deadline.min(Instant::now() + FRAME_TIMEOUT),
            )?;
            return Ok(None);
        }
        Err(error) if error.is::<OriginalScheduledLedgerError>() => {
            send_frame(
                &mut stream,
                FAILURE,
                scheduled_source_ledger_failure(WireAuthority::AwaitingLive, &error).as_bytes(),
                deadline.min(Instant::now() + FRAME_TIMEOUT),
            )?;
            return Ok(None);
        }
        Err(error)
            if (start.conversation_title_update.is_some()
                || start.provider_remote_publication.is_some()
                || start.provider_model_access_publication.is_some()
                || start.model_access_effect_validation.is_some()
                || start.provider_public_prepare.is_some()
                || start.ui_settings_view.is_some()
                || start.conversation_complete.is_some()
                || start.mcp_gateway.is_some()
                || start.media_inspect.is_some()
                || start.file_list.is_some()
                || start.file_read.is_some()
                || start.file_search.is_some()
                || start.model_access_projection.is_some()
                || start.workflow_messages.is_some()
                || start.shell_policy.is_some())
                && error.is::<SavedOrchestrationStepError>() =>
        {
            let reply = if start.conversation_title_update.is_some() {
                ReplyRole::ConversationTitleUpdate
            } else if start.provider_remote_publication.is_some() {
                ReplyRole::ProviderRemotePublication
            } else if start.provider_model_access_publication.is_some() {
                ReplyRole::ProviderModelAccessPublication
            } else if start.model_access_effect_validation.is_some() {
                ReplyRole::ModelAccessEffectValidation
            } else if start.provider_public_prepare.is_some() {
                ReplyRole::ProviderPublicPrepare
            } else if start.ui_settings_view.is_some() {
                ReplyRole::UiSettingsView
            } else if start.model_access_projection.is_some() {
                ReplyRole::ModelAccessProjection
            } else if let Some(media) = start.media_inspect.as_ref() {
                ReplyRole::MediaInspect(media.phase)
            } else if start.file_list.is_some() {
                ReplyRole::FileList
            } else if start.file_read.is_some() {
                ReplyRole::FileRead
            } else if start.file_search.is_some() {
                ReplyRole::FileSearch
            } else if start.mcp_gateway.is_some() {
                ReplyRole::McpGateway
            } else if start.workflow_messages.is_some() {
                ReplyRole::WorkflowMessages
            } else if start.shell_policy.is_some() {
                ReplyRole::ShellPolicy
            } else {
                ReplyRole::ConversationComplete
            };
            send_frame(
                &mut stream,
                FAILURE,
                reply
                    .failure_code(WireAuthority::AwaitingLive, &error)
                    .as_bytes(),
                deadline.min(Instant::now() + FRAME_TIMEOUT),
            )?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let needs_active_host = operation_needs_active_host(&request);
    let identity = ExecutionProfileIdentity::new(
        start.identity.profile_id,
        start.identity.profile_revision,
        start.identity.activation_id,
        start.identity.plan_digest,
    )?;
    let manager = app
        .try_state::<Arc<ApplicationProcessManager>>()
        .context("native Provider preparation Application manager is unavailable")?
        .inner()
        .clone();
    let Some(candidate) = manager.admitted_provider_prepare(&identity)? else {
        // An absent or stale admission cannot authorize fallback for an active Host operation.
        let (tag, payload): (u8, &[u8]) = if needs_active_host {
            (FAILURE, b"unavailable")
        } else {
            (INAPPLICABLE, &[])
        };
        send_frame(
            &mut stream,
            tag,
            payload,
            deadline.min(Instant::now() + FRAME_TIMEOUT),
        )?;
        return Ok(None);
    };
    manager.require_provider_prepare_peer(&identity, &peer)?;
    ensure!(
        candidate.matches_process(&peer),
        "Provider prepare peer differs from the admitted launch"
    );
    let matches_runtime = candidate.matches_runtime_instance(&start.runtime_instance);
    if candidate.verified_source().security_epoch != start.security_epoch
        || (needs_active_host && !matches_runtime)
    {
        send_frame(
            &mut stream,
            FAILURE,
            b"unavailable",
            deadline.min(Instant::now() + FRAME_TIMEOUT),
        )?;
        return Ok(None);
    }
    manager.require_provider_prepare_admission(&candidate)?;
    if let RequestStart::SavedLocalChat(chat) = &request {
        if let Err(code) = chat.validate() {
            send_frame(
                &mut stream,
                FAILURE,
                code.as_bytes(),
                deadline.min(Instant::now() + FRAME_TIMEOUT),
            )?;
            return Ok(None);
        }
    }
    if !matches_runtime || !request.has_launch_proof(candidate.verified_source()) {
        request.reject_missing_launch_proof(
            &mut stream,
            deadline.min(Instant::now() + FRAME_TIMEOUT),
        )?;
        return Ok(None);
    }
    Ok(Some(AdmittedConnection {
        stream,
        request,
        manager,
        candidate,
        deadline,
    }))
}

/// A managed Host connection authenticated against its current launch.
pub(crate) struct AdmittedConnection {
    stream: UnixStream,
    request: RequestStart,
    manager: Arc<ApplicationProcessManager>,
    candidate: Arc<ProviderPrepareListener>,
    deadline: Instant,
}

impl AdmittedConnection {
    /// Return whether the exchange owns the saved local chat transport.
    pub(crate) fn is_saved_local_chat(&self) -> bool {
        matches!(self.request, RequestStart::SavedLocalChat(_))
    }

    /// Reject an authenticated exchange before accepting any body.
    pub(crate) fn reject_unavailable(mut self) -> Result<()> {
        send_frame(
            &mut self.stream,
            FAILURE,
            b"unavailable",
            self.deadline.min(Instant::now() + FRAME_TIMEOUT),
        )
    }

    /// Complete the admitted Registry exchange.
    pub(crate) fn run(self, app: &AppHandle) -> Result<()> {
        if self.is_saved_local_chat()
            && self
                .manager
                .require_provider_prepare_admission(&self.candidate)
                .is_err()
        {
            return self.reject_unavailable();
        }
        let Self {
            mut stream,
            request,
            manager,
            candidate,
            deadline,
        } = self;
        let operation = match request {
            RequestStart::Inline(operation) => operation,
            RequestStart::ConversationTitleUpdate { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ConversationTitleUpdate,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ConversationTitleUpdate {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ProviderRemotePublication { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ProviderRemotePublication,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ProviderRemotePublication {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ProviderModelAccessPublication { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ProviderModelAccessPublication,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ProviderModelAccessPublication {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ModelAccessEffectValidation { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ModelAccessEffectValidation,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ModelAccessEffectValidation {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ProviderPublicPrepare { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ProviderPublicPrepare,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ProviderPublicPrepare {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::SavedInput(SavedInputStart {
                caller,
                mode,
                input_bytes,
            }) => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::SavedInput(mode),
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::SavedInput {
                        caller,
                        mode,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ScheduledSourceLedger(ScheduledSourceLedgerStart {
                caller,
                operation,
                input_bytes,
            }) => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ScheduledSourceLedger(operation),
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ScheduledSourceLedger {
                        caller,
                        operation,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::JobDispatchStatus(JobDispatchStatusStart {
                operation,
                input_bytes,
            }) => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::JobDispatchStatus(operation),
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::JobDispatchStatus {
                        operation,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::SavedCalculator(SavedCalculatorStart { input_bytes, phase, caller }) => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    saved_calculator_reply_role(phase),
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::SavedCalculator {
                        phase,
                        caller,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::SavedOrchestration {
                caller,
                input_bytes,
                calendar_source,
            } => {
                let body_deadline = deadline.min(Instant::now() + FRAME_TIMEOUT);
                let Some(input) =
                    receive_orchestration_input(&mut stream, input_bytes, body_deadline)?
                else {
                    return send_frame(&mut stream, FAILURE, b"cancelled", body_deadline);
                };
                NativeRegistryRequest::SavedOrchestration {
                    caller,
                    calendar_source,
                    input,
                }
            }
            RequestStart::ApplicationPresentation { role, input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ApplicationPresentation,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ApplicationPresentation {
                        role,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::UiSettingsView { role, input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::UiSettingsView,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::UiSettingsView {
                        role,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ConversationComplete { phase, input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ConversationComplete,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ConversationComplete {
                        phase,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::McpGateway { phase, input_bytes } => {
                let connection =
                    Connection::new(manager, candidate, stream, deadline, ReplyRole::McpGateway);
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::McpGateway {
                        phase,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::MediaInspect {
                phase,
                input_bytes,
                workspace,
            } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::MediaInspect(phase),
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::MediaInspect {
                        phase,
                        input_bytes,
                        workspace,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::FileList {
                input_bytes,
                recursive,
                workspace,
            } => {
                let connection =
                    Connection::new(manager, candidate, stream, deadline, ReplyRole::FileList);
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::FileList {
                        input_bytes,
                        recursive,
                        workspace,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::FileRead {
                input_bytes,
                workspace,
            } => {
                let connection =
                    Connection::new(manager, candidate, stream, deadline, ReplyRole::FileRead);
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::FileRead {
                        input_bytes,
                        workspace,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::FileSearch {
                input_bytes,
                workspace,
            } => {
                let connection =
                    Connection::new(manager, candidate, stream, deadline, ReplyRole::FileSearch);
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::FileSearch {
                        input_bytes,
                        workspace,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::WorkflowMessages { input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::WorkflowMessages,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::WorkflowMessages {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ShellPolicy { input_bytes } => {
                let connection =
                    Connection::new(manager, candidate, stream, deadline, ReplyRole::ShellPolicy);
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ShellPolicy {
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::ModelAccessProjection { phase, input_bytes } => {
                let connection = Connection::new(
                    manager,
                    candidate,
                    stream,
                    deadline,
                    ReplyRole::ModelAccessProjection,
                );
                let input_connection = Arc::clone(&connection);
                return connection.run(
                    app,
                    NativeRegistryRequest::ModelAccessProjection {
                        phase,
                        input_bytes,
                        receive_input: Box::new(move |deadline| {
                            input_connection.receive_funded_input(input_bytes, deadline)
                        }),
                    },
                );
            }
            RequestStart::AiGatewayData {
                operation,
                input_bytes,
            } => {
                let body_deadline = deadline.min(Instant::now() + FRAME_TIMEOUT);
                let Some(input) =
                    receive_orchestration_input(&mut stream, input_bytes, body_deadline)?
                else {
                    return send_frame(&mut stream, FAILURE, b"cancelled", body_deadline);
                };
                NativeRegistryRequest::AiGatewayData { operation, input }
            }
            RequestStart::SavedLocalChat(chat) => {
                let body_deadline = deadline.min(Instant::now() + FRAME_TIMEOUT);
                let Some(input) =
                    receive_saved_local_chat_input(&mut stream, chat.input_bytes, body_deadline)?
                else {
                    return Ok(());
                };
                NativeRegistryRequest::SavedLocalChat {
                    role: chat.role,
                    connection_id: chat.connection_id,
                    record_revision: chat.record_revision,
                    endpoint: chat.endpoint,
                    input,
                    project_response: chat.project_response,
                    compile_request: chat.compile_request,
                    compile_policy: chat.compile_policy,
                }
            }
        };
        let reply = reply_role_for_request(&operation);
        Connection::new(manager, candidate, stream, deadline, reply).run(app, operation)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplyRole {
    ConversationTitleUpdate,
    ProviderRemotePublication,
    ProviderModelAccessPublication,
    ModelAccessEffectValidation,
    Provider,
    ProviderPublicPrepare,
    ModelList,
    ProviderSnapshot,
    ModelAccessProjection,
    ModelSave,
    UiModelState(UiModelStateMethod),
    UiPreferences,
    ConversationRead,
    ConversationConfirmation,
    ConversationAppend,
    ModelResolve,
    TurnRead,
    TurnStart(SavedTurnStartAction),
    TurnCancellation,
    GuidanceStop,
    SavedInput(SavedInputMode),
    ScheduledSourceLedger(OriginalScheduledLedgerOperation),
    JobDispatchStatus(JobDispatchStatusOperation),
    SavedCalculator,
    CalculatorEvaluation,
    CalculatorValidation,
    TurnSettlement,
    SavedOrchestration,
    ApplicationPresentation,
    UiSettingsView,
    ConversationComplete,
    McpGateway,
    MediaInspect(MediaInspectPhase),
    FileList,
    FileRead,
    FileSearch,
    WorkflowMessages,
    ShellPolicy,
    AiGatewayData,
    SavedLocalChat,
}

fn reply_role_for_request(operation: &NativeRegistryRequest) -> ReplyRole {
    match operation {
        NativeRegistryRequest::Provider { .. } => ReplyRole::Provider,
        NativeRegistryRequest::ConversationTitleUpdate { .. } => ReplyRole::ConversationTitleUpdate,
        NativeRegistryRequest::ProviderRemotePublication { .. } => {
            ReplyRole::ProviderRemotePublication
        }
        NativeRegistryRequest::ProviderModelAccessPublication { .. } => {
            ReplyRole::ProviderModelAccessPublication
        }
        NativeRegistryRequest::ProviderPublicPrepare { .. } => ReplyRole::ProviderPublicPrepare,
        NativeRegistryRequest::ModelAccessEffectValidation { .. } => {
            ReplyRole::ModelAccessEffectValidation
        }
        NativeRegistryRequest::ModelList => ReplyRole::ModelList,
        NativeRegistryRequest::ProviderSnapshot { .. } => ReplyRole::ProviderSnapshot,
        NativeRegistryRequest::ModelAccessProjection { .. } => ReplyRole::ModelAccessProjection,
        NativeRegistryRequest::ModelSave { .. } => ReplyRole::ModelSave,
        NativeRegistryRequest::UiModelState { request, .. } => {
            ReplyRole::UiModelState(if request.is_some() {
                UiModelStateMethod::Write
            } else {
                UiModelStateMethod::Read
            })
        }
        NativeRegistryRequest::UiPreferences { .. } => ReplyRole::UiPreferences,
        NativeRegistryRequest::ConversationGet { .. }
        | NativeRegistryRequest::ConversationList
        | NativeRegistryRequest::ConversationListPresentation
        | NativeRegistryRequest::LinkedConversationContext { .. }
        | NativeRegistryRequest::LinkedConversationRead { .. }
        | NativeRegistryRequest::ConversationReceipt { .. } => ReplyRole::ConversationRead,
        NativeRegistryRequest::ConversationConfirmation { .. } => {
            ReplyRole::ConversationConfirmation
        }
        NativeRegistryRequest::ConversationAppend { .. } => ReplyRole::ConversationAppend,
        NativeRegistryRequest::ModelResolve { .. } => ReplyRole::ModelResolve,
        NativeRegistryRequest::TurnRead { .. } => ReplyRole::TurnRead,
        NativeRegistryRequest::SavedInput { mode, .. } => ReplyRole::SavedInput(*mode),
        NativeRegistryRequest::ScheduledSourceLedger { operation, .. } => {
            ReplyRole::ScheduledSourceLedger(*operation)
        }
        NativeRegistryRequest::JobDispatchStatus { operation, .. } => {
            ReplyRole::JobDispatchStatus(*operation)
        }
        NativeRegistryRequest::SavedCalculator { phase, .. } => saved_calculator_reply_role(*phase),
        NativeRegistryRequest::TurnStart { action, .. } => ReplyRole::TurnStart(*action),
        NativeRegistryRequest::TurnSettlement { .. } => ReplyRole::TurnSettlement,
        NativeRegistryRequest::TurnCancellation { .. } => ReplyRole::TurnCancellation,
        NativeRegistryRequest::GuidanceStop { .. } => ReplyRole::GuidanceStop,
        NativeRegistryRequest::SavedOrchestration { .. } => ReplyRole::SavedOrchestration,
        NativeRegistryRequest::ApplicationPresentation { .. } => ReplyRole::ApplicationPresentation,
        NativeRegistryRequest::UiSettingsView { .. } => ReplyRole::UiSettingsView,
        NativeRegistryRequest::ConversationComplete { .. } => ReplyRole::ConversationComplete,
        NativeRegistryRequest::McpGateway { .. } => ReplyRole::McpGateway,
        NativeRegistryRequest::MediaInspect { phase, .. } => ReplyRole::MediaInspect(*phase),
        NativeRegistryRequest::FileList { .. } => ReplyRole::FileList,
        NativeRegistryRequest::FileRead { .. } => ReplyRole::FileRead,
        NativeRegistryRequest::FileSearch { .. } => ReplyRole::FileSearch,
        NativeRegistryRequest::WorkflowMessages { .. } => ReplyRole::WorkflowMessages,
        NativeRegistryRequest::ShellPolicy { .. } => ReplyRole::ShellPolicy,
        NativeRegistryRequest::AiGatewayData { .. } => ReplyRole::AiGatewayData,
        NativeRegistryRequest::SavedLocalChat { .. } => ReplyRole::SavedLocalChat,
    }
}

fn saved_calculator_reply_role(phase: SavedCalculatorPhase) -> ReplyRole {
    match phase {
        SavedCalculatorPhase::Settle => ReplyRole::SavedCalculator,
        SavedCalculatorPhase::Evaluate => ReplyRole::CalculatorEvaluation,
        SavedCalculatorPhase::Validate => ReplyRole::CalculatorValidation,
    }
}

fn conversation_title_source_code(code: &str) -> Option<&'static str> {
    match code {
        "conversation-title-request-invalid"
        | "conversation-title-identifier-invalid"
        | "conversation-title-context-link-invalid"
        | "conversation-title-context-identity-invalid"
        | "conversation-title-context-parent-differs"
        | "conversation-title-self-parent"
        | "conversation-title-document-invalid"
        | "conversation-title-source-value-error" => Some("conversation-title-source-value-error"),
        "conversation-title-target-missing"
        | "conversation-title-parent-missing"
        | "conversation-title-source-not-found" => Some("conversation-title-source-not-found"),
        "conversation-title-revision-stale" | "conversation-title-source-conflict" => {
            Some("conversation-title-source-conflict")
        }
        "conversation-title-source-failure" => Some("conversation-title-source-failure"),
        _ => None,
    }
}

impl ReplyRole {
    fn uses_funded_input(self) -> bool {
        matches!(
            self,
            Self::ConversationTitleUpdate
                | Self::ProviderRemotePublication
                | Self::ProviderModelAccessPublication
                | Self::ModelAccessEffectValidation
                | Self::ProviderPublicPrepare
                | Self::ApplicationPresentation
                | Self::UiSettingsView
                | Self::ConversationComplete
                | Self::McpGateway
                | Self::MediaInspect(_)
                | Self::FileList
                | Self::FileRead
                | Self::FileSearch
                | Self::WorkflowMessages
                | Self::ShellPolicy
                | Self::ModelAccessProjection
                | Self::SavedInput(_)
                | Self::ScheduledSourceLedger(_)
                | Self::JobDispatchStatus(_)
                | Self::SavedCalculator
                | Self::CalculatorEvaluation
                | Self::CalculatorValidation
        )
    }

    fn effect_check(self) -> Option<AuthorityCheck> {
        if self == Self::SavedLocalChat {
            Some(AuthorityCheck::Dispatch)
        } else if self.permits_publication() {
            Some(AuthorityCheck::Publication)
        } else {
            None
        }
    }

    fn permits_publication(self) -> bool {
        if let Self::JobDispatchStatus(operation) = self {
            return operation == JobDispatchStatusOperation::Settle;
        }
        if let Self::ScheduledSourceLedger(operation) = self {
            return operation.permits_write();
        }
        self.uses_conversation_publication()
            || matches!(
                self,
                Self::ConversationTitleUpdate
                    | Self::ProviderRemotePublication
                    | Self::ProviderModelAccessPublication
                    | Self::ModelSave
                    | Self::UiModelState(UiModelStateMethod::Write)
                    | Self::UiPreferences
                    | Self::TurnStart(_)
                    | Self::TurnSettlement
                    | Self::TurnCancellation
                    | Self::GuidanceStop
                    | Self::SavedInput(SavedInputMode::Bind)
                    | Self::SavedCalculator
            )
    }

    fn uses_conversation_publication(self) -> bool {
        matches!(
            self,
            Self::ConversationConfirmation | Self::ConversationAppend
        )
    }

    fn reports_uncertain_publication(self) -> bool {
        self.uses_conversation_publication()
            || matches!(
                self,
                Self::ConversationTitleUpdate
                    | Self::ProviderRemotePublication
                    | Self::ProviderModelAccessPublication
                    | Self::ScheduledSourceLedger(_)
                    | Self::UiModelState(UiModelStateMethod::Write)
                    | Self::UiPreferences
                    | Self::JobDispatchStatus(_)
                    | Self::SavedCalculator
                    | Self::TurnCancellation
                    | Self::GuidanceStop
            )
    }

    fn result_limit(self, authority: WireAuthority) -> (usize, &'static str) {
        match self {
            Self::ConversationTitleUpdate => (
                NativeRegistryRequest::CONVERSATION_TITLE_REPLY_LIMIT,
                if authority == WireAuthority::PublicationPermitted {
                    "publication-unconfirmed"
                } else {
                    "limit-exceeded"
                },
            ),
            Self::ProviderRemotePublication => (
                NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED.len(),
                if authority == WireAuthority::PublicationPermitted {
                    "publication-unconfirmed"
                } else {
                    "limit-exceeded"
                },
            ),
            Self::ProviderModelAccessPublication => (
                NativeRegistryRequest::MODEL_ACCESS_PUBLICATION_REPLY_LIMIT,
                if authority == WireAuthority::PublicationPermitted {
                    "publication-unconfirmed"
                } else {
                    "limit-exceeded"
                },
            ),
            Self::ModelAccessEffectValidation => (
                NativeRegistryRequest::MODEL_ACCESS_EFFECT_VALID.len(),
                "limit-exceeded",
            ),
            Self::Provider | Self::ProviderPublicPrepare => (JSON_LIMIT, "limit-exceeded"),
            Self::ModelList => (MODEL_RESULT_LIMIT, "legacy-read-required"),
            Self::ProviderSnapshot | Self::ModelAccessProjection => (
                PROVIDER_SNAPSHOT_REPLY_LIMIT,
                provider_snapshot_fallback(authority),
            ),
            Self::ModelSave => (MODEL_RESULT_LIMIT, "limit-exceeded"),
            Self::UiModelState(_) => (
                MODEL_RESULT_LIMIT,
                ui_model_state_failure_code(authority, "limit-exceeded"),
            ),
            Self::UiPreferences => (
                UI_PREFERENCES_RESULT_LIMIT,
                ui_preferences_failure_code(authority, "limit-exceeded"),
            ),
            Self::ConversationRead => (CONVERSATION_READ_REPLY_LIMIT, "legacy-read-required"),
            Self::ConversationConfirmation => (
                CONVERSATION_CONFIRMATION_LIMIT,
                conversation_publication_fallback(authority),
            ),
            Self::ConversationAppend => (
                CONVERSATION_APPEND_LIMIT,
                conversation_publication_fallback(authority),
            ),
            Self::ModelResolve => (MODEL_RESOLVE_REPLY_LIMIT, "legacy-read-required"),
            Self::TurnRead => (TURN_READ_REPLY_LIMIT, "limit-exceeded"),
            Self::SavedInput(_) => (SAVED_INPUT_FRAME_LIMIT, "limit-exceeded"),
            Self::ScheduledSourceLedger(_) | Self::JobDispatchStatus(_) => (
                if matches!(self, Self::JobDispatchStatus(_)) {
                    JOB_DISPATCH_STATUS_REPLY_LIMIT
                } else {
                    SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT
                },
                if authority == WireAuthority::PublicationPermitted {
                    "publication-unconfirmed"
                } else {
                    "limit-exceeded"
                },
            ),
            Self::SavedCalculator => (
                saved_calculator::REPLY_LIMIT,
                if authority == WireAuthority::PublicationPermitted {
                    "publication-unconfirmed"
                } else {
                    "limit-exceeded"
                },
            ),
            Self::CalculatorEvaluation => (saved_calculator::REPLY_LIMIT, "limit-exceeded"),
            Self::CalculatorValidation => {
                (saved_calculator::VALIDATION_REPLY_LIMIT, "limit-exceeded")
            }
            Self::SavedOrchestration => (SAVED_ORCHESTRATION_FRAME_LIMIT, "limit-exceeded"),
            Self::ApplicationPresentation => {
                (APPLICATION_PRESENTATION_RESULT_LIMIT, "limit-exceeded")
            }
            Self::UiSettingsView => (UI_SETTINGS_VIEW_RESULT_LIMIT, "limit-exceeded"),
            Self::ConversationComplete => (CONVERSATION_COMPLETE_RESULT_LIMIT, "limit-exceeded"),
            Self::McpGateway => (MCP_GATEWAY_RESULT_LIMIT, "limit-exceeded"),
            Self::MediaInspect(phase) => (phase.output_limit(), "limit-exceeded"),
            Self::FileList => (FILE_LIST_REPLY_LIMIT, "limit-exceeded"),
            Self::FileRead => (FILE_READ_REPLY_LIMIT, "limit-exceeded"),
            Self::FileSearch => (FILE_SEARCH_REPLY_LIMIT, "limit-exceeded"),
            Self::WorkflowMessages => (WORKFLOW_MESSAGES_FRAME_LIMIT, "limit-exceeded"),
            Self::ShellPolicy => (SHELL_POLICY_FRAME_LIMIT, "limit-exceeded"),
            Self::AiGatewayData => (AI_GATEWAY_DATA_LIMIT, "limit-exceeded"),
            Self::SavedLocalChat => (LEGACY_LOCAL_CHAT_RESPONSE_LIMIT, "invalid-response"),
            Self::TurnStart(_) if authority == WireAuthority::PublicationPermitted => {
                (TURN_START_REPLY_LIMIT, "unavailable")
            }
            Self::TurnStart(_) => (TURN_START_REPLY_LIMIT, "limit-exceeded"),
            Self::TurnSettlement if authority == WireAuthority::PublicationPermitted => {
                (TURN_SETTLEMENT_RESULT_LIMIT, "unavailable")
            }
            Self::TurnSettlement => (TURN_SETTLEMENT_RESULT_LIMIT, "limit-exceeded"),
            Self::TurnCancellation if authority == WireAuthority::PublicationPermitted => {
                (TURN_SETTLEMENT_RESULT_LIMIT, "publication-unconfirmed")
            }
            Self::TurnCancellation => (TURN_SETTLEMENT_RESULT_LIMIT, "limit-exceeded"),
            Self::GuidanceStop if authority == WireAuthority::PublicationPermitted => {
                (GUIDANCE_STOP_RESULT_LIMIT, "publication-unconfirmed")
            }
            Self::GuidanceStop => (GUIDANCE_STOP_RESULT_LIMIT, "limit-exceeded"),
        }
    }

    fn failure_code(self, authority: WireAuthority, error: &anyhow::Error) -> &'static str {
        if self == Self::ConversationTitleUpdate {
            if authority == WireAuthority::PublicationPermitted {
                // This origin is minted only by the original replacement call.
                // The terminal result reaches this path only after physical join
                // and the issuing Host's final live recheck. Other failures,
                // including post-replace binding checks, remain uncertain.
                return if matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ConversationTitleReportedReplacement(_))
                ) {
                    "conversation-title-replacement-reported-error"
                } else {
                    "publication-unconfirmed"
                };
            }
            if authority == WireAuthority::Live {
                if NativeRegistryRequest::conversation_title_needs_original_owner(error) {
                    return "conversation-title-preclock-owner-required";
                }
                if let Some(NativeArtifactError::ConversationRegistryRejected(rejected)) =
                    error.downcast_ref::<NativeArtifactError>()
                {
                    if let Some(code) = rejected
                        .conversation_title_update_code()
                        .and_then(conversation_title_source_code)
                    {
                        return code;
                    }
                }
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    code @ ("invalid" | "limit-exceeded" | "cancelled" | "denied") => code,
                    _ => "unavailable",
                },
            };
        }
        if self == Self::ProviderRemotePublication {
            if authority == WireAuthority::PublicationPermitted {
                return "publication-unconfirmed";
            }
            if authority == WireAuthority::Live {
                if NativeRegistryRequest::remote_publication_needs_original_owner(error) {
                    return "provider-remote-publication-preclock-owner-required";
                }
                if let Some(NativeArtifactError::ProviderRejected(rejected)) =
                    error.downcast_ref::<NativeArtifactError>()
                {
                    if let Some(code) = rejected.remote_provider_publication_code() {
                        return code;
                    }
                }
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    code @ ("invalid" | "limit-exceeded" | "cancelled" | "denied") => code,
                    _ => "unavailable",
                },
            };
        }
        if self == Self::ModelAccessEffectValidation {
            if authority == WireAuthority::Live {
                if let Some(NativeArtifactError::ProviderRejected(rejected)) =
                    error.downcast_ref::<NativeArtifactError>()
                {
                    if let Some(code) = rejected.model_access_effect_code() {
                        return code;
                    }
                }
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    code @ ("invalid" | "limit-exceeded" | "cancelled" | "denied") => code,
                    _ => "unavailable",
                },
            };
        }
        if self == Self::ProviderModelAccessPublication {
            if authority == WireAuthority::PublicationPermitted {
                return if matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ProviderModelAccessReportedReplacement(
                        _
                    ))
                ) {
                    "provider-model-access-publication-replacement-reported-error"
                } else {
                    "publication-unconfirmed"
                };
            }
            if authority == WireAuthority::Live {
                if NativeRegistryRequest::model_access_publication_needs_original_owner(error) {
                    return "provider-model-access-publication-preclock-owner-required";
                }
                if let Some(NativeArtifactError::ProviderRejected(rejected)) =
                    error.downcast_ref::<NativeArtifactError>()
                {
                    if let Some(code) = rejected.model_access_publication_code() {
                        return code;
                    }
                }
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    code @ ("invalid" | "limit-exceeded" | "cancelled" | "denied") => code,
                    _ => "unavailable",
                },
            };
        }
        if self == Self::ProviderPublicPrepare {
            if authority == WireAuthority::Live {
                if let Some(NativeArtifactError::ProviderRejected(rejected)) =
                    error.downcast_ref::<NativeArtifactError>()
                {
                    if let Some(code) = rejected.public_prepare_code() {
                        return code;
                    }
                }
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    "legacy-read-required" if authority != WireAuthority::Live => "unavailable",
                    code => code,
                },
            };
        }
        if self == Self::UiPreferences {
            use OriginalUiPreferencesRejected as Rejection;
            let code = match error.downcast_ref::<Rejection>() {
                Some(Rejection::Corrupt) => "settings-corrupt",
                Some(Rejection::Invalid) => "invalid",
                Some(Rejection::Denied) => "denied",
                Some(Rejection::Conflict) => "conflict",
                Some(Rejection::RequiresLegacyCodec) => "legacy-read-required",
                None => match failure_code(error) {
                    "legacy-read-required" => "unavailable",
                    code => code,
                },
            };
            return ui_preferences_failure_code(authority, code);
        }
        if matches!(self, Self::UiModelState(_)) {
            let code = if error.is::<OriginalUiModelStateRequiresLegacy>() {
                "legacy-read-required"
            } else if error.is::<OriginalUiModelStateCorrupt>() {
                if authority == WireAuthority::Live {
                    "settings-corrupt"
                } else {
                    "unavailable"
                }
            } else {
                match error.downcast_ref::<OriginalUiModelStateRejected>() {
                    Some(OriginalUiModelStateRejected::Invalid) => "invalid",
                    Some(OriginalUiModelStateRejected::Denied) => "denied",
                    Some(OriginalUiModelStateRejected::Conflict) => "conflict",
                    None => failure_code(error),
                }
            };
            return ui_model_state_failure_code(authority, code);
        }
        if matches!(self, Self::JobDispatchStatus(_)) {
            return job_dispatch_status_failure(authority, error);
        }
        if self == Self::SavedCalculator {
            if authority == WireAuthority::PublicationPermitted {
                return "publication-unconfirmed";
            }
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    code @ ("invalid" | "limit-exceeded" | "cancelled" | "denied") => code,
                    _ => "unavailable",
                },
            };
        }
        if matches!(self, Self::ScheduledSourceLedger(_)) {
            return scheduled_source_ledger_failure(authority, error);
        }
        if matches!(self, Self::ProviderSnapshot | Self::ModelAccessProjection) {
            return if error.is::<ProviderSnapshotRequiresLegacyRead>() {
                provider_snapshot_fallback(authority)
            } else {
                match (self, error.downcast_ref::<SavedOrchestrationStepError>()) {
                    (Self::ModelAccessProjection, Some(SavedOrchestrationStepError::Invalid)) => {
                        "invalid"
                    }
                    (Self::ModelAccessProjection, Some(SavedOrchestrationStepError::Capacity)) => {
                        "limit-exceeded"
                    }
                    _ => match failure_code(error) {
                        "legacy-read-required" => "unavailable",
                        code => code,
                    },
                }
            };
        }

        if self == Self::SavedLocalChat {
            if let Some(error) = error.downcast_ref::<OriginalLocalChatPolicyError>() {
                return match (authority, error) {
                    (WireAuthority::PublicationPermitted, _) => "unavailable",
                    (_, OriginalLocalChatPolicyError::Denied) => "policy-model-denied",
                    (_, OriginalLocalChatPolicyError::Model) => "policy-model-invalid",
                    (_, OriginalLocalChatPolicyError::Parameters) => "policy-parameters-invalid",
                };
            }
            if authority != WireAuthority::PublicationPermitted
                && error.is::<SavedLocalChatRequiresLegacyRequest>()
            {
                return "legacy-request";
            }
            use LegacyLocalChatHttpError as Transport;
            use LegacyLocalChatSourceError as Source;
            return match error.downcast_ref::<OriginalLocalChatError>() {
                Some(OriginalLocalChatError::Source(Source::SelectionChanged)) => "denied",
                Some(
                    OriginalLocalChatError::Source(
                        Source::InvalidSelection | Source::InvalidDocument,
                    )
                    | OriginalLocalChatError::Transport(Transport::InvalidRequest),
                ) => "invalid",
                Some(OriginalLocalChatError::Transport(
                    Transport::Deadline | Transport::Revoked,
                )) => "cancelled",
                Some(OriginalLocalChatError::Transport(Transport::ResponseTooLarge)) => {
                    "invalid-response"
                }
                Some(OriginalLocalChatError::Transport(Transport::Capacity)) => "limit-exceeded",
                Some(
                    OriginalLocalChatError::Transport(Transport::Unavailable)
                    | OriginalLocalChatError::RegistryUnavailable,
                ) => "unavailable",
                None => match failure_code(error) {
                    code @ ("cancelled" | "denied" | "invalid" | "limit-exceeded") => code,
                    _ => "unavailable",
                },
            };
        }
        if self == Self::UiSettingsView && authority == WireAuthority::Live {
            match error.downcast_ref::<OriginalUiSettingsViewError>() {
                Some(OriginalUiSettingsViewError::Invalid) => return "invalid",
                Some(OriginalUiSettingsViewError::RequiresLegacyCodec) => {
                    return "legacy-read-required";
                }
                None => {}
            }
        }
        if self == Self::AiGatewayData
            && authority == WireAuthority::Live
            && error.is::<AiGatewayDataRequiresLegacyCodec>()
        {
            return "legacy-read-required";
        }
        if matches!(
            self,
            Self::SavedOrchestration
                | Self::ApplicationPresentation
                | Self::UiSettingsView
                | Self::ConversationComplete
                | Self::McpGateway
                | Self::MediaInspect(_)
                | Self::FileList
                | Self::FileRead
                | Self::FileSearch
                | Self::WorkflowMessages
                | Self::ShellPolicy
                | Self::AiGatewayData
        ) {
            return match error.downcast_ref::<SavedOrchestrationStepError>() {
                Some(SavedOrchestrationStepError::Invalid) => "invalid",
                Some(SavedOrchestrationStepError::Capacity) => "limit-exceeded",
                _ => match failure_code(error) {
                    "cancelled" => "cancelled",
                    "denied" => "denied",
                    "limit-exceeded" => "limit-exceeded",
                    _ => "unavailable",
                },
            };
        }
        if self.uses_conversation_publication() {
            if authority == WireAuthority::PublicationPermitted {
                return "publication-unconfirmed";
            }
            if error.is::<ConversationWriteRequiresLegacyRead>()
                || matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ConversationLimitBeforePublish)
                )
            {
                return conversation_publication_fallback(authority);
            }
            return match error.downcast_ref::<NativeArtifactError>() {
                Some(NativeArtifactError::ConversationPublicationUnconfirmed(_)) => {
                    "publication-unconfirmed"
                }
                _ => failure_code(error),
            };
        }
        if self == Self::GuidanceStop {
            if authority == WireAuthority::PublicationPermitted {
                return "publication-unconfirmed";
            }
            return saved_turn_cancellation_failure(authority, error);
        }
        if self == Self::TurnCancellation {
            return saved_turn_cancellation_failure(authority, error);
        }
        use LegacySavedTurnSettlementError as SettlementError;
        if self == Self::TurnRead {
            return match error.downcast_ref::<SettlementError>() {
                Some(SettlementError::RequiresLegacyCodec) if authority == WireAuthority::Live => {
                    "legacy-read-required"
                }
                Some(SettlementError::InvalidRequest | SettlementError::InvalidRecord) => "invalid",
                Some(SettlementError::Capacity) => "limit-exceeded",
                Some(SettlementError::Revoked) => "cancelled",
                Some(SettlementError::Storage) => "internal",
                Some(_) => "unavailable",
                None => match failure_code(error) {
                    "legacy-read-required" => "unavailable",
                    code => code,
                },
            };
        }
        if !matches!(
            self,
            Self::TurnStart(_) | Self::TurnSettlement | Self::SavedInput(_)
        ) {
            return failure_code(error);
        }
        if authority == WireAuthority::PublicationPermitted {
            return "unavailable";
        }
        let needs_legacy_codec = match self {
            Self::TurnStart(_) => error.is::<TurnStartRequiresLegacyCodec>(),
            Self::SavedInput(_) => matches!(
                error.downcast_ref::<SettlementError>(),
                Some(SettlementError::RequiresLegacyCodec)
            ),
            _ => error.is::<TurnSettlementRequiresLegacyCodec>(),
        };
        if authority == WireAuthority::Live && needs_legacy_codec {
            return "legacy-read-required";
        }
        match error.downcast_ref::<SettlementError>() {
            Some(SettlementError::Conflict) => "conflict",
            Some(
                SettlementError::InvalidRequest
                | SettlementError::InvalidRecord
                | SettlementError::InvalidReference,
            ) => "invalid",
            Some(SettlementError::NotFound) => "not-found",
            Some(SettlementError::Capacity) => "limit-exceeded",
            Some(SettlementError::Revoked) => "cancelled",
            Some(SettlementError::Storage) => "internal",
            Some(_) => "unavailable",
            None => match failure_code(error) {
                "legacy-read-required" => "unavailable",
                code => code,
            },
        }
    }

    fn recovered_ui_model_state_rejection(
        self,
        authority: WireAuthority,
        rejection: OriginalUiModelStateRecoveryRejection,
    ) -> &'static str {
        if self != Self::UiModelState(UiModelStateMethod::Write)
            || authority != WireAuthority::PublicationPermitted
        {
            return ui_model_state_failure_code(authority, "internal");
        }
        match rejection {
            OriginalUiModelStateRecoveryRejection::Conflict => "recovered-conflict",
            OriginalUiModelStateRecoveryRejection::Invalid => "recovered-invalid",
        }
    }

    fn validate_result(self, authority: WireAuthority, output: &[u8]) -> Result<(), &'static str> {
        let (limit, overflow_code) = self.result_limit(authority);
        if output.len() > limit {
            return Err(overflow_code);
        }
        if self == Self::ConversationTitleUpdate {
            if authority != WireAuthority::PublicationPermitted {
                return Err("unavailable");
            }
            return NativeRegistryRequest::validate_conversation_title_result(output)
                .map_err(|_| "publication-unconfirmed");
        }
        if self == Self::ProviderRemotePublication {
            if authority != WireAuthority::PublicationPermitted {
                return Err("unavailable");
            }
            return (output == NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED)
                .then_some(())
                .ok_or("publication-unconfirmed");
        }
        if self == Self::ProviderModelAccessPublication {
            if authority != WireAuthority::PublicationPermitted {
                return Err("unavailable");
            }
            return NativeRegistryRequest::validate_model_access_publication_reply(output)
                .map_err(|_| "publication-unconfirmed");
        }
        if self == Self::ModelAccessEffectValidation {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            return (output == NativeRegistryRequest::MODEL_ACCESS_EFFECT_VALID)
                .then_some(())
                .ok_or("internal");
        }
        if self == Self::ProviderPublicPrepare && authority != WireAuthority::Live {
            return Err("unavailable");
        }
        if let Self::UiModelState(method) = self {
            return validate_ui_model_state_result(method, authority, output, false);
        }
        if self == Self::UiPreferences {
            return Err(ui_preferences_failure_code(authority, "unavailable"));
        }
        if matches!(self, Self::MediaInspect(_)) {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            if self == Self::MediaInspect(MediaInspectPhase::StatMediaFile) {
                if output.len() != MediaInspectPhase::StatMediaFile.output_limit() || output[0] > 2
                {
                    return Err("internal");
                }
                // Every u64 size and signed i128 timestamp is lossless on this
                // fixed wire. Stat does not inherit the document read limit.
                return Ok(());
            }
            if self == Self::MediaInspect(MediaInspectPhase::ReadDocumentFile) {
                let header = output.get(..8).ok_or("internal")?;
                let initial_size = u64::from_be_bytes(header.try_into().map_err(|_| "internal")?);
                if initial_size > (MediaInspectPhase::ReadDocumentFile.output_limit() - 8) as u64 {
                    return Err("limit-exceeded");
                }
                // The original single read may be short, including zero bytes.
                // Its binary payload is independent of the initial fstat size.
                return Ok(());
            }
            if output.is_empty() {
                return Err("unavailable");
            }
            std::str::from_utf8(output).map_err(|_| "internal")?;
            // The Python owner validates JSON shape and numeric finiteness.
            // Keep the media document opaque here to preserve large numbers.
            return Ok(());
        }
        if self == Self::FileList {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            validate_file_list_reply(output)?;
            return Ok(());
        }
        if self == Self::FileRead {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            validate_file_read_reply(output)?;
            return Ok(());
        }
        if self == Self::FileSearch {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            validate_file_search_reply(output)?;
            return Ok(());
        }
        if self == Self::SavedCalculator {
            return validate_saved_calculator_reply(authority, output);
        }
        if matches!(self, Self::CalculatorEvaluation | Self::CalculatorValidation) {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            let valid = if self == Self::CalculatorValidation {
                saved_calculator::valid_validation_reply(output)
            } else {
                saved_calculator::valid_evaluation_reply(output)
            };
            return valid.then_some(()).ok_or("internal");
        }
        if let Self::JobDispatchStatus(operation) = self {
            if authority == WireAuthority::AwaitingLive
                || (operation == JobDispatchStatusOperation::Read
                    && authority != WireAuthority::Live)
                || (operation == JobDispatchStatusOperation::Settle
                    && authority != WireAuthority::PublicationPermitted)
            {
                return Err("unavailable");
            }
            let malformed = if authority == WireAuthority::PublicationPermitted {
                "publication-unconfirmed"
            } else {
                "internal"
            };
            if let Some(encoded) = output.strip_prefix(b"{\"final\":\"") {
                if operation != JobDispatchStatusOperation::Read {
                    return Err(malformed);
                }
                let encoded = encoded.strip_suffix(b"\"}").ok_or(malformed)?;
                let encoded = std::str::from_utf8(encoded).map_err(|_| malformed)?;
                if !job_dispatch_base64_length(encoded, 256 * 1024)
                    .is_some_and(|length| length != 0)
                {
                    return Err(malformed);
                }
                return Ok(());
            }
            let row = output
                .strip_prefix(b"{\"row\":")
                .and_then(|row| row.strip_suffix(b"}"))
                .ok_or(malformed)?;
            if row != b"null" {
                let encoded = row
                    .strip_prefix(b"\"")
                    .and_then(|row| row.strip_suffix(b"\""))
                    .ok_or(malformed)?;
                let encoded = std::str::from_utf8(encoded).map_err(|_| malformed)?;
                if job_dispatch_base64_length(encoded, 256 * 1024).is_none() {
                    return Err(malformed);
                }
            }
        }
        if matches!(self, Self::ProviderSnapshot | Self::ModelAccessProjection) {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            // The owner can emit Python numeric literals outside serde_json.
            if !(output.starts_with(b"{") && output.ends_with(b"}")) {
                return Err("internal");
            }
        }
        if self == Self::SavedLocalChat && authority != WireAuthority::PublicationPermitted {
            return Err("unavailable");
        }
        if self == Self::TurnCancellation {
            if authority == WireAuthority::AwaitingLive {
                return Err("unavailable");
            }
            let malformed = if authority == WireAuthority::PublicationPermitted {
                "publication-unconfirmed"
            } else {
                "internal"
            };
            let text = std::str::from_utf8(output).map_err(|_| malformed)?;
            let raw = serde_json::from_str::<&RawValue>(text).map_err(|_| malformed)?;
            if !raw.get().trim_start().starts_with('{') {
                return Err(malformed);
            }
        }
        if self == Self::GuidanceStop {
            if authority == WireAuthority::AwaitingLive {
                return Err("unavailable");
            }
            let malformed = if authority == WireAuthority::PublicationPermitted {
                "publication-unconfirmed"
            } else {
                "internal"
            };
            let text = std::str::from_utf8(output).map_err(|_| malformed)?;
            let raw = serde_json::from_str::<&RawValue>(text).map_err(|_| malformed)?;
            if raw.get().trim() == "null" {
                return if authority == WireAuthority::Live {
                    Ok(())
                } else {
                    Err("publication-unconfirmed")
                };
            }
            if authority != WireAuthority::PublicationPermitted {
                return Err("internal");
            }
            let reply: GuidanceStopReply =
                serde_json::from_str(text).map_err(|_| "publication-unconfirmed")?;
            let _ = (reply.active_turn_id.0, reply.cancelled_guidance);
            return Ok(());
        }
        if let Self::TurnStart(action) = self {
            if authority == WireAuthority::AwaitingLive {
                return Err("unavailable");
            }
            let permitted = authority == WireAuthority::PublicationPermitted;
            let malformed = if permitted { "unavailable" } else { "internal" };
            let text = std::str::from_utf8(output).map_err(|_| malformed)?;
            if !text.trim_start().starts_with('{') {
                return Err(malformed);
            }
            let result: TurnStartReply<'_> = serde_json::from_str(text).map_err(|_| malformed)?;
            if result.claimed != (action == SavedTurnStartAction::Claim && permitted) {
                return Err(malformed);
            }
            if result.turn.get().len() > TURN_READ_REPLY_LIMIT {
                return Err(overflow_code);
            }
        }
        if let Self::SavedInput(mode) = self {
            let live = match mode {
                SavedInputMode::Restore => authority == WireAuthority::Live,
                SavedInputMode::Bind => matches!(
                    authority,
                    WireAuthority::Live | WireAuthority::PublicationPermitted
                ),
            };
            if !live {
                return Err("unavailable");
            }
            let reply: SavedInputReply<'_> =
                serde_json::from_slice(output).map_err(|_| "internal")?;
            let accepted = reply.accepted.get();
            if !(accepted.starts_with('{')
                || (mode == SavedInputMode::Restore && accepted == "null"))
            {
                return Err("internal");
            }
        }
        if let Self::ScheduledSourceLedger(operation) = self {
            match authority {
                WireAuthority::AwaitingLive => return Err("unavailable"),
                WireAuthority::PublicationPermitted if !operation.permits_write() => {
                    return Err("unavailable");
                }
                _ => {}
            }
            let malformed = if authority == WireAuthority::PublicationPermitted {
                "publication-unconfirmed"
            } else {
                "internal"
            };
            let text = std::str::from_utf8(output).map_err(|_| malformed)?;
            if !text.trim_start().starts_with('{') {
                return Err(malformed);
            }
            let reply: ScheduledSourceLedgerReply<'_> =
                serde_json::from_str(text).map_err(|_| malformed)?;
            let value = reply.value.get();
            if value.len() > SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT - 128 {
                return Err(overflow_code);
            }
            use OriginalScheduledLedgerOperation::*;
            let valid = match operation {
                Admit | RecoverSource => value.starts_with('{') || value == "null",
                BindSource | Finish => value.starts_with('{'),
                HasSource => matches!(value, "true" | "false"),
                BindDestination => value.starts_with('"'),
            };
            if !valid {
                return Err(malformed);
            }
        }
        if matches!(
            self,
            Self::TurnRead
                | Self::SavedOrchestration
                | Self::ApplicationPresentation
                | Self::UiSettingsView
                | Self::ConversationComplete
                | Self::McpGateway
                | Self::WorkflowMessages
                | Self::ShellPolicy
                | Self::AiGatewayData
        ) {
            if authority != WireAuthority::Live {
                return Err("unavailable");
            }
            let text = std::str::from_utf8(output).map_err(|_| "internal")?;
            let raw = serde_json::from_str::<&RawValue>(text).map_err(|_| "internal")?;
            if !(raw.get().starts_with('{') || (self == Self::TurnRead && raw.get() == "null")) {
                return Err("internal");
            }
        }
        Ok(())
    }
}

fn validate_saved_calculator_reply(
    authority: WireAuthority,
    output: &[u8],
) -> Result<(), &'static str> {
    if authority != WireAuthority::PublicationPermitted {
        return Err("unavailable");
    }
    const UNCONFIRMED: &str = "publication-unconfirmed";
    let reply =
        serde_json::from_slice::<SavedCalculatorReply<'_>>(output).map_err(|_| UNCONFIRMED)?;
    let (selection, operation) = reply
        .grant_id
        .strip_prefix("policy-derived-v1-")
        .and_then(|locator| locator.split_once('-'))
        .ok_or(UNCONFIRMED)?;
    for part in [selection, operation] {
        if part.len() != 64
            || !part
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(UNCONFIRMED);
        }
    }
    Digest::parse(reply.operation_capture_digest).map_err(|_| UNCONFIRMED)?;
    // Compare the fixed envelope without re-encoding or reallocating the
    // scope. Its contents use the original Authority canonical format.
    let remainder = output
        .strip_prefix(br#"{"grant_id":""#)
        .and_then(|output| output.strip_prefix(reply.grant_id.as_bytes()))
        .and_then(|output| output.strip_prefix(br#"","operation_capture_digest":""#))
        .and_then(|output| output.strip_prefix(reply.operation_capture_digest.as_bytes()))
        .and_then(|output| output.strip_prefix(br#"","scope":"#))
        .and_then(|output| output.strip_suffix(b"}"));
    if remainder != Some(reply.scope.get().as_bytes()) {
        return Err(UNCONFIRMED);
    }
    Ok(())
}

fn ui_preferences_failure_code(authority: WireAuthority, code: &'static str) -> &'static str {
    match (authority, code) {
        (WireAuthority::PublicationPermitted, _) => "publication-unconfirmed",
        (WireAuthority::AwaitingLive, "legacy-read-required" | "settings-corrupt" | "conflict") => {
            "unavailable"
        }
        (_, code) => code,
    }
}

fn ui_model_state_failure_code(authority: WireAuthority, code: &'static str) -> &'static str {
    match (authority, code) {
        (WireAuthority::PublicationPermitted, _) => "publication-unconfirmed",
        (WireAuthority::Live, "legacy-read-required" | "limit-exceeded") => "legacy-read-required",
        (WireAuthority::AwaitingLive, "legacy-read-required") => "unavailable",
        (_, code) => code,
    }
}

fn validate_ui_model_state_result(
    method: UiModelStateMethod,
    authority: WireAuthority,
    output: &[u8],
    recovered: bool,
) -> Result<(), &'static str> {
    if authority == WireAuthority::AwaitingLive {
        return Err("unavailable");
    }
    let malformed = ui_model_state_failure_code(authority, "internal");
    if recovered
        && (method != UiModelStateMethod::Write || authority != WireAuthority::PublicationPermitted)
    {
        return Err(malformed);
    }
    // The result is already bounded by the Wasm and role output budgets.
    match method {
        UiModelStateMethod::Read => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Snapshot<'a> {
                namespace: &'a str,
                revision: u64,
                #[serde(borrow)]
                values: &'a RawValue,
            }
            let state: Snapshot<'_> = serde_json::from_slice(output).map_err(|_| malformed)?;
            if authority != WireAuthority::Live
                || Digest::parse(state.namespace).is_err()
                || state.revision > MAX_SAFE_JSON_REVISION
                || !state.values.get().starts_with('{')
            {
                return Err(malformed);
            }
        }
        UiModelStateMethod::Write => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Receipt<'a> {
                kind: &'a str,
                #[serde(borrow)]
                value: &'a RawValue,
                namespace: &'a str,
                mutation_id: &'a str,
                receipt: &'a str,
                state_ref: &'a str,
                revision: u64,
                document_revision: u64,
                idempotent_replay: bool,
            }
            let result: Receipt<'_> = serde_json::from_slice(output).map_err(|_| malformed)?;
            if (!recovered && result.idempotent_replay != (authority == WireAuthority::Live))
                || !matches!(
                    result.kind,
                    "preferred_model" | "thinking_level" | "strategy_reference"
                )
                || !(result.value.get().starts_with('"')
                    || (result.kind == "strategy_reference" && result.value.get() == "null"))
                || Digest::parse(result.receipt).is_err()
                || Digest::parse(result.namespace).is_err()
                || result.state_ref.strip_prefix("tobkiri.ui.model:") != Some(result.namespace)
                || !valid_ui_model_state_identifier(result.mutation_id)
                || !(1..=MAX_SAFE_JSON_REVISION).contains(&result.revision)
                || !(1..=MAX_SAFE_JSON_REVISION).contains(&result.document_revision)
            {
                return Err(malformed);
            }
        }
    }
    Ok(())
}

fn saved_turn_cancellation_failure(
    authority: WireAuthority,
    error: &anyhow::Error,
) -> &'static str {
    use LegacySavedTurnSettlementError as CancellationError;

    match error.downcast_ref::<CancellationError>() {
        Some(CancellationError::RequiresLegacyCodec) if authority == WireAuthority::Live => {
            "legacy-read-required"
        }
        Some(CancellationError::RequiresLegacyCodec) => "unavailable",
        Some(CancellationError::Conflict) => "conflict",
        Some(
            CancellationError::InvalidRequest
            | CancellationError::InvalidRecord
            | CancellationError::InvalidReference,
        ) => "invalid",
        Some(CancellationError::NotFound) => "not-found",
        Some(CancellationError::Capacity) => "limit-exceeded",
        Some(CancellationError::Revoked) => "cancelled",
        Some(CancellationError::Storage) => "internal",
        Some(CancellationError::CommitUnconfirmed) => "publication-unconfirmed",
        None => match failure_code(error) {
            code @ ("cancelled" | "denied" | "limit-exceeded") => code,
            _ if authority == WireAuthority::PublicationPermitted => "publication-unconfirmed",
            _ => "unavailable",
        },
    }
}

fn job_dispatch_status_failure(authority: WireAuthority, error: &anyhow::Error) -> &'static str {
    if authority == WireAuthority::PublicationPermitted {
        return "publication-unconfirmed";
    }
    match error.downcast_ref::<OriginalJobDispatchLedgerError>() {
        Some(OriginalJobDispatchLedgerError::LegacyCodec) if authority == WireAuthority::Live => {
            "requires-legacy-codec"
        }
        Some(OriginalJobDispatchLedgerError::Denied) => "denied",
        Some(OriginalJobDispatchLedgerError::Capacity) => "limit-exceeded",
        Some(OriginalJobDispatchLedgerError::Unconfirmed) => "publication-unconfirmed",
        _ => match failure_code(error) {
            code @ ("cancelled" | "denied" | "limit-exceeded") => code,
            _ => "unavailable",
        },
    }
}

fn scheduled_source_ledger_failure(
    authority: WireAuthority,
    error: &anyhow::Error,
) -> &'static str {
    if authority == WireAuthority::PublicationPermitted {
        return "publication-unconfirmed";
    }
    match error.downcast_ref::<OriginalScheduledLedgerError>() {
        Some(OriginalScheduledLedgerError::Invalid) => "invalid",
        Some(OriginalScheduledLedgerError::Denied) => "denied",
        Some(OriginalScheduledLedgerError::Capacity) => "limit-exceeded",
        _ => match failure_code(error) {
            code @ ("cancelled" | "denied" | "limit-exceeded") => code,
            _ => "unavailable",
        },
    }
}

fn provider_snapshot_fallback(authority: WireAuthority) -> &'static str {
    match authority {
        WireAuthority::Live => "legacy-read-required",
        _ => "unavailable",
    }
}

fn conversation_publication_fallback(authority: WireAuthority) -> &'static str {
    match authority {
        WireAuthority::AwaitingLive => "unavailable",
        WireAuthority::Live => "requires-legacy-read",
        WireAuthority::PublicationPermitted => "publication-unconfirmed",
    }
}

struct Connection {
    manager: Arc<ApplicationProcessManager>,
    candidate: Arc<ProviderPrepareListener>,
    // The worker's authorization checks and the idle actor share one reader.
    wire: Mutex<Wire>,
    deadline: Arc<ProviderPrepareDeadline>,
    reply: ReplyRole,
}

struct Wire {
    stream: UnixStream,
    stop: Option<Stop>,
    authority: WireAuthority,
    funded_input_received: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireAuthority {
    AwaitingLive,
    Live,
    PublicationPermitted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthorityCheck {
    Live,
    Publication,
    Dispatch,
}

impl Connection {
    fn new(
        manager: Arc<ApplicationProcessManager>,
        candidate: Arc<ProviderPrepareListener>,
        stream: UnixStream,
        deadline: Instant,
        reply: ReplyRole,
    ) -> Arc<Self> {
        Arc::new(Self {
            manager,
            candidate,
            wire: Mutex::new(Wire::new(stream)),
            deadline: Arc::new(ProviderPrepareDeadline::new(deadline)),
            reply,
        })
    }

    fn run(self: &Arc<Self>, app: &AppHandle, operation: NativeRegistryRequest) -> Result<()> {
        let ui_preferences_ack = match &operation {
            NativeRegistryRequest::UiPreferences { request } => {
                UiPreferencesAcknowledgement::from_request(request)
            }
            _ => None,
        };
        // The component classifies invalid patches, but only a request with
        // a representable acknowledgement may ever obtain a write permit.
        let can_acknowledge =
            self.reply != ReplyRole::UiPreferences || ui_preferences_ack.is_some();
        let check_connection = Arc::clone(self);
        let publish_permit = self.reply.effect_check().map(|check| {
            let connection = Arc::clone(self);
            Arc::new(move || {
                ensure!(
                    can_acknowledge,
                    "invalid UI Preferences acknowledgement expectation"
                );
                connection.authorize(check)
            }) as Arc<dyn Fn() -> Result<()> + Send + Sync>
        });
        let pending = match start_provider_prepare(
            app,
            Arc::clone(&self.candidate),
            operation,
            Arc::clone(&self.deadline),
            Arc::new(move || check_connection.check_current()),
            publish_permit,
        ) {
            Ok(pending) => pending,
            Err(error) => {
                return self.send_failure(
                    self.reply.failure_code(WireAuthority::AwaitingLive, &error),
                    self.deadline.current(),
                )
            }
        };
        self.finish(pending, ui_preferences_ack)
    }

    fn receive_funded_input(&self, input_bytes: usize, deadline: Instant) -> Result<Vec<u8>> {
        let mut wire = self.lock_wire()?;
        self.checkpoint(&mut wire)?;
        let input =
            wire.receive_funded_input(input_bytes, deadline.min(Instant::now() + FRAME_TIMEOUT))?;
        self.checkpoint(&mut wire)?;
        Ok(input)
    }

    fn checkpoint(&self, wire: &mut Wire) -> Result<()> {
        if let Some(stop) = wire.stop {
            return Err(stop.as_error());
        }
        if Instant::now() >= self.deadline.current() {
            wire.stop = Some(Stop::Deadline);
            return Err(Stop::Deadline.as_error());
        }
        if self
            .manager
            .require_provider_prepare_admission(&self.candidate)
            .is_err()
        {
            wire.stop = Some(Stop::Unavailable);
            return Err(Stop::Unavailable.as_error());
        }
        Ok(())
    }

    fn check_current(&self) -> Result<()> {
        self.authorize(AuthorityCheck::Live)
    }

    fn authorize(&self, check: AuthorityCheck) -> Result<()> {
        let mut wire = self.lock_wire()?;
        self.checkpoint(&mut wire)?;
        if self.reply.uses_funded_input() {
            ensure!(
                wire.funded_input_received
                    && (check == AuthorityCheck::Live
                        || (check == AuthorityCheck::Publication
                            && self.reply.permits_publication())),
                "native Registry DATA request is outside its live phase"
            );
        }
        let deadline = self.deadline.current().min(Instant::now() + FRAME_TIMEOUT);
        let result = wire.exchange_authority(check, deadline);
        if result.is_err() && wire.stop.is_none() {
            wire.stop = Some(if Instant::now() >= self.deadline.current() {
                Stop::Deadline
            } else {
                Stop::Broken
            });
        }
        result?;
        self.checkpoint(&mut wire)
    }

    fn lock_wire(&self) -> Result<std::sync::MutexGuard<'_, Wire>> {
        self.wire
            .lock()
            .map_err(|_| anyhow!("Provider prepare connection is unavailable"))
    }

    fn observe_stop(&self) -> Result<Option<Stop>> {
        match self.wire.try_lock() {
            Ok(mut wire) => {
                if self.checkpoint(&mut wire).is_ok() {
                    let deadline = self.deadline.current().min(Instant::now() + FRAME_TIMEOUT);
                    let _ = wire.check_idle(deadline);
                }
                Ok(wire.stop)
            }
            Err(TryLockError::WouldBlock) => {
                Ok((Instant::now() >= self.deadline.current()).then_some(Stop::Deadline))
            }
            Err(TryLockError::Poisoned(_)) => {
                bail!("Provider prepare connection is unavailable")
            }
        }
    }

    fn finish(
        &self,
        pending: PendingProviderPrepare,
        ui_preferences_ack: Option<UiPreferencesAcknowledgement>,
    ) -> Result<()> {
        loop {
            match self.observe_stop() {
                Ok(Some(stop)) => {
                    pending.cancel()?;
                    pending.join_until(Instant::now() + CLEANUP_WAIT)?;
                    return self.send_stopped(stop);
                }
                Ok(None) => {}
                Err(error) => {
                    pending.cancel()?;
                    pending.join_until(Instant::now() + CLEANUP_WAIT)?;
                    return Err(error);
                }
            }
            if pending.try_join()? {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }

        // finish_until makes one final CHECK against the issuing Host lease.
        // Only the physically joined worker may now yield a result to send.
        let result = pending.finish_until(self.deadline.current());
        let mut wire = self.lock_wire()?;
        let deadline = self.deadline.current().min(Instant::now() + FRAME_TIMEOUT);
        let ready = self
            .checkpoint(&mut wire)
            .and_then(|()| wire.check_idle(deadline));
        if ready.is_err() {
            let stop = wire.stop.unwrap_or(Stop::Broken);
            drop(wire);
            return self.send_stopped(stop);
        }
        match result {
            Ok(output) => {
                let (tag, body, publication, recovered) = match output {
                    RegistryResponse::Wire(body) => (PLAN, body, None, false),
                    RegistryResponse::UiModelStateRecovered(body) => {
                        ensure!(self.reply == ReplyRole::UiModelState(UiModelStateMethod::Write));
                        (PLAN, body, None, true)
                    }
                    RegistryResponse::UiModelStateRecoveredRejection(rejection) => {
                        let code = self
                            .reply
                            .recovered_ui_model_state_rejection(wire.authority, rejection);
                        return send_frame(&mut wire.stream, FAILURE, code.as_bytes(), deadline);
                    }
                    RegistryResponse::ProjectedLocalChat(body) => {
                        ensure!(self.reply == ReplyRole::SavedLocalChat);
                        (PROJECTED_LOCAL_CHAT, body, None, false)
                    }
                    RegistryResponse::LinkedConversationRead {
                        wire: body,
                        publication,
                    } => {
                        ensure!(self.reply == ReplyRole::ConversationRead);
                        (PLAN, body, Some(publication), false)
                    }
                };
                let validation = if recovered && body.as_bytes().len() <= MODEL_RESULT_LIMIT {
                    validate_ui_model_state_result(
                        UiModelStateMethod::Write,
                        wire.authority,
                        body.as_bytes(),
                        true,
                    )
                } else if self.reply == ReplyRole::UiPreferences {
                    UiPreferencesAcknowledgement::validate_reply(
                        ui_preferences_ack.as_ref(),
                        wire.authority,
                        body.as_bytes(),
                    )
                } else {
                    self.reply.validate_result(wire.authority, body.as_bytes())
                };
                match validation {
                    Ok(()) => {
                        send_frame(&mut wire.stream, tag, body.as_bytes(), deadline)?;
                        if let Some(publication) = publication {
                            publication.commit();
                        }
                        Ok(())
                    }
                    Err(code) => send_frame(&mut wire.stream, FAILURE, code.as_bytes(), deadline),
                }
            }
            Err(error) => {
                let code = self.reply.failure_code(wire.authority, &error);
                send_frame(&mut wire.stream, FAILURE, code.as_bytes(), deadline)
            }
        }
    }

    fn send_failure(&self, code: &str, deadline: Instant) -> Result<()> {
        let mut wire = self.lock_wire()?;
        let code = if self.reply.reports_uncertain_publication()
            && wire.authority == WireAuthority::PublicationPermitted
        {
            "publication-unconfirmed"
        } else {
            code
        };
        send_frame(
            &mut wire.stream,
            FAILURE,
            code.as_bytes(),
            deadline.min(Instant::now() + FRAME_TIMEOUT),
        )
    }

    fn send_stopped(&self, stop: Stop) -> Result<()> {
        if let Some(code) = stop.reply() {
            self.send_failure(code, Instant::now() + FRAME_TIMEOUT)?;
        }
        Ok(())
    }
}

impl Wire {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            stop: None,
            authority: WireAuthority::AwaitingLive,
            funded_input_received: false,
        }
    }

    fn receive_funded_input(&mut self, input_bytes: usize, deadline: Instant) -> Result<Vec<u8>> {
        ensure!(
            !self.funded_input_received && self.authority == WireAuthority::AwaitingLive,
            "native Registry DATA body is outside its input phase"
        );
        self.check_idle(deadline)?;
        let received = (|| {
            send_frame(&mut self.stream, BODY_READY, &[], deadline)?;
            match read_header(&mut self.stream, deadline)? {
                (CANCEL, 0) => Ok(Err(Stop::Cancelled)),
                (ORCHESTRATION_INPUT, size) if size == input_bytes => {
                    read_input_bytes(&mut self.stream, input_bytes, deadline).map(Ok)
                }
                _ => Ok(Err(Stop::Invalid)),
            }
        })();
        let stop = match received {
            Ok(Ok(input)) => {
                self.funded_input_received = true;
                return Ok(input);
            }
            Ok(Err(stop)) => stop,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut) =>
            {
                Stop::Deadline
            }
            Err(error) => {
                self.stop = Some(Stop::Broken);
                return Err(error);
            }
        };
        self.stop = Some(stop);
        Err(stop.as_error())
    }

    fn exchange_authority(&mut self, check: AuthorityCheck, deadline: Instant) -> Result<()> {
        self.check_idle(deadline)?;
        if check != AuthorityCheck::Live {
            ensure!(
                self.authority == WireAuthority::Live,
                "Registry effect is outside its live phase"
            );
        }
        let (challenge, expected) = match check {
            AuthorityCheck::Live => (CHECK, LIVE),
            AuthorityCheck::Publication => (PUBLISH_CHECK, PUBLISH_PERMIT),
            AuthorityCheck::Dispatch => (DISPATCH_CHECK, DISPATCH_PERMIT),
        };
        send_frame(&mut self.stream, challenge, &[], deadline)?;
        let header = read_header(&mut self.stream, deadline)?;
        if header == (CANCEL, 0) {
            self.stop = Some(Stop::Cancelled);
            return Err(Stop::Cancelled.as_error());
        }
        if check == AuthorityCheck::Dispatch && header != (expected, 0) {
            self.stop = Some(Stop::Invalid);
            return Err(Stop::Invalid.as_error());
        }
        ensure!(
            header == (expected, 0),
            "invalid Registry authorization frame"
        );
        if check != AuthorityCheck::Live {
            self.authority = WireAuthority::PublicationPermitted;
        } else if self.authority == WireAuthority::AwaitingLive {
            self.authority = WireAuthority::Live;
        }
        Ok(())
    }

    fn check_idle(&mut self, deadline: Instant) -> Result<()> {
        if let Some(stop) = self.stop {
            return Err(stop.as_error());
        }
        let outcome = (|| {
            if poll(&self.stream, libc::POLLIN, 0)? {
                let header = read_header(&mut self.stream, deadline)?;
                if header == (CANCEL, 0) {
                    return Ok(Some(Stop::Cancelled));
                }
                bail!("unsolicited Provider prepare frame");
            }
            Ok(None)
        })();
        self.stop = match outcome {
            Ok(stop) => stop,
            Err(_) => Some(Stop::Broken),
        };
        match self.stop {
            Some(stop) => Err(stop.as_error()),
            None => Ok(()),
        }
    }
}

fn validate_file_list_reply(output: &[u8]) -> Result<(), &'static str> {
    let count_bytes = output.get(..4).ok_or("internal")?;
    let count = u32::from_be_bytes(count_bytes.try_into().map_err(|_| "internal")?) as usize;
    if count > FILE_LIST_MAX_ROWS {
        return Err("internal");
    }
    let mut offset = 4_usize;
    for _ in 0..count {
        let length_end = offset.checked_add(4).ok_or("internal")?;
        let length_bytes = output.get(offset..length_end).ok_or("internal")?;
        let path_length =
            u32::from_be_bytes(length_bytes.try_into().map_err(|_| "internal")?) as usize;
        if path_length == 0 {
            return Err("internal");
        }
        let row_start = length_end;
        let row_end = row_start
            .checked_add(path_length)
            .and_then(|end| end.checked_add(9))
            .ok_or("internal")?;
        let row = output.get(row_start..row_end).ok_or("internal")?;
        if row[path_length] > 2 {
            return Err("internal");
        }
        offset = row_end;
    }
    if offset != output.len() {
        return Err("internal");
    }
    Ok(())
}

fn validate_file_read_reply(output: &[u8]) -> Result<(), &'static str> {
    let tag = *output.first().ok_or("internal")?;
    match tag {
        0 => {
            let header = output.get(..9).ok_or("internal")?;
            let size = u64::from_be_bytes(header[1..9].try_into().map_err(|_| "internal")?);
            let bytes = output.len() - 9;
            if size > FILE_READ_CONTENT_LIMIT as u64 || bytes > FILE_READ_CONTENT_LIMIT {
                return Err("limit-exceeded");
            }
            Ok(())
        }
        1 => {
            if output.len() != 9 {
                return Err("internal");
            }
            let errno = u32::from_be_bytes(output[1..5].try_into().map_err(|_| "internal")?);
            if errno == 0 || errno > i32::MAX as u32 {
                return Err("internal");
            }
            // The component is a canonical zero-based component index, or
            // u32::MAX when the original syscall had no component context.
            let _component = u32::from_be_bytes(output[5..9].try_into().map_err(|_| "internal")?);
            Ok(())
        }
        2 | 3 if output.len() == 1 => Ok(()),
        _ => Err("internal"),
    }
}

fn validate_file_search_reply(output: &[u8]) -> Result<(), &'static str> {
    match output.first().copied().ok_or("internal")? {
        0 => {
            let count_bytes = output.get(1..5).ok_or("internal")?;
            let count =
                u32::from_be_bytes(count_bytes.try_into().map_err(|_| "internal")?) as usize;
            if count > FILE_SEARCH_MAX_ROWS {
                return Err("internal");
            }
            let mut offset = 5_usize;
            for _ in 0..count {
                let length_end = offset.checked_add(4).ok_or("internal")?;
                let length_bytes = output.get(offset..length_end).ok_or("internal")?;
                let path_length =
                    u32::from_be_bytes(length_bytes.try_into().map_err(|_| "internal")?) as usize;
                if path_length == 0 {
                    return Err("internal");
                }
                let row_end = length_end.checked_add(path_length).ok_or("internal")?;
                output.get(length_end..row_end).ok_or("internal")?;
                offset = row_end;
            }
            if offset != output.len() {
                return Err("internal");
            }
            Ok(())
        }
        1 => {
            if output.len() != 9 {
                return Err("internal");
            }
            let errno = u32::from_be_bytes(output[1..5].try_into().map_err(|_| "internal")?);
            if errno == 0 || errno > i32::MAX as u32 {
                return Err("internal");
            }
            // A concrete component index is bounded by the canonical directory
            // in the worker; this boundary validator checks the fixed wire.
            let _component = u32::from_be_bytes(output[5..9].try_into().map_err(|_| "internal")?);
            Ok(())
        }
        2 if output.len() == 1 => Ok(()),
        _ => Err("internal"),
    }
}

fn failure_code(error: &anyhow::Error) -> &'static str {
    if error.is::<ModelRegistryRequiresLegacyRead>()
        || error.is::<ConversationRegistryRequiresLegacyRead>()
    {
        return "legacy-read-required";
    }
    match error.downcast_ref::<NativeArtifactError>() {
        Some(
            NativeArtifactError::ProviderRegistryLimitBeforePublish
            | NativeArtifactError::ModelRegistryLimitBeforePublish,
        ) => "legacy-read-required",
        Some(NativeArtifactError::ModelRegistryPublicationUnconfirmed(_)) => "unavailable",
        Some(NativeArtifactError::ProviderRejected(error)) => error.code(),
        Some(NativeArtifactError::ModelRegistryRejected(error)) => error.code(),
        Some(NativeArtifactError::ConversationRegistryRejected(error)) => error.code(),
        Some(NativeArtifactError::Execution(
            NativeDataIoError::Cancelled | NativeDataIoError::Deadline,
        )) => "cancelled",
        Some(NativeArtifactError::TooLarge) => "limit-exceeded",
        Some(NativeArtifactError::Denied) => "denied",
        _ => "unavailable",
    }
}

fn authenticate_peer(stream: &UnixStream) -> Result<LauncherProcessIdentity> {
    let descriptor = stream.as_raw_fd();
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // Both pointers name writable native IDs and the stream owns the descriptor.
    if unsafe { libc::getpeereid(descriptor, &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // geteuid takes no pointers and returns the Launcher's effective user ID.
    ensure!(
        uid == unsafe { libc::geteuid() },
        "Provider prepare peer has a different effective user"
    );
    let mut pid: libc::pid_t = 0;
    let expected = std::mem::size_of_val(&pid) as libc::socklen_t;
    let mut length = expected;
    // LOCAL_PEERPID writes the kernel-authenticated pid_t into the fixed buffer.
    if unsafe {
        libc::getsockopt(
            descriptor,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        length == expected && pid > 0,
        "Provider prepare peer process is unavailable"
    );
    process_identity(pid as u32)
}

fn suppress_sigpipe(stream: &UnixStream) -> io::Result<()> {
    let enabled: libc::c_int = 1;
    // The kernel copies the fixed socket option from this initialized integer.
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&enabled as *const libc::c_int).cast(),
            std::mem::size_of_val(&enabled) as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn host_deadline(deadline_ns: u64) -> Result<Instant> {
    // Python monotonic_ns uses the same macOS uptime clock. Sample Instant first
    // to avoid accidentally extending the Host deadline by conversion latency.
    let anchor = Instant::now();
    let remaining = deadline_ns
        .checked_sub(uptime_ns()?)
        .filter(|remaining| *remaining != 0)
        .map(Duration::from_nanos)
        .filter(|duration| *duration <= MAX_HORIZON)
        .context("Provider prepare deadline is outside its envelope")?;
    Ok(anchor + remaining)
}

fn uptime_ns() -> Result<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // The syscall writes a single timespec into this initialized local.
    if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(u64::try_from(
        Duration::new(now.tv_sec.try_into()?, now.tv_nsec.try_into()?).as_nanos(),
    )?)
}

fn read_header(stream: &mut UnixStream, deadline: Instant) -> Result<(u8, usize)> {
    let mut header = [0u8; 5];
    read_exact(stream, &mut header, deadline)?;
    Ok((
        header[0],
        u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize,
    ))
}

fn receive_orchestration_input(
    stream: &mut UnixStream,
    input_bytes: usize,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    send_frame(stream, BODY_READY, &[], deadline)?;
    let header = read_header(stream, deadline)?;
    if header == (CANCEL, 0) {
        return Ok(None);
    }
    ensure!(
        header == (ORCHESTRATION_INPUT, input_bytes),
        "invalid Saved Orchestration input frame"
    );
    read_input_bytes(stream, input_bytes, deadline).map(Some)
}

fn receive_saved_local_chat_input(
    stream: &mut UnixStream,
    input_bytes: usize,
    deadline: Instant,
) -> Result<Option<Vec<u8>>> {
    send_frame(stream, BODY_READY, &[], deadline)?;
    let read = (|| {
        let header = read_header(stream, deadline)?;
        let failure = match header {
            (CANCEL, 0) => "cancelled",
            (SAVED_LOCAL_CHAT_INPUT, size) if size > LEGACY_LOCAL_CHAT_REQUEST_LIMIT => {
                "limit-exceeded"
            }
            (SAVED_LOCAL_CHAT_INPUT, size) if size > 0 && size == input_bytes => {
                return read_input_bytes(stream, size, deadline).map(Ok);
            }
            _ => "invalid",
        };
        Ok(Err(failure))
    })();
    let code = match read {
        Ok(Ok(input)) => return Ok(Some(input)),
        Ok(Err(code)) => code,
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::TimedOut) =>
        {
            "cancelled"
        }
        Err(error) => return Err(error),
    };
    send_frame(
        stream,
        FAILURE,
        code.as_bytes(),
        Instant::now() + FRAME_TIMEOUT,
    )?;
    Ok(None)
}

fn read_input_bytes(
    stream: &mut UnixStream,
    input_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let mut input = vec![0; input_bytes];
    read_exact(stream, &mut input, deadline)?;
    Ok(input)
}

fn read_exact(stream: &mut UnixStream, mut bytes: &mut [u8], deadline: Instant) -> Result<()> {
    while !bytes.is_empty() {
        wait_ready(stream, libc::POLLIN, deadline)?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(read) => bytes = &mut bytes[read..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn send_frame(stream: &mut UnixStream, tag: u8, bytes: &[u8], deadline: Instant) -> Result<()> {
    let size = u32::try_from(bytes.len())?;
    let [a, b, c, d] = size.to_be_bytes();
    for mut part in [&[tag, a, b, c, d][..], bytes] {
        while !part.is_empty() {
            wait_ready(stream, libc::POLLOUT, deadline)?;
            match stream.write(part) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(sent) => part = &part[sent..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn wait_ready(stream: &UnixStream, events: libc::c_short, deadline: Instant) -> Result<()> {
    loop {
        let duration = deadline.saturating_duration_since(Instant::now());
        if duration.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        let milliseconds = duration.as_micros().div_ceil(1_000).max(1) as libc::c_int;
        match poll(stream, events, milliseconds) {
            Ok(true) if Instant::now() < deadline => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn poll(stream: &UnixStream, events: libc::c_short, milliseconds: libc::c_int) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    // The descriptor array comprises exactly one live borrow of this stream.
    match unsafe { libc::poll(&mut descriptor, 1, milliseconds) } {
        -1 => Err(io::Error::last_os_error()),
        ready => Ok(ready != 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_harness_bootstrap::{
        MEDIA_INSPECT_PREPARE_INPUT_LIMIT, MEDIA_INSPECT_PROJECT_INPUT_LIMIT,
        MEDIA_INSPECT_RESULT_LIMIT,
    };

    const PROVIDER_REQUEST: &str =
        r#", "request":{"connection-name":"local","endpoint":"http://localhost"}"#;

    fn start_frame(operation: &str) -> String {
        format!(
            r#"{{"identity":{{"profile_id":"profile","profile_revision":"revision","activation_id":"activation","plan_digest":"digest"}},"runtime_instance":"0123456789abcdef0123456789abcdef","security_epoch":1,"deadline_ns":1{operation}}}"#
        )
    }

    const UI_PREFERENCES_REQUEST: &str = r#"{"changes":{"general":{"language":"日本語","keyboard_button_navigation":false},"chat_rendering":{"show_widgets":true}},"expected_revision":7}"#;

    fn ui_preferences_start(request: &str, extra: &str) -> String {
        start_frame(&format!(
            r#","ui_preferences":{{"request":{request}}}{extra}"#
        ))
    }

    #[test]
    fn ui_preferences_start_has_dedicated_bounded_frame_and_requires_active_admission() {
        let frame = ui_preferences_start(UI_PREFERENCES_REQUEST, "");
        let request = parse_start(START_UI_PREFERENCES, frame.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(operation_needs_active_host(&request));
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );

        let RequestStart::Inline(operation @ NativeRegistryRequest::UiPreferences { .. }) = request
        else {
            panic!("expected inline UI Preferences write");
        };
        let role = reply_role_for_request(&operation);
        assert!(matches!(
            role.effect_check(),
            Some(AuthorityCheck::Publication)
        ));
        assert!(role.reports_uncertain_publication());
        let NativeRegistryRequest::UiPreferences { request } = operation else {
            unreachable!()
        };
        assert_eq!(request, UI_PREFERENCES_REQUEST.as_bytes());

        assert!(parse_start(START, frame.as_bytes()).is_err());
        assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        assert!(parse_start(
            START_UI_PREFERENCES,
            start_frame(PROVIDER_REQUEST).as_bytes(),
        )
        .is_err());
        assert!(validate_start_size(START_UI_PREFERENCES, 0).is_err());
        assert!(validate_start_size(START_UI_PREFERENCES, UI_PREFERENCES_START_LIMIT).is_ok());
        assert!(validate_start_size(START_UI_PREFERENCES, UI_PREFERENCES_START_LIMIT + 1).is_err());

        let padding = " ".repeat(UI_PREFERENCES_INPUT_LIMIT - UI_PREFERENCES_REQUEST.len());
        let padded = format!("{{{padding}{}", &UI_PREFERENCES_REQUEST[1..]);
        for (request, admitted) in [
            (padded.clone(), true),
            (format!("{{ {0}", &padded[1..]), false),
        ] {
            let frame = ui_preferences_start(&request, "");
            assert!(validate_start_size(START, frame.len()).is_err());
            assert!(validate_start_size(START_UI_PREFERENCES, frame.len()).is_ok());
            assert_eq!(
                parse_start(START_UI_PREFERENCES, frame.as_bytes())
                    .unwrap()
                    .request_start()
                    .is_ok(),
                admitted,
            );
        }
    }

    #[test]
    fn ui_preferences_start_rejects_model_state_payloads_and_mixed_operations() {
        for request in [
            "null",
            r#"[{},0]"#,
            r#"{"changes":{}}"#,
            r#"{"changes":{},"expected_revision":0,"expected_revision":1}"#,
            r#"{"changes":{},"expected_revision":0,"profile_id":"profile"}"#,
            r#"{"changes":{},"expected_revision":0,"mutation_id":"mutation-1"}"#,
            r#"{"changes":{},"expected_revision":0,"approved":true}"#,
        ] {
            let frame = ui_preferences_start(request, "");
            assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
        for wrapper in [
            "null".to_owned(),
            format!("[{UI_PREFERENCES_REQUEST}]"),
            format!(r#"{{"method":"write","request":{UI_PREFERENCES_REQUEST}}}"#),
            format!(r#"{{"request":{UI_PREFERENCES_REQUEST},"strategy_catalog":{{}}}}"#),
        ] {
            let frame = start_frame(&format!(r#","ui_preferences":{wrapper}"#));
            assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes()).is_err());
        }
        let workspace = format!(
            r#"{{"workspace_id":"workspace","access":"read_only","mount_revision":0,"canonical_root":"/workspace","root_st_dev":1,"root_st_ino":2,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        for other in [
            PROVIDER_REQUEST.to_owned(),
            r#","model_list":{}"#.to_owned(),
            r#","ui_model_state":{"method":"read"}"#.to_owned(),
            r#","mcp_gateway":{"phase":"prepare-call","input_bytes":1}"#.to_owned(),
            format!(
                r#","media_inspect":{{"phase":"stat-media-file","input_bytes":1,"workspace":{workspace}}}"#
            ),
            format!(
                r#","file_list":{{"input_bytes":1,"recursive":false,"workspace":{workspace}}}"#
            ),
            format!(r#","file_read":{{"input_bytes":1,"workspace":{workspace}}}"#),
            format!(r#","file_search":{{"input_bytes":6,"workspace":{workspace}}}"#),
            r#","conversation_complete":{"phase":"prepare","input_bytes":1}"#.to_owned(),
        ] {
            let other_frame = start_frame(&other);
            assert!(parse_start(START, other_frame.as_bytes())
                .unwrap()
                .request_start()
                .is_ok());
            let frame = ui_preferences_start(UI_PREFERENCES_REQUEST, &other);
            assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
    }

    #[test]
    fn ui_preferences_reply_requires_exact_private_acknowledgement_and_actual_write_permit() {
        use WireAuthority::{AwaitingLive, Live, PublicationPermitted};

        let expected =
            UiPreferencesAcknowledgement::from_request(UI_PREFERENCES_REQUEST.as_bytes());
        assert!(expected.is_some());
        let valid = br#"{"document_revision":8,"values":{"chat_rendering":{"show_widgets":true},"general":{"keyboard_button_navigation":false,"language":"\u65e5\u672c\u8a9e"}}}"#;
        let validate = |authority, output: &[u8]| {
            UiPreferencesAcknowledgement::validate_reply(expected.as_ref(), authority, output)
        };
        assert_eq!(validate(AwaitingLive, valid), Err("unavailable"));
        assert_eq!(validate(Live, valid), Err("unavailable"));
        assert_eq!(validate(PublicationPermitted, valid), Ok(()));
        assert_eq!(
            UiPreferencesAcknowledgement::validate_reply(None, PublicationPermitted, valid),
            Err("publication-unconfirmed"),
        );
        for output in [
            br#"null"#.as_slice(),
            br#"[{},8]"#,
            br#"{"document_revision":8,"values":{}}"#,
            br#"{"document_revision":8,"values":[]}"#,
            br#"{"document_revision":7,"values":{"chat_rendering":{"show_widgets":true},"general":{"keyboard_button_navigation":false,"language":"\u65e5\u672c\u8a9e"}}}"#,
            br#"{"document_revision":8,"values":{"chat_rendering":{"show_widgets":true},"general":{"keyboard_button_navigation":true,"language":"\u65e5\u672c\u8a9e"}}}"#,
            br#"{"document_revision":8,"values":{"chat_rendering":{"show_widgets":true},"general":{"keyboard_button_navigation":false,"language":"private","language":"\u65e5\u672c\u8a9e"}}}"#,
            br#"{"document_revision":8,"values":{"chat_rendering":{"show_widgets":true},"general":{"keyboard_button_navigation":false,"language":"\u65e5\u672c\u8a9e"}},"document":"private"}"#,
        ] {
            assert_eq!(validate(PublicationPermitted, output), Err("publication-unconfirmed"));
        }
        let oversized = vec![b' '; UI_PREFERENCES_RESULT_LIMIT + 1];
        assert_eq!(
            validate(PublicationPermitted, &oversized),
            Err("publication-unconfirmed")
        );

        for revision in [
            "false",
            "-1",
            "1.0",
            "9007199254740991",
            "18446744073709551616",
        ] {
            let request = UI_PREFERENCES_REQUEST.replace(
                r#""expected_revision":7"#,
                &format!(r#""expected_revision":{revision}"#),
            );
            assert!(UiPreferencesAcknowledgement::from_request(request.as_bytes()).is_none());
        }
    }

    #[test]
    fn ui_preferences_rejection_never_grants_compatibility_after_write_permit() {
        use OriginalUiPreferencesRejected as Rejection;
        use WireAuthority::{AwaitingLive, Live, PublicationPermitted};

        let role = ReplyRole::UiPreferences;
        for (rejection, awaiting, live) in [
            (Rejection::Corrupt, "unavailable", "settings-corrupt"),
            (Rejection::Invalid, "invalid", "invalid"),
            (Rejection::Denied, "denied", "denied"),
            (Rejection::Conflict, "unavailable", "conflict"),
            (
                Rejection::RequiresLegacyCodec,
                "unavailable",
                "legacy-read-required",
            ),
        ] {
            let error = anyhow::Error::from(rejection);
            assert_eq!(role.failure_code(AwaitingLive, &error), awaiting);
            assert_eq!(role.failure_code(Live, &error), live);
            assert_eq!(
                role.failure_code(PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        let unrelated_compatibility = anyhow::Error::from(ModelRegistryRequiresLegacyRead);
        assert_eq!(
            role.failure_code(Live, &unrelated_compatibility),
            "unavailable"
        );
        let unknown = anyhow!("private error");
        assert_eq!(role.failure_code(Live, &unknown), "unavailable");
        assert_eq!(
            role.failure_code(PublicationPermitted, &unknown),
            "publication-unconfirmed"
        );
    }

    #[test]
    fn ui_model_state_start_has_independent_read_write_and_catalog_shapes() {
        let start = |state: &str| start_frame(&format!(r#", "ui_model_state":{state}"#));
        let read = start(r#"{"method":"read"}"#);
        let request = parse_start(START, read.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(operation_needs_active_host(&request));
        let RequestStart::Inline(
            operation @ NativeRegistryRequest::UiModelState {
                request: None,
                strategy_catalog: None,
            },
        ) = request
        else {
            panic!("expected inline model-state read");
        };
        assert!(reply_role_for_request(&operation).effect_check().is_none());

        let payload = r#"{"profile_id":"profile","kind":"strategy_reference","value":"local.strategy","expected_revision":0,"mutation_id":"mutation-1"}"#;
        let catalog = r#"{"strategies":[{"strategy_reference":"local.strategy"}]}"#;
        let write = start(&format!(
            r#"{{"method":"write","request":{payload},"strategy_catalog":{catalog}}}"#
        ));
        let request = parse_start(START, write.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(operation_needs_active_host(&request));
        let RequestStart::Inline(
            ref operation @ NativeRegistryRequest::UiModelState {
                request: Some(ref body),
                strategy_catalog: Some(ref proof),
            },
        ) = request
        else {
            panic!("expected inline model-state write");
        };
        assert_eq!(body, payload.as_bytes());
        assert_eq!(proof, catalog.as_bytes());
        assert!(matches!(
            reply_role_for_request(operation).effect_check(),
            Some(AuthorityCheck::Publication)
        ));

        for state in [
            r#"{"method":"read","request":null}"#.to_owned(),
            r#"{"method":"read","request":{}}"#.to_owned(),
            r#"{"method":"write"}"#.to_owned(),
            format!(r#"{{"method":"write","request":{payload}}}"#),
            format!(
                r#"{{"method":"write","request":{payload},"strategy_catalog":{{"strategies":[]}}}}"#
            ),
            format!(
                r#"{{"method":"write","request":{},"strategy_catalog":{catalog}}}"#,
                payload.replace(r#""profile_id":"profile""#, r#""profile_id":"another""#)
            ),
        ] {
            let frame = start(&state);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{state}",
            );
        }
        for mixed in [PROVIDER_REQUEST, r#", "model_list":{}"#] {
            let frame = start_frame(&format!(r#"{mixed}, "ui_model_state":{{"method":"read"}}"#));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        assert!(parse_start(START_APPEND, read.as_bytes()).is_err());
    }

    #[test]
    fn ui_model_state_reply_does_not_replay_after_publication_permission() {
        let read = ReplyRole::UiModelState(UiModelStateMethod::Read);
        let write = ReplyRole::UiModelState(UiModelStateMethod::Write);
        let namespace = Digest::hash(b"settings");
        let snapshot = format!(r#"{{"namespace":"{namespace}","revision":0,"values":{{}}}}"#);
        assert!(read
            .validate_result(WireAuthority::Live, snapshot.as_bytes())
            .is_ok());
        assert!(read
            .validate_result(WireAuthority::PublicationPermitted, snapshot.as_bytes())
            .is_err());

        let receipt = Digest::hash(b"receipt");
        let reply = |replayed: bool| {
            format!(
                r#"{{"kind":"preferred_model","value":"local/main","namespace":"{namespace}","mutation_id":"mutation-1","receipt":"{receipt}","state_ref":"tobkiri.ui.model:{namespace}","revision":1,"document_revision":1,"idempotent_replay":{replayed}}}"#
            )
        };
        assert!(write
            .validate_result(WireAuthority::Live, reply(true).as_bytes())
            .is_ok());
        assert_eq!(
            write.validate_result(WireAuthority::Live, reply(false).as_bytes()),
            Err("internal")
        );
        assert!(write
            .validate_result(WireAuthority::PublicationPermitted, reply(false).as_bytes())
            .is_ok());
        assert_eq!(
            write.validate_result(WireAuthority::PublicationPermitted, reply(true).as_bytes()),
            Err("publication-unconfirmed"),
        );
        assert!(validate_ui_model_state_result(
            UiModelStateMethod::Write,
            WireAuthority::PublicationPermitted,
            reply(true).as_bytes(),
            true,
        )
        .is_ok());
        assert!(validate_ui_model_state_result(
            UiModelStateMethod::Write,
            WireAuthority::Live,
            reply(true).as_bytes(),
            true,
        )
        .is_err());
        assert_eq!(
            write.validate_result(WireAuthority::AwaitingLive, reply(true).as_bytes()),
            Err("unavailable"),
        );

        let compatibility = OriginalUiModelStateRequiresLegacy::Codec.into();
        assert_eq!(
            write.failure_code(WireAuthority::Live, &compatibility),
            "legacy-read-required"
        );
        assert_eq!(
            write.failure_code(WireAuthority::AwaitingLive, &compatibility),
            "unavailable"
        );
        assert_eq!(
            write.failure_code(WireAuthority::PublicationPermitted, &compatibility),
            "publication-unconfirmed"
        );
        let corrupt = OriginalUiModelStateCorrupt.into();
        assert_eq!(
            read.failure_code(WireAuthority::Live, &corrupt),
            "settings-corrupt"
        );
        assert_eq!(
            read.failure_code(WireAuthority::AwaitingLive, &corrupt),
            "unavailable"
        );
        assert_eq!(
            write.failure_code(WireAuthority::Live, &corrupt),
            "settings-corrupt"
        );
        assert_eq!(
            write.failure_code(WireAuthority::PublicationPermitted, &corrupt),
            "publication-unconfirmed"
        );
        for (error, code) in [
            (OriginalUiModelStateRejected::Invalid, "invalid"),
            (OriginalUiModelStateRejected::Denied, "denied"),
            (OriginalUiModelStateRejected::Conflict, "conflict"),
        ] {
            let error = error.into();
            assert_eq!(write.failure_code(WireAuthority::Live, &error), code);
            assert_eq!(
                write.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
    }

    #[test]
    fn ui_model_state_recovered_rejection_requires_the_write_permit() {
        let write = ReplyRole::UiModelState(UiModelStateMethod::Write);
        let read = ReplyRole::UiModelState(UiModelStateMethod::Read);
        for (rejection, code) in [
            (
                OriginalUiModelStateRecoveryRejection::Conflict,
                "recovered-conflict",
            ),
            (
                OriginalUiModelStateRecoveryRejection::Invalid,
                "recovered-invalid",
            ),
        ] {
            assert_eq!(
                write.recovered_ui_model_state_rejection(
                    WireAuthority::PublicationPermitted,
                    rejection
                ),
                code
            );
            assert_eq!(
                write.recovered_ui_model_state_rejection(WireAuthority::Live, rejection),
                "internal"
            );
            assert_eq!(
                read.recovered_ui_model_state_rejection(
                    WireAuthority::PublicationPermitted,
                    rejection
                ),
                "publication-unconfirmed"
            );
        }
    }

    #[test]
    fn job_dispatch_status_start_has_fixed_operations_and_independent_proof() {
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
        for (name, expected) in [
            ("read", JobDispatchStatusOperation::Read),
            ("settle", JobDispatchStatusOperation::Settle),
        ] {
            let frame = start_frame(&format!(
                r#","job_dispatch_status":{{"operation":"{name}","input_bytes":458752}}"#
            ));
            let start = parse_start(START, frame.as_bytes()).unwrap();
            assert!(start.operation().is_err());
            let request = start.request_start().unwrap();
            assert!(
                matches!(request, RequestStart::JobDispatchStatus(JobDispatchStatusStart { operation, input_bytes: 458752 }) if operation == expected)
            );
            assert!(request.has_launch_proof(&dedicated));
            assert!(!request.has_launch_proof(&calendar));
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            request
                .reject_missing_launch_proof(&mut server, deadline)
                .unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
            assert_eq!(
                read_input_bytes(&mut client, 6, deadline).unwrap(),
                b"denied"
            );
        }
        let valid = r#","job_dispatch_status":{"operation":"read","input_bytes":1}"#;
        for invalid in [
            r#","job_dispatch_status":null"#.to_owned(),
            valid.replace("read", "write"),
            valid.replace(":1", ":0"),
            valid.replace(":1", ":458753"),
            valid.replace("\"read\"", "\"read\",\"caller\":\"calendar-status\""),
            valid.replace("\"read\"", "\"read\",\"path\":\"dispatch-ledger.json\""),
            format!("{valid}{valid}"),
            format!("{valid}{PROVIDER_REQUEST}"),
            format!(
                r#"{valid},"scheduled_source_ledger":{{"caller":"calendar-status","operation":"has-source","input_bytes":1}}"#
            ),
        ] {
            let frame = start_frame(&invalid);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn job_dispatch_status_replies_require_canonical_bounded_rows_and_matching_authority() {
        for operation in [
            JobDispatchStatusOperation::Read,
            JobDispatchStatusOperation::Settle,
        ] {
            let reply = ReplyRole::JobDispatchStatus(operation);
            let authority = if operation == JobDispatchStatusOperation::Settle {
                WireAuthority::PublicationPermitted
            } else {
                WireAuthority::Live
            };
            let malformed = if operation == JobDispatchStatusOperation::Settle {
                "publication-unconfirmed"
            } else {
                "internal"
            };
            assert!(reply.uses_funded_input());
            assert_eq!(
                reply.permits_publication(),
                operation == JobDispatchStatusOperation::Settle
            );
            for valid in [
                br#"{"row":null}"#.as_slice(),
                br#"{"row":""}"#,
                br#"{"row":"eyJ4IjogTmFOfQ=="}"#,
            ] {
                assert_eq!(reply.validate_result(authority, valid), Ok(()));
                assert_eq!(
                    reply.validate_result(WireAuthority::AwaitingLive, valid),
                    Err("unavailable")
                );
            }
            for final_result in [
                br#"{"final":"Zg=="}"#.as_slice(),
                br#"{"final":"Zm8="}"#,
                br#"{"final":"Zm9v"}"#,
                br#"{"final":"eyJ4IjogTmFOfQ=="}"#,
                br#"{"final":"/w=="}"#,
            ] {
                assert_eq!(
                    reply.validate_result(authority, final_result),
                    if operation == JobDispatchStatusOperation::Read {
                        Ok(())
                    } else {
                        Err(malformed)
                    }
                );
                for denied in [
                    WireAuthority::AwaitingLive,
                    WireAuthority::Live,
                    WireAuthority::PublicationPermitted,
                ] {
                    if denied != authority {
                        assert_eq!(
                            reply.validate_result(denied, final_result),
                            Err("unavailable")
                        );
                    }
                }
            }
            for invalid in [
                br#"{}"#.as_slice(),
                br#"{"row":1}"#,
                br#"{"row":"Zh=="}"#,
                br#"{"row":"Zg"}"#,
                br#"{"row":"Zg==","extra":true}"#,
                br#"{"row":null,"row":null}"#,
                br#"{"row": null}"#,
                br#"{"final":null}"#,
                br#"{"final":1}"#,
                br#"{"final":""}"#,
                br#"{"final":"Zh=="}"#,
                br#"{"final":"Zm9="}"#,
                br#"{"final":"Zg"}"#,
                br#"{"final":"_w=="}"#,
                br#"{"final":"Zg==\\n"}"#,
                b"{\"final\":\"Zg==\n\"}",
                br#"{"final":"Zg==","extra":true}"#,
                br#"{"final":"Zg==","row":null}"#,
                br#"{"row":null,"final":"Zg=="}"#,
                br#"{"final":"Zg==","final":"Zg=="}"#,
                br#"{"final": "Zg=="}"#,
                br#"{ "final":"Zg=="}"#,
                br#"{"final":"Zg=="} "#,
                br#"[null]"#,
            ] {
                assert_eq!(reply.validate_result(authority, invalid), Err(malformed));
            }
            let oversized = format!(
                r#"{{"row":"{}"}}"#,
                "A".repeat((256usize * 1024 + 1).div_ceil(3) * 4)
            );
            assert_eq!(
                reply.validate_result(authority, oversized.as_bytes()),
                Err(malformed)
            );
            let oversized_final = oversized.replace("row", "final");
            assert_eq!(
                reply.validate_result(authority, oversized_final.as_bytes()),
                Err(malformed)
            );
            let largest_final = format!(
                r#"{{"final":"{}AA=="}}"#,
                "A".repeat((256usize * 1024 / 3) * 4)
            );
            assert_eq!(
                reply.validate_result(authority, largest_final.as_bytes()),
                if operation == JobDispatchStatusOperation::Read {
                    Ok(())
                } else {
                    Err(malformed)
                }
            );
            let over_wire_limit = vec![b' '; JOB_DISPATCH_STATUS_REPLY_LIMIT + 1];
            assert_eq!(
                reply.validate_result(authority, &over_wire_limit),
                Err(if operation == JobDispatchStatusOperation::Read {
                    "limit-exceeded"
                } else {
                    "publication-unconfirmed"
                })
            );
        }
        assert_eq!(
            ReplyRole::JobDispatchStatus(JobDispatchStatusOperation::Read)
                .validate_result(WireAuthority::PublicationPermitted, br#"{"row":null}"#),
            Err("unavailable")
        );
        assert_eq!(
            ReplyRole::JobDispatchStatus(JobDispatchStatusOperation::Settle)
                .validate_result(WireAuthority::Live, br#"{"row":null}"#),
            Err("unavailable")
        );
    }

    #[test]
    fn job_dispatch_status_fallback_is_exact_and_only_before_publication() {
        let reply = ReplyRole::JobDispatchStatus(JobDispatchStatusOperation::Settle);
        for (error, expected) in [
            (
                OriginalJobDispatchLedgerError::LegacyCodec,
                "requires-legacy-codec",
            ),
            (OriginalJobDispatchLedgerError::Denied, "denied"),
            (OriginalJobDispatchLedgerError::Capacity, "limit-exceeded"),
            (
                OriginalJobDispatchLedgerError::Unconfirmed,
                "publication-unconfirmed",
            ),
        ] {
            let error = error.into();
            assert_eq!(reply.failure_code(WireAuthority::Live, &error), expected);
            assert_eq!(
                reply.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        assert_eq!(
            reply.failure_code(
                WireAuthority::AwaitingLive,
                &OriginalJobDispatchLedgerError::LegacyCodec.into()
            ),
            "unavailable"
        );
        assert_eq!(
            reply.failure_code(WireAuthority::Live, &TurnStartRequiresLegacyCodec.into()),
            "unavailable"
        );
        assert!(reply.reports_uncertain_publication());
    }

    #[test]
    fn calendar_source_ledger_start_is_exact_and_funded() {
        use OriginalScheduledLedgerOperation::*;
        for (caller_name, expected_caller) in [
            ("calendar", ScheduledSourceLedgerCaller::Calendar),
            (
                "calendar-manual",
                ScheduledSourceLedgerCaller::CalendarManual,
            ),
            (
                "calendar-status",
                ScheduledSourceLedgerCaller::CalendarStatus,
            ),
        ] {
            for (operation_name, expected_operation) in [
                ("admit", Admit),
                ("recover-source", RecoverSource),
                ("bind-source", BindSource),
                ("has-source", HasSource),
                ("bind-destination", BindDestination),
                ("finish", Finish),
            ] {
                let frame = start_frame(&format!(
                    r#","scheduled_source_ledger":{{"caller":"{caller_name}","operation":"{operation_name}","input_bytes":{SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT}}}"#
                ));
                let start = parse_start(START, frame.as_bytes()).unwrap();
                assert!(start.operation().is_err());
                assert!(matches!(
                    start.request_start().unwrap(),
                    RequestStart::ScheduledSourceLedger(ScheduledSourceLedgerStart {
                        caller, operation, input_bytes: SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT,
                    }) if caller == expected_caller && operation == expected_operation
                ));
            }
        }

        let valid = r#","scheduled_source_ledger":{"caller":"calendar","operation":"admit","input_bytes":1}"#;
        for invalid in [
            r#","scheduled_source_ledger":null"#.to_owned(),
            valid.replace(r#""caller":"calendar","#, ""),
            valid.replace("calendar", "saved-turn"),
            valid.replace("calendar", "side-chat"),
            valid.replace("admit", "get"),
            valid.replace(r#""input_bytes":1"#, r#""input_bytes":0"#),
            valid.replace(
                r#""input_bytes":1"#,
                &format!(
                    r#""input_bytes":{}"#,
                    SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT + 1
                ),
            ),
            valid.replace(
                r#""input_bytes":1"#,
                r#""input_bytes":1,"publication":true"#,
            ),
            format!("{valid}{valid}"),
            format!("{valid}{PROVIDER_REQUEST}"),
        ] {
            let frame = start_frame(&invalid);
            assert!(parse_start(START, frame.as_bytes())
                .ok()
                .and_then(|start| start.request_start().ok())
                .is_none());
        }
    }

    #[test]
    fn calendar_source_ledger_allows_live_replay_without_publication_permit() {
        use OriginalScheduledLedgerOperation::*;
        for (operation, expected_write, output) in [
            (Admit, true, r#"{"value":null}"#),
            (RecoverSource, false, r#"{"value":{"request":{}}}"#),
            (BindSource, true, r#"{"value":{"request":{}}}"#),
            (HasSource, false, r#"{"value":true}"#),
            (BindDestination, true, r#"{"value":"existing"}"#),
            (Finish, true, r#"{"value":{"status":"completed"}}"#),
        ] {
            let reply = ReplyRole::ScheduledSourceLedger(operation);
            assert!(reply.uses_funded_input());
            assert_eq!(reply.permits_publication(), expected_write);
            assert!(reply
                .validate_result(WireAuthority::AwaitingLive, output.as_bytes())
                .is_err());
            assert_eq!(
                reply.validate_result(WireAuthority::Live, output.as_bytes()),
                Ok(())
            );
            assert_eq!(
                reply
                    .validate_result(WireAuthority::PublicationPermitted, output.as_bytes())
                    .is_ok(),
                expected_write
            );
        }

        let reply = ReplyRole::ScheduledSourceLedger(Admit);
        for malformed in [
            br#"{"value":17}"#.as_slice(),
            br#"[null]"#,
            br#"{"value":null,"extra":true}"#,
            br#"{"value":{},"value":null}"#,
        ] {
            assert_eq!(
                reply.validate_result(WireAuthority::Live, malformed),
                Err("internal")
            );
            assert_eq!(
                reply.validate_result(WireAuthority::PublicationPermitted, malformed),
                Err("publication-unconfirmed")
            );
        }
        for (error, expected) in [
            (OriginalScheduledLedgerError::Invalid, "invalid"),
            (OriginalScheduledLedgerError::Denied, "denied"),
            (OriginalScheduledLedgerError::Capacity, "limit-exceeded"),
        ] {
            let error = error.into();
            assert_eq!(reply.failure_code(WireAuthority::Live, &error), expected);
            assert_eq!(
                reply.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        assert_eq!(
            reply.failure_code(WireAuthority::Live, &TurnStartRequiresLegacyCodec.into()),
            "unavailable"
        );
    }

    #[test]
    fn saved_input_wire_separates_read_and_publication() {
        for (name, mode) in [
            ("restore", SavedInputMode::Restore),
            ("bind", SavedInputMode::Bind),
        ] {
            let start = start_frame(&format!(
                r#","saved_input":{{"mode":"{name}","input_bytes":{SAVED_INPUT_FRAME_LIMIT}}}"#
            ));
            let descriptor = serde_json::from_str::<Start<'_>>(&start).unwrap();
            assert!(descriptor.operation().is_err());
            let request = descriptor.request_start().unwrap();
            assert!(matches!(request, RequestStart::SavedInput(saved)
                if saved.caller == SavedInputCaller::SavedTurn
                    && saved.mode == mode && saved.input_bytes == SAVED_INPUT_FRAME_LIMIT));
            let role = ReplyRole::SavedInput(mode);
            assert!(role.uses_funded_input());
            assert_eq!(role.permits_publication(), mode == SavedInputMode::Bind);
            assert_eq!(
                role.validate_result(WireAuthority::AwaitingLive, br#"{"accepted":{}}"#),
                Err("unavailable")
            );
            assert_eq!(
                role.validate_result(WireAuthority::Live, br#"{"accepted":{}}"#),
                Ok(())
            );
            assert!(role
                .validate_result(WireAuthority::Live, br#"{"accepted":{},"extra":true}"#)
                .is_err());
            let compatibility = LegacySavedTurnSettlementError::RequiresLegacyCodec.into();
            assert_eq!(
                role.failure_code(WireAuthority::Live, &compatibility),
                "legacy-read-required"
            );
            assert_eq!(
                role.failure_code(WireAuthority::AwaitingLive, &compatibility),
                "unavailable"
            );
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &compatibility),
                "unavailable"
            );
        }
        for (name, expected) in [
            ("calendar", SavedInputCaller::Calendar),
            ("calendar-manual", SavedInputCaller::CalendarManual),
            ("calendar-status", SavedInputCaller::CalendarStatus),
        ] {
            let calendar = start_frame(&format!(
                r#","saved_input":{{"caller":"{name}","mode":"bind","input_bytes":1}}"#
            ));
            let calendar = serde_json::from_str::<Start<'_>>(&calendar).unwrap();
            assert!(matches!(
                calendar.request_start().unwrap(),
                RequestStart::SavedInput(SavedInputStart {caller, mode: SavedInputMode::Bind, input_bytes: 1})
                    if caller == expected
            ));
        }
        for invalid in [
            r#","saved_input":null"#.to_owned(),
            r#","saved_input":{"mode":"bind","input_bytes":0}"#.to_owned(),
            format!(
                r#","saved_input":{{"mode":"bind","input_bytes":{}}}"#,
                SAVED_INPUT_FRAME_LIMIT + 1
            ),
            r#","saved_input":{"mode":"read","input_bytes":1}"#.to_owned(),
            r#","saved_input":{"caller":"side-chat","mode":"bind","input_bytes":1}"#.to_owned(),
            r#","saved_input":{"caller":"calendar_status","mode":"bind","input_bytes":1}"#
                .to_owned(),
            r#","saved_input":{"caller":"calendar-manual-status","mode":"bind","input_bytes":1}"#
                .to_owned(),
            r#","saved_input":{"caller":null,"mode":"bind","input_bytes":1}"#.to_owned(),
            r#","saved_input":{"mode":"restore","input_bytes":1,"publication":true}"#.to_owned(),
            format!(r#","saved_input":{{"mode":"restore","input_bytes":1}}{PROVIDER_REQUEST}"#),
        ] {
            let candidate = start_frame(&invalid);
            assert!(serde_json::from_str::<Start<'_>>(&candidate)
                .ok()
                .and_then(|start| start.request_start().ok())
                .is_none());
        }
        let restore = ReplyRole::SavedInput(SavedInputMode::Restore);
        let bind = ReplyRole::SavedInput(SavedInputMode::Bind);
        assert_eq!(
            restore.validate_result(WireAuthority::Live, br#"{"accepted":null}"#),
            Ok(())
        );
        assert_eq!(
            restore.validate_result(WireAuthority::PublicationPermitted, br#"{"accepted":{}}"#),
            Err("unavailable")
        );
        assert_eq!(
            bind.validate_result(WireAuthority::Live, br#"{"accepted":null}"#),
            Err("internal")
        );
        assert_eq!(
            bind.validate_result(WireAuthority::PublicationPermitted, br#"{"accepted":{}}"#),
            Ok(())
        );
    }

    #[test]
    fn saved_local_chat_start_names_one_exact_operation_and_bounds_its_descriptor() {
        use serde_json::json;

        let mut descriptor = json!({
            "role": "generate",
            "connection_id": "local/model",
            "record_revision": u64::MAX,
            "endpoint": "http://[::1]:1234/v1/",
            "input_bytes": LEGACY_LOCAL_CHAT_REQUEST_LIMIT,
        });
        let operation =
            |descriptor: &serde_json::Value| format!(r#", "saved_local_chat":{descriptor}"#);
        for (role, expected) in [
            ("generate", OriginalSavedLocalChatRole::Generate),
            ("stream", OriginalSavedLocalChatRole::Stream),
            (
                "side-chat-generate",
                OriginalSavedLocalChatRole::SideChatGenerate,
            ),
            (
                "side-chat-stream",
                OriginalSavedLocalChatRole::SideChatStream,
            ),
        ] {
            descriptor["role"] = json!(role);
            let named = operation(&descriptor);
            let frame = start_frame(&named);
            let RequestStart::SavedLocalChat(chat) = parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .unwrap()
            else {
                panic!("expected Saved Local Chat");
            };
            assert_eq!(chat.role, expected);
            assert_eq!(chat.connection_id, "local/model");
            assert_eq!(chat.record_revision, u64::MAX);
            assert_eq!(chat.endpoint, "http://[::1]:1234/v1/");
            assert_eq!(chat.input_bytes, LEGACY_LOCAL_CHAT_REQUEST_LIMIT);
            assert!(!chat.project_response);
            assert!(!chat.compile_request);
            assert!(!chat.compile_policy);
            assert_eq!(chat.validate(), Ok(()));
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            for extra in [
                named.as_str(),
                PROVIDER_REQUEST,
                r#", "saved_orchestration":{"input_bytes":1}"#,
                r#", "apply":{}"#,
            ] {
                let mixed = start_frame(&format!("{named}{extra}"));
                assert!(parse_start(START, mixed.as_bytes())
                    .and_then(|parsed| parsed.request_start())
                    .is_err());
            }
        }
        let mut requested = descriptor.clone();
        requested["project_response"] = json!(true);
        requested["compile_request"] = json!(true);
        requested["compile_policy"] = json!(true);
        let frame = start_frame(&operation(&requested));
        let RequestStart::SavedLocalChat(chat) = parse_start(START, frame.as_bytes())
            .unwrap()
            .request_start()
            .unwrap()
        else {
            panic!("expected Saved Local Chat");
        };
        assert!(chat.project_response);
        assert!(chat.compile_request);
        assert!(chat.compile_policy);
        assert_eq!(chat.validate(), Ok(()));
        let mut missing_request = chat.clone();
        missing_request.compile_request = false;
        assert_eq!(missing_request.validate(), Err("invalid"));
        let mut missing_projection = chat;
        missing_projection.project_response = false;
        assert_eq!(missing_projection.validate(), Err("invalid"));
        for (key, value) in [
            ("role", json!("shell")),
            ("role", json!("side-chat")),
            ("role", json!("side-chat-turn")),
            ("role", json!("side-chat-reconcile")),
            ("record_revision", json!(true)),
            ("record_revision", json!(-1)),
            ("input_bytes", json!(1.5)),
            ("project_response", json!("true")),
            ("compile_request", json!(1)),
            ("compile_policy", json!(1)),
            ("profile_id", json!("override")),
            ("input", json!({})),
        ] {
            let mut tampered = descriptor.clone();
            tampered[key] = value;
            let frame = start_frame(&operation(&tampered));
            assert!(parse_start(START, frame.as_bytes()).is_err(), "{key}");
        }
        for (key, value, error) in [
            ("record_revision", json!(0), "invalid"),
            ("connection_id", json!(""), "invalid"),
            ("endpoint", json!(""), "invalid"),
            ("input_bytes", json!(0), "invalid"),
            (
                "input_bytes",
                json!(LEGACY_LOCAL_CHAT_REQUEST_LIMIT + 1),
                "limit-exceeded",
            ),
        ] {
            let mut tampered = descriptor.clone();
            tampered[key] = value;
            let frame = start_frame(&operation(&tampered));
            let RequestStart::SavedLocalChat(chat) = parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .unwrap()
            else {
                panic!("expected Saved Local Chat");
            };
            assert_eq!(chat.validate(), Err(error), "{key}");
        }
    }

    #[test]
    fn saved_local_chat_preserves_exact_bounded_input_and_uses_its_own_single_dispatch() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let mut input = vec![b' '; LEGACY_LOCAL_CHAT_REQUEST_LIMIT];
        input[..5].copy_from_slice(&[b'{', b'\n', 0, 255, b'}']);
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let worker = thread::spawn(move || {
            let input = receive_saved_local_chat_input(
                &mut server,
                LEGACY_LOCAL_CHAT_REQUEST_LIMIT,
                deadline,
            )
            .unwrap()
            .unwrap();
            let mut wire = Wire::new(server);
            let dispatch = ReplyRole::SavedLocalChat.effect_check().unwrap();
            assert!(wire.exchange_authority(dispatch, deadline).is_err());
            wire.exchange_authority(AuthorityCheck::Live, deadline)
                .unwrap();
            wire.exchange_authority(dispatch, deadline).unwrap();
            wire.exchange_authority(AuthorityCheck::Live, deadline)
                .unwrap();
            assert!(wire.exchange_authority(dispatch, deadline).is_err());
            assert!(wire.authority == WireAuthority::PublicationPermitted);
            input
        });
        assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
        send_frame(&mut client, SAVED_LOCAL_CHAT_INPUT, &input, deadline).unwrap();
        for (challenge, response) in [
            (CHECK, LIVE),
            (DISPATCH_CHECK, DISPATCH_PERMIT),
            (CHECK, LIVE),
        ] {
            assert_eq!(read_header(&mut client, deadline).unwrap(), (challenge, 0));
            send_frame(&mut client, response, &[], deadline).unwrap();
        }
        assert_eq!(worker.join().unwrap(), input);
    }

    #[test]
    fn saved_local_chat_rejects_wrong_body_and_dispatch_frames() {
        for (tag, size, code) in [
            (ORCHESTRATION_INPUT, 5, "invalid"),
            (SAVED_LOCAL_CHAT_INPUT, 4, "invalid"),
            (SAVED_LOCAL_CHAT_INPUT, u32::MAX, "limit-exceeded"),
            (CANCEL, 0, "cancelled"),
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let [a, b, c, d] = size.to_be_bytes();
            client.write_all(&[tag, a, b, c, d]).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            assert!(receive_saved_local_chat_input(&mut server, 5, deadline)
                .unwrap()
                .is_none());
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (FAILURE, code.len())
            );
            assert_eq!(
                read_input_bytes(&mut client, code.len(), deadline).unwrap(),
                code.as_bytes()
            );
        }
        for (response, payload) in [
            (CANCEL, b"".as_slice()),
            (PUBLISH_PERMIT, b""),
            (DISPATCH_PERMIT, b"x"),
        ] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let peer = thread::spawn(move || {
                assert_eq!(
                    read_header(&mut client, deadline).unwrap(),
                    (DISPATCH_CHECK, 0)
                );
                send_frame(&mut client, response, payload, deadline).unwrap();
                client
            });
            let mut wire = Wire::new(server);
            wire.authority = WireAuthority::Live;
            assert!(wire
                .exchange_authority(AuthorityCheck::Dispatch, deadline)
                .is_err());
            assert!(wire.authority == WireAuthority::Live);
            assert_eq!(
                wire.stop.and_then(Stop::reply),
                Some(if response == CANCEL {
                    "cancelled"
                } else {
                    "invalid"
                })
            );
            assert!(wire
                .exchange_authority(AuthorityCheck::Dispatch, deadline)
                .is_err());
            let _client = peer.join().unwrap();
        }
    }

    #[test]
    fn saved_local_chat_result_requires_dispatch_and_keeps_raw_or_empty_responses() {
        use LegacyLocalChatHttpError as Transport;
        use LegacyLocalChatSourceError as Source;

        let role = ReplyRole::SavedLocalChat;
        assert!(!role.permits_publication());
        let dispatched = WireAuthority::PublicationPermitted;
        assert_eq!(role.validate_result(dispatched, b""), Ok(()));
        assert_eq!(role.validate_result(dispatched, &[255]), Ok(()));
        let mut result = vec![0; LEGACY_LOCAL_CHAT_RESPONSE_LIMIT];
        assert_eq!(role.validate_result(dispatched, &result), Ok(()));
        result.push(0);
        assert_eq!(
            role.validate_result(dispatched, &result),
            Err("invalid-response")
        );
        for unpermitted in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_eq!(role.validate_result(unpermitted, b"{}"), Err("unavailable"));
        }
        let declined = anyhow::Error::new(SavedLocalChatRequiresLegacyRequest);
        assert_eq!(
            role.failure_code(WireAuthority::Live, &declined),
            "legacy-request"
        );
        assert_eq!(role.failure_code(dispatched, &declined), "unavailable");
        for (error, code) in [
            (OriginalLocalChatPolicyError::Denied, "policy-model-denied"),
            (OriginalLocalChatPolicyError::Model, "policy-model-invalid"),
            (
                OriginalLocalChatPolicyError::Parameters,
                "policy-parameters-invalid",
            ),
        ] {
            let error = anyhow::Error::new(error);
            assert_eq!(role.failure_code(WireAuthority::Live, &error), code);
            assert_eq!(role.failure_code(dispatched, &error), "unavailable");
        }
        for (error, code) in [
            (
                OriginalLocalChatError::from(Source::SelectionChanged).into(),
                "denied",
            ),
            (
                OriginalLocalChatError::from(Transport::InvalidRequest).into(),
                "invalid",
            ),
            (
                OriginalLocalChatError::from(Transport::Revoked).into(),
                "cancelled",
            ),
            (
                OriginalLocalChatError::from(Transport::ResponseTooLarge).into(),
                "invalid-response",
            ),
            (
                OriginalLocalChatError::RegistryUnavailable.into(),
                "unavailable",
            ),
            (ConversationWriteRequiresLegacyRead.into(), "unavailable"),
        ] {
            assert_eq!(role.failure_code(WireAuthority::Live, &error), code);
            assert_eq!(role.failure_code(dispatched, &error), code);
        }
    }

    fn confirmation_terminal() -> serde_json::Value {
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../../packs/local.saved-conversation-rust/fixtures/legacy-confirmation-oracle.json"
        ))
        .unwrap();
        let mut terminal = oracle["turn"].clone();
        terminal["profile_id"] = "profile".into();
        terminal
    }

    fn confirmation_operation(caller: &str, terminal: &str) -> String {
        format!(r#", "conversation_confirmation":{{"caller":"{caller}","terminal":{terminal}}}"#)
    }

    fn append_oracle() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../packs/local.saved-conversation-rust/fixtures/legacy-append-oracle.json"
        ))
        .unwrap()
    }

    fn append_operation(request: &str) -> String {
        format!(r#", "conversation_append":{{"request":{request}}}"#)
    }

    #[test]
    fn append_uses_its_own_start_tag_and_size_limit() {
        let oracle = append_oracle();
        for role in ["user", "assistant"] {
            let request = serde_json::to_string_pretty(&oracle[role]["request"]).unwrap();
            let operation = append_operation(&request);
            let message = start_frame(&operation);
            assert!(parse_start(START, message.as_bytes()).is_err());
            let start = parse_start(START_APPEND, message.as_bytes()).unwrap();
            let NativeRegistryRequest::ConversationAppend {
                caller,
                request: raw,
                expected_revision,
            } = start.operation().unwrap()
            else {
                panic!("expected Conversation append");
            };
            assert_eq!(caller, ConversationAppendCaller::SavedTurn);
            assert_eq!(raw, request.as_bytes());
            assert_eq!(
                expected_revision,
                oracle[role]["request"]["expected_conversation_revision"]
                    .as_u64()
                    .unwrap(),
            );
            let mixed = start_frame(&format!("{operation}{PROVIDER_REQUEST}"));
            assert!(parse_start(START_APPEND, mixed.as_bytes())
                .unwrap()
                .operation()
                .is_err());
        }
        assert!(parse_start(START_APPEND, start_frame(PROVIDER_REQUEST).as_bytes()).is_err());
        for (tag, limit) in [
            (START, JSON_LIMIT),
            (START_APPEND, CONVERSATION_APPEND_LIMIT),
        ] {
            assert!(validate_start_size(tag, 0).is_err());
            assert!(validate_start_size(tag, limit).is_ok());
            assert!(validate_start_size(tag, limit + 1).is_err());
        }
        assert!(validate_start_size(PLAN, 2).is_err());
    }

    #[test]
    fn append_caller_is_exact_and_preserves_the_legacy_request() {
        let request = serde_json::to_string_pretty(&append_oracle()["user"]["request"]).unwrap();
        let message = |caller_field: &str| {
            start_frame(&format!(
                r#", "conversation_append":{{{caller_field},"request":{request}}}"#
            ))
        };
        for (field, expected) in [
            (
                r#""caller":"saved-turn""#,
                ConversationAppendCaller::SavedTurn,
            ),
            (
                r#""caller":"side-chat""#,
                ConversationAppendCaller::SideChat,
            ),
        ] {
            let wire = message(field);
            let start = parse_start(START_APPEND, wire.as_bytes()).unwrap();
            let NativeRegistryRequest::ConversationAppend {
                caller,
                request: raw,
                ..
            } = start.operation().unwrap()
            else {
                panic!("expected Conversation append");
            };
            assert_eq!(caller, expected);
            assert_eq!(raw, request.as_bytes());
        }
        for field in [
            r#""caller":"side_chat""#,
            r#""caller":"saved-reconcile""#,
            r#""caller":null"#,
            r#""caller":"saved-turn","caller":"side-chat""#,
            r#""Caller":"side-chat""#,
        ] {
            assert!(parse_start(START_APPEND, message(field).as_bytes()).is_err());
        }
    }

    #[test]
    fn append_rejects_ambiguous_fields_and_unbound_message_identity() {
        let oracle = append_oracle();
        let request = &oracle["user"]["request"];
        let rejected = |request: &str| {
            let message = start_frame(&append_operation(request));
            assert!(parse_start(START_APPEND, message.as_bytes())
                .and_then(|start| start.operation())
                .is_err());
        };
        rejected(&format!(
            r#"{{"profile_id":"defaults",{}"#,
            &request.to_string()[1..]
        ));
        rejected(&format!(
            r#"{{"conversation_id":"override",{}"#,
            &request.to_string()[1..]
        ));
        for (field, value) in [
            (
                "/message/id",
                serde_json::json!(oracle["assistant"]["request"]["message"]["id"]),
            ),
            ("/message/role", serde_json::json!("system")),
            ("/expected_conversation_revision", serde_json::json!(0)),
            ("/expected_conversation_revision", serde_json::json!(true)),
            (
                "/saved_input/request/conversation_id",
                serde_json::json!("other"),
            ),
            (
                "/saved_input/request/turn_id",
                serde_json::json!("invalid/id"),
            ),
        ] {
            let mut invalid = request.clone();
            *invalid.pointer_mut(field).unwrap() = value;
            rejected(&invalid.to_string());
        }
    }

    #[test]
    fn confirmation_start_preserves_the_exact_terminal_json_for_each_caller() {
        let terminal = serde_json::to_string_pretty(&confirmation_terminal()).unwrap();
        for (wire_role, expected) in [
            ("saved-turn", OriginalSavedReceiptRole::SavedTurn),
            ("saved-reconcile", OriginalSavedReceiptRole::SavedReconcile),
            ("side-chat-turn", OriginalSavedReceiptRole::SideChatTurn),
            (
                "side-chat-reconcile",
                OriginalSavedReceiptRole::SideChatReconcile,
            ),
        ] {
            let operation = confirmation_operation(wire_role, &terminal);
            let message = start_frame(&operation);
            let start = parse_start(START, message.as_bytes()).unwrap();
            assert!(parse_start(START_APPEND, message.as_bytes()).is_err());
            let NativeRegistryRequest::ConversationConfirmation {
                caller,
                conversation_id,
                terminal: raw,
            } = start.operation().unwrap()
            else {
                panic!("expected Conversation confirmation");
            };
            assert_eq!(caller, expected);
            assert_eq!(conversation_id, "conversation-1");
            assert_eq!(raw, terminal.as_bytes());
            let mixed = start_frame(&format!("{operation}{PROVIDER_REQUEST}"));
            assert!(serde_json::from_str::<Start<'_>>(&mixed)
                .unwrap()
                .operation()
                .is_err());
            let duplicate = start_frame(&format!("{operation}{operation}"));
            assert!(serde_json::from_str::<Start<'_>>(&duplicate).is_err());
        }
    }

    #[test]
    fn confirmation_start_rejects_unbound_or_malformed_terminal_evidence() {
        use serde_json::json;

        let terminal = confirmation_terminal();
        let check = |raw: &str| {
            let message = start_frame(&confirmation_operation("saved-turn", raw));
            let start: Start<'_> = serde_json::from_str(&message).unwrap();
            assert!(start.operation().is_err(), "{raw}");
        };
        for (field, invalid) in [
            ("profile_id", json!("other")),
            ("id", json!("../turn")),
            ("conversation_id", json!("different-conversation")),
            ("request_id", json!("saved-turn.unknown")),
            ("status", json!("running")),
            ("revision", json!(2)),
            ("conversation_revision", json!(true)),
            ("input_digest", json!("sha256:short")),
            ("result_reference", json!({})),
            ("unexpected", json!(0)),
        ] {
            let mut tampered = terminal.clone();
            tampered[field] = invalid;
            check(&tampered.to_string());
        }
        for (field, invalid) in [
            ("conversation_revision", json!(0)),
            ("conversation_revision", json!(42)),
            ("user_message_id", json!("bad")),
            ("outcome_digest", json!("bad")),
            ("unexpected", json!(null)),
        ] {
            let mut tampered = terminal.clone();
            tampered["result_reference"][field] = invalid;
            check(&tampered.to_string());
        }
        let mut missing = terminal.clone();
        missing.as_object_mut().unwrap().remove("result_reference");
        check(&missing.to_string());
        let raw = terminal.to_string();
        check(&format!(r#"{{"id":"duplicate",{}"#, &raw[1..]));
        check(&format!(
            "{{{}{}",
            " ".repeat(CONVERSATION_CONFIRMATION_LIMIT),
            &raw[1..]
        ));
        for operation in [
            confirmation_operation("shell", &raw),
            confirmation_operation("side-chat", &raw),
            confirmation_operation("side-chat-reconcile ", &raw),
            confirmation_operation("saved-turn", "null"),
            r#", "conversation_confirmation":null"#.to_owned(),
        ] {
            assert!(serde_json::from_str::<Start<'_>>(&start_frame(&operation)).is_err());
        }
    }

    #[test]
    fn conversation_write_fallback_requires_live_and_cannot_follow_publication() {
        for (role, limit) in [
            (
                ReplyRole::ConversationConfirmation,
                CONVERSATION_CONFIRMATION_LIMIT,
            ),
            (ReplyRole::ConversationAppend, CONVERSATION_APPEND_LIMIT),
        ] {
            assert!(role.permits_publication());
            for (authority, code) in [
                (WireAuthority::AwaitingLive, "unavailable"),
                (WireAuthority::Live, "requires-legacy-read"),
                (
                    WireAuthority::PublicationPermitted,
                    "publication-unconfirmed",
                ),
            ] {
                for error in [
                    ConversationWriteRequiresLegacyRead.into(),
                    NativeArtifactError::ConversationLimitBeforePublish.into(),
                ] {
                    assert_eq!(role.failure_code(authority, &error), code);
                }
                assert_eq!(role.result_limit(authority), (limit, code));
            }
            let denied = NativeArtifactError::Denied.into();
            assert_eq!(role.failure_code(WireAuthority::Live, &denied), "denied");
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &denied),
                "publication-unconfirmed"
            );
        }
    }

    #[test]
    fn conversation_title_reported_replacement_terminal_requires_its_exact_role_and_permit() {
        let error: anyhow::Error = NativeArtifactError::ConversationTitleReportedReplacement(
            tobkiri_store::StoreError::Io(std::io::Error::from_raw_os_error(libc::EIO)),
        )
        .into();
        let role = ReplyRole::ConversationTitleUpdate;
        assert_eq!(
            role.failure_code(WireAuthority::PublicationPermitted, &error),
            "conversation-title-replacement-reported-error"
        );
        for phase in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_ne!(
                role.failure_code(phase, &error),
                "conversation-title-replacement-reported-error"
            );
        }
        for other in [
            ReplyRole::ProviderRemotePublication,
            ReplyRole::ConversationAppend,
            ReplyRole::ConversationConfirmation,
            ReplyRole::ModelSave,
            ReplyRole::Provider,
        ] {
            for phase in [
                WireAuthority::AwaitingLive,
                WireAuthority::Live,
                WireAuthority::PublicationPermitted,
            ] {
                assert_ne!(
                    other.failure_code(phase, &error),
                    "conversation-title-replacement-reported-error"
                );
            }
        }
    }

    #[test]
    fn model_access_reported_replacement_requires_its_exact_permitted_role_and_error() {
        let role = ReplyRole::ProviderModelAccessPublication;
        let code = "provider-model-access-publication-replacement-reported-error";
        let io = || tobkiri_store::StoreError::Io(std::io::Error::from_raw_os_error(libc::EIO));
        let error = NativeArtifactError::ProviderModelAccessReportedReplacement(io()).into();
        assert_eq!(
            role.failure_code(WireAuthority::PublicationPermitted, &error),
            code
        );
        for authority in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_ne!(role.failure_code(authority, &error), code);
        }
        for error in [
            anyhow!(code),
            NativeArtifactError::ProviderRegistryPublicationUnconfirmed(io()).into(),
            NativeArtifactError::ConversationTitleReportedReplacement(io()).into(),
        ] {
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        for unrelated in [
            ReplyRole::ProviderRemotePublication,
            ReplyRole::ConversationTitleUpdate,
        ] {
            assert_eq!(
                unrelated.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        let raw = br#"{"provider_instance_id":"p","profile_id":"defaults","model_access":{},"store_revision":2.0}"#;
        assert!(role
            .validate_result(WireAuthority::PublicationPermitted, raw)
            .is_ok());
        assert!(role.validate_result(WireAuthority::Live, raw).is_err());
        assert!(role
            .validate_result(WireAuthority::PublicationPermitted, br#"{"saved":true}"#)
            .is_err());
    }

    #[test]
    fn conversation_title_reported_replacement_never_accepts_generic_or_forged_errors() {
        let role = ReplyRole::ConversationTitleUpdate;
        for error in [
            anyhow!("conversation-title-replacement-reported-error"),
            anyhow!("ConversationTitleReportedReplacement: input/output error"),
            std::io::Error::from_raw_os_error(libc::EIO).into(),
            NativeArtifactError::ConversationPublicationUnconfirmed(tobkiri_store::StoreError::Io(
                std::io::Error::from_raw_os_error(libc::EIO),
            ))
            .into(),
            NativeArtifactError::Denied.into(),
            SavedOrchestrationStepError::Capacity.into(),
        ] {
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
            for phase in [WireAuthority::AwaitingLive, WireAuthority::Live] {
                assert_ne!(
                    role.failure_code(phase, &error),
                    "conversation-title-replacement-reported-error"
                );
            }
        }
    }

    #[test]
    fn conversation_title_reported_replacement_wire_terminal_follows_permit_and_live_recheck() {
        let input = br#"{"conversation_id":"c","expected_conversation_revision":1,"patch":{"title":"new"}}"#;
        for cancel_permit in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert_eq!(
                    wire.receive_funded_input(input.len(), deadline).unwrap(),
                    input
                );
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                let permit = wire.exchange_authority(AuthorityCheck::Publication, deadline);
                if cancel_permit {
                    assert!(permit.is_err());
                    return;
                }
                permit.unwrap();
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                let error = NativeArtifactError::ConversationTitleReportedReplacement(
                    tobkiri_store::StoreError::Io(std::io::Error::from_raw_os_error(libc::EIO)),
                )
                .into();
                let code = ReplyRole::ConversationTitleUpdate.failure_code(wire.authority, &error);
                assert_eq!(code, "conversation-title-replacement-reported-error");
                send_frame(&mut wire.stream, FAILURE, code.as_bytes(), deadline).unwrap();
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (PUBLISH_CHECK, 0)
            );
            send_frame(
                &mut client,
                if cancel_permit {
                    CANCEL
                } else {
                    PUBLISH_PERMIT
                },
                &[],
                deadline,
            )
            .unwrap();
            if !cancel_permit {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
                send_frame(&mut client, LIVE, &[], deadline).unwrap();
                let code = b"conversation-title-replacement-reported-error";
                assert_eq!(
                    read_header(&mut client, deadline).unwrap(),
                    (FAILURE, code.len())
                );
                assert_eq!(
                    read_input_bytes(&mut client, code.len(), deadline).unwrap(),
                    code
                );
            }
            worker.join().unwrap();
            assert!(
                read_header(&mut client, deadline).is_err(),
                "no success or second terminal follows a reported failure"
            );
        }
    }

    #[test]
    fn conversation_title_ack_fallback_and_source_classes_require_the_exact_phase() {
        let role = ReplyRole::ConversationTitleUpdate;
        let owner = br#"{"action":"updated","conversation":{"title":-0.0},"store_revision":123456789012345678901234567890}"#;
        assert!(
            role.uses_funded_input()
                && role.permits_publication()
                && role.reports_uncertain_publication()
        );
        assert!(role.effect_check() == Some(AuthorityCheck::Publication));
        assert!(role
            .validate_result(WireAuthority::PublicationPermitted, owner)
            .is_ok());
        for phase in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_eq!(role.validate_result(phase, owner), Err("unavailable"));
        }
        for raw in [
            b"{}".as_slice(),
            br#"{"action":"updated","conversation":{},"store_revision":true}"#,
            br#"{"action":"updated","conversation":{},"store_revision":1,"extra":true}"#,
        ] {
            assert_eq!(
                role.validate_result(WireAuthority::PublicationPermitted, raw),
                Err("publication-unconfirmed")
            );
        }
        let preclock =
            NativeRegistryRequest::check_conversation_title_document_capacity(None, b"null")
                .unwrap_err();
        assert_eq!(
            role.failure_code(WireAuthority::Live, &preclock),
            "conversation-title-preclock-owner-required"
        );
        assert_eq!(
            role.failure_code(WireAuthority::AwaitingLive, &preclock),
            "unavailable"
        );
        for error in [
            preclock,
            NativeArtifactError::ConversationLimitBeforePublish.into(),
            NativeArtifactError::Denied.into(),
            SavedOrchestrationStepError::Capacity.into(),
            anyhow!("fuel exhausted"),
            anyhow!("conversation-title-preclock-owner-required"),
        ] {
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        for error in [
            NativeArtifactError::ConversationLimitBeforePublish.into(),
            NativeArtifactError::Denied.into(),
            SavedOrchestrationStepError::Capacity.into(),
            anyhow!("conversation-title-source-failure"),
            anyhow!("conversation-title-limit"),
        ] {
            assert_ne!(
                role.failure_code(WireAuthority::Live, &error),
                "conversation-title-preclock-owner-required"
            );
            assert_ne!(
                role.failure_code(WireAuthority::Live, &error),
                "conversation-title-source-failure"
            );
        }
    }

    #[test]
    fn conversation_title_source_codes_are_a_closed_original_class_projection() {
        for (reason, expected) in [
            (
                "conversation-title-target-missing",
                "conversation-title-source-not-found",
            ),
            (
                "conversation-title-parent-missing",
                "conversation-title-source-not-found",
            ),
            (
                "conversation-title-revision-stale",
                "conversation-title-source-conflict",
            ),
            (
                "conversation-title-document-invalid",
                "conversation-title-source-value-error",
            ),
            (
                "conversation-title-context-link-invalid",
                "conversation-title-source-value-error",
            ),
            (
                "conversation-title-source-failure",
                "conversation-title-source-failure",
            ),
        ] {
            assert_eq!(conversation_title_source_code(reason), Some(expected));
        }
        for reason in [
            "conversation-title-limit",
            "conversation-title-requires-legacy-owner",
            "conversation-title-resource",
            "denied",
            "conversation-title-source-failure ",
            "arbitrary",
        ] {
            assert_eq!(conversation_title_source_code(reason), None);
        }
    }

    #[test]
    fn conversation_title_start_requires_its_own_closed_funded_operation() {
        let field = r#", "conversation_title_update":{"input_bytes":64}"#;
        let frame = start_frame(field);
        let request = parse_start(START, frame.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(matches!(
            request,
            RequestStart::ConversationTitleUpdate { input_bytes: 64 }
        ));
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        assert!(request.has_launch_proof(
            &VerifiedRegistryLaunch::test_conversation_title_update_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(
            &VerifiedRegistryLaunch::test_provider_public_prepare_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(&VerifiedRegistryLaunch::test_proof(identity, "catalog")));
        for tag in [START_APPEND, START_UI_PREFERENCES] {
            assert!(parse_start(tag, frame.as_bytes()).is_err());
        }
        for other in [
            PROVIDER_REQUEST,
            r#", "apply":{}"#,
            r#", "provider_public_prepare":{"input_bytes":1}"#,
            r#", "provider_remote_publication":{"input_bytes":1}"#,
            r#", "model_access_effect_validation":{"input_bytes":1}"#,
            r#", "model_list":{}"#,
        ] {
            let frame = start_frame(&format!("{field}{other}"));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        for body in [
            "null",
            r#"{"input_bytes":1,"credential_handle":"credential:x"}"#,
            r#"{"input_bytes":1,"key_value":"synthetic"}"#,
        ] {
            assert!(parse_start(
                START,
                start_frame(&format!(r#", "conversation_title_update":{body}"#)).as_bytes()
            )
            .is_err());
        }
        for size in [0, 1024 * 1024 + 1] {
            let frame = start_frame(&format!(
                r#", "conversation_title_update":{{"input_bytes":{size}}}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn model_access_publication_start_requires_its_own_closed_funded_operation() {
        let field = r#", "provider_model_access_publication":{"input_bytes":64}"#;
        let request = parse_start(START, start_frame(field).as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(matches!(
            request,
            RequestStart::ProviderModelAccessPublication { input_bytes: 64 }
        ));
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "defaults".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        assert!(request.has_launch_proof(
            &VerifiedRegistryLaunch::test_model_access_publication_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(
            &VerifiedRegistryLaunch::test_remote_provider_publication_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(
            &VerifiedRegistryLaunch::test_model_access_effect_validation_proof(identity, "catalog")
        ));
        for other in [
            PROVIDER_REQUEST,
            r#", "conversation_title_update":{"input_bytes":1}"#,
            r#", "provider_remote_publication":{"input_bytes":1}"#,
            r#", "model_access_effect_validation":{"input_bytes":1}"#,
            r#", "model_list":{}"#,
        ] {
            let frame = start_frame(&format!("{field}{other}"));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        for size in [
            0,
            NativeRegistryRequest::MODEL_ACCESS_PUBLICATION_REPLY_LIMIT + 1,
        ] {
            let frame = start_frame(&format!(
                r#", "provider_model_access_publication":{{"input_bytes":{size}}}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
    }

    #[test]
    fn remote_provider_publication_start_requires_its_own_closed_funded_operation() {
        let field = r#", "provider_remote_publication":{"input_bytes":64}"#;
        let frame = start_frame(field);
        let request = parse_start(START, frame.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(matches!(
            request,
            RequestStart::ProviderRemotePublication { input_bytes: 64 }
        ));
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        assert!(request.has_launch_proof(
            &VerifiedRegistryLaunch::test_remote_provider_publication_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(
            &VerifiedRegistryLaunch::test_provider_public_prepare_proof(
                identity.clone(),
                "catalog"
            )
        ));
        assert!(!request.has_launch_proof(&VerifiedRegistryLaunch::test_proof(identity, "catalog")));
        for tag in [START_APPEND, START_UI_PREFERENCES] {
            assert!(parse_start(tag, frame.as_bytes()).is_err());
        }
        for other in [
            PROVIDER_REQUEST,
            r#", "apply":{}"#,
            r#", "provider_public_prepare":{"input_bytes":1}"#,
            r#", "model_access_effect_validation":{"input_bytes":1}"#,
            r#", "model_list":{}"#,
        ] {
            let frame = start_frame(&format!("{field}{other}"));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        for body in [
            "null",
            r#"{"input_bytes":1,"credential_handle":"credential:x"}"#,
            r#"{"input_bytes":1,"key_value":"synthetic"}"#,
        ] {
            assert!(parse_start(
                START,
                start_frame(&format!(r#", "provider_remote_publication":{body}"#)).as_bytes()
            )
            .is_err());
        }
        for size in [0, 1024 * 1024 + 1] {
            let frame = start_frame(&format!(
                r#", "provider_remote_publication":{{"input_bytes":{size}}}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn remote_provider_publication_ack_and_fallback_are_fenced_by_actual_authority_phase() {
        let role = ReplyRole::ProviderRemotePublication;
        let ack = NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED;
        assert!(
            role.uses_funded_input()
                && role.permits_publication()
                && role.reports_uncertain_publication()
        );
        assert!(role.effect_check() == Some(AuthorityCheck::Publication));
        assert!(role
            .validate_result(WireAuthority::PublicationPermitted, ack)
            .is_ok());
        for authority in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_eq!(role.validate_result(authority, ack), Err("unavailable"));
        }
        for invalid in [
            b"{}".as_slice(),
            br#"{"saved":false}"#,
            br#"{"saved":true }"#,
            br#"{"saved":true,"provider":{}}"#,
        ] {
            assert_eq!(
                role.validate_result(WireAuthority::PublicationPermitted, invalid),
                Err("publication-unconfirmed")
            );
        }
        let document = format!(r#"{{"fixture":"{}"}}"#, "\\\\".repeat(300_000));
        let preclock = NativeRegistryRequest::check_remote_publication_document_capacity(Some(
            document.as_bytes(),
        ))
        .unwrap_err();
        assert_eq!(
            role.failure_code(WireAuthority::Live, &preclock),
            "provider-remote-publication-preclock-owner-required"
        );
        assert_eq!(
            role.failure_code(WireAuthority::AwaitingLive, &preclock),
            "unavailable"
        );
        for error in [
            preclock,
            NativeArtifactError::ProviderRegistryLimitBeforePublish.into(),
            NativeArtifactError::Denied.into(),
            SavedOrchestrationStepError::Capacity.into(),
            anyhow!("fuel exhausted"),
            anyhow!("provider-remote-publication-preclock-owner-required"),
        ] {
            assert_eq!(
                role.failure_code(WireAuthority::PublicationPermitted, &error),
                "publication-unconfirmed"
            );
        }
        for error in [
            NativeArtifactError::ProviderRegistryLimitBeforePublish.into(),
            NativeArtifactError::Denied.into(),
            SavedOrchestrationStepError::Capacity.into(),
            anyhow!("provider-remote-publication-limit"),
        ] {
            assert_ne!(
                role.failure_code(WireAuthority::Live, &error),
                "provider-remote-publication-preclock-owner-required"
            );
        }
    }

    #[test]
    fn conversation_title_wire_funds_once_and_requires_final_permit_before_owner_result() {
        let input = br#"{"conversation_id":"c","expected_conversation_revision":123456789012345678901234567890,"patch":{"title":-0.0}}"#;
        for cancel_permit in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert_eq!(
                    wire.receive_funded_input(input.len(), deadline).unwrap(),
                    input
                );
                assert!(wire.receive_funded_input(input.len(), deadline).is_err());
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                let permitted = wire.exchange_authority(AuthorityCheck::Publication, deadline);
                if cancel_permit {
                    assert!(permitted.is_err());
                    return;
                }
                permitted.unwrap();
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                assert!(wire.authority == WireAuthority::PublicationPermitted);
                ReplyRole::ConversationTitleUpdate
                    .validate_result(
                        wire.authority,
                        br#"{"action":"updated","conversation":{"title":-0.0},"store_revision":123456789012345678901234567890}"#,
                    )
                    .unwrap();
                send_frame(
                    &mut wire.stream,
                    PLAN,
                    br#"{"action":"updated","conversation":{"title":-0.0},"store_revision":123456789012345678901234567890}"#,
                    deadline,
                )
                .unwrap();
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (PUBLISH_CHECK, 0)
            );
            send_frame(
                &mut client,
                if cancel_permit {
                    CANCEL
                } else {
                    PUBLISH_PERMIT
                },
                &[],
                deadline,
            )
            .unwrap();
            if !cancel_permit {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
                send_frame(&mut client, LIVE, &[], deadline).unwrap();
                let ack = br#"{"action":"updated","conversation":{"title":-0.0},"store_revision":123456789012345678901234567890}"#;
                assert_eq!(
                    read_header(&mut client, deadline).unwrap(),
                    (PLAN, ack.len())
                );
                assert_eq!(
                    read_input_bytes(&mut client, ack.len(), deadline).unwrap(),
                    ack
                );
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn remote_provider_publication_wire_funds_once_and_requires_final_permit_before_ack() {
        let input = br#"{"prepared_record":{},"credential_handle":"credential:ack","expected_revision":9007199254740993}"#;
        for cancel_permit in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert_eq!(
                    wire.receive_funded_input(input.len(), deadline).unwrap(),
                    input
                );
                assert!(wire.receive_funded_input(input.len(), deadline).is_err());
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                let permitted = wire.exchange_authority(AuthorityCheck::Publication, deadline);
                if cancel_permit {
                    assert!(permitted.is_err());
                    return;
                }
                permitted.unwrap();
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                assert!(wire.authority == WireAuthority::PublicationPermitted);
                ReplyRole::ProviderRemotePublication
                    .validate_result(
                        wire.authority,
                        NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED,
                    )
                    .unwrap();
                send_frame(
                    &mut wire.stream,
                    PLAN,
                    NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED,
                    deadline,
                )
                .unwrap();
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (PUBLISH_CHECK, 0)
            );
            send_frame(
                &mut client,
                if cancel_permit {
                    CANCEL
                } else {
                    PUBLISH_PERMIT
                },
                &[],
                deadline,
            )
            .unwrap();
            if !cancel_permit {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
                send_frame(&mut client, LIVE, &[], deadline).unwrap();
                let ack = NativeRegistryRequest::PROVIDER_REMOTE_PUBLICATION_SAVED;
                assert_eq!(
                    read_header(&mut client, deadline).unwrap(),
                    (PLAN, ack.len())
                );
                assert_eq!(
                    read_input_bytes(&mut client, ack.len(), deadline).unwrap(),
                    ack
                );
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn model_access_effect_start_is_closed_funded_and_bound_to_its_coordinator() {
        let operation = r#", "model_access_effect_validation":{"input_bytes":64}"#;
        let frame = start_frame(operation);
        let start = parse_start(START, frame.as_bytes()).unwrap();
        let request = start.request_start().unwrap();
        assert!(matches!(
            request,
            RequestStart::ModelAccessEffectValidation { input_bytes: 64 }
        ));
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let unrelated = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let effect =
            VerifiedRegistryLaunch::test_model_access_effect_validation_proof(identity, "catalog");
        assert!(!request.has_launch_proof(&unrelated));
        assert!(request.has_launch_proof(&effect));
        assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes()).is_err());
        for other in [
            PROVIDER_REQUEST,
            r#", "provider_public_prepare":{"input_bytes":1}"#,
            r#", "apply":{}"#,
            r#", "model_list":{}"#,
        ] {
            let frame = start_frame(&format!("{operation}{other}"));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        for body in [
            "null",
            r#"{"input_bytes":1,"role":"model-access-read"}"#,
            r#"{"input_bytes":1,"apply":{}}"#,
        ] {
            let frame = start_frame(&format!(r#", "model_access_effect_validation":{body}"#));
            assert!(parse_start(START, frame.as_bytes()).is_err());
        }
        for size in [0, 2 * 1024 * 1024 + 65] {
            let frame = start_frame(&format!(
                r#", "model_access_effect_validation":{{"input_bytes":{size}}}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn model_access_effect_reply_is_exact_live_only_and_never_a_publish_role() {
        let role = ReplyRole::ModelAccessEffectValidation;
        let valid = NativeRegistryRequest::MODEL_ACCESS_EFFECT_VALID;
        assert_eq!(valid, br#"{"valid":true}"#);
        assert!(role.uses_funded_input());
        assert!(!role.permits_publication());
        assert!(role.effect_check().is_none());
        assert!(!role.reports_uncertain_publication());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (valid.len(), "limit-exceeded")
        );
        assert!(role.validate_result(WireAuthority::Live, valid).is_ok());
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(authority, valid), Err("unavailable"));
        }
        for invalid in [
            b"{}".as_slice(),
            br#"{"valid":false}"#,
            br#"{"valid":true }"#,
            b"true",
        ] {
            assert!(role.validate_result(WireAuthority::Live, invalid).is_err());
        }
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::Live,
            WireAuthority::PublicationPermitted,
        ] {
            for text in [
                "model-access-effect-invalid",
                "model-access-effect-canonical",
                "model-access-effect-input-limit",
            ] {
                assert_eq!(
                    role.failure_code(authority, &anyhow!("{text}")),
                    "unavailable"
                );
            }
            assert_eq!(
                role.failure_code(authority, &NativeArtifactError::Denied.into()),
                "denied"
            );
            assert_eq!(
                role.failure_code(authority, &ModelRegistryRequiresLegacyRead.into()),
                "unavailable"
            );
        }
    }

    #[test]
    fn model_access_effect_wire_retains_raw_body_and_rechecks_without_publish_frames() {
        for cancelled in [false, true] {
            let input = br#"{"request":{"expected_revision":true,"policy":-0.0},"plan":{"expected_revision":1,"policy":1.0000000000000001}}"#;
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert!(!wire.funded_input_received);
                assert_eq!(
                    wire.receive_funded_input(input.len(), deadline).unwrap(),
                    input
                );
                for index in 0..5 {
                    let live = wire.exchange_authority(AuthorityCheck::Live, deadline);
                    if cancelled && index == 2 {
                        assert!(live.is_err());
                        return;
                    }
                    live.unwrap();
                }
                assert!(wire.receive_funded_input(input.len(), deadline).is_err());
                send_frame(
                    &mut wire.stream,
                    PLAN,
                    NativeRegistryRequest::MODEL_ACCESS_EFFECT_VALID,
                    deadline,
                )
                .unwrap();
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            for index in 0..5 {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
                send_frame(
                    &mut client,
                    if cancelled && index == 2 {
                        CANCEL
                    } else {
                        LIVE
                    },
                    &[],
                    deadline,
                )
                .unwrap();
                if cancelled && index == 2 {
                    break;
                }
            }
            if !cancelled {
                let valid = NativeRegistryRequest::MODEL_ACCESS_EFFECT_VALID;
                assert_eq!(
                    read_header(&mut client, deadline).unwrap(),
                    (PLAN, valid.len())
                );
                assert_eq!(
                    read_input_bytes(&mut client, valid.len(), deadline).unwrap(),
                    valid
                );
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn public_provider_prepare_start_requires_its_exact_proof_and_closed_funded_body() {
        let frame = start_frame(r#", "provider_public_prepare":{"input_bytes":128}"#);
        let start = parse_start(START, frame.as_bytes()).unwrap();
        let request = start.request_start().unwrap();
        assert!(matches!(
            request,
            RequestStart::ProviderPublicPrepare { input_bytes: 128 }
        ));
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let old = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        let public =
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity, "catalog");
        assert!(!request.has_launch_proof(&old));
        assert!(request.has_launch_proof(&public));
        assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes()).is_err());
        for operation in [
            r#", "provider_public_prepare":null"#,
            r#", "provider_public_prepare":{"input_bytes":128,"apply":{}}"#,
            r#", "provider_public_prepare":{"input_bytes":128,"key_value":"private-fixture"}"#,
        ] {
            assert!(parse_start(START, start_frame(operation).as_bytes()).is_err());
        }
        for other in [PROVIDER_REQUEST, r#", "apply":{}"#, r#", "model_list":{}"#] {
            let frame = start_frame(&format!(
                r#", "provider_public_prepare":{{"input_bytes":128}}{other}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        for size in [0, JSON_LIMIT + 1] {
            let frame = start_frame(&format!(
                r#", "provider_public_prepare":{{"input_bytes":{size}}}"#
            ));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start()
                .is_err());
        }
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn public_provider_prepare_transport_has_no_publication_role_or_unchecked_fallback() {
        let role = ReplyRole::ProviderPublicPrepare;
        assert!(role.uses_funded_input());
        assert!(!role.permits_publication());
        assert!(role.effect_check().is_none());
        assert!(!role.reports_uncertain_publication());
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, b"{}"),
            Err("unavailable")
        );
        assert_eq!(
            role.validate_result(WireAuthority::PublicationPermitted, b"{}"),
            Err("unavailable")
        );
        assert!(role.validate_result(WireAuthority::Live, b"{}").is_ok());
        // Text alone never mints one of the fixed source failures. Ordinary
        // admission denial retains its meaning before and after the live check.
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::Live,
            WireAuthority::PublicationPermitted,
        ] {
            let denied = anyhow::Error::from(NativeArtifactError::Denied);
            assert_eq!(role.failure_code(authority, &denied), "denied");
            let text = anyhow!("provider-prepare-profile-invalid");
            assert_eq!(role.failure_code(authority, &text), "unavailable");
            assert_eq!(
                ReplyRole::Provider.failure_code(authority, &text),
                "unavailable"
            );
        }
        for (error, expected) in [
            (SavedOrchestrationStepError::Invalid, "invalid"),
            (SavedOrchestrationStepError::Capacity, "limit-exceeded"),
        ] {
            assert_eq!(
                role.failure_code(WireAuthority::AwaitingLive, &error.into()),
                expected
            );
        }
        let compatibility = NativeArtifactError::ProviderRegistryLimitBeforePublish.into();
        assert_eq!(
            role.failure_code(WireAuthority::AwaitingLive, &compatibility),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(WireAuthority::Live, &compatibility),
            "legacy-read-required"
        );
        assert_eq!(
            role.failure_code(WireAuthority::PublicationPermitted, &compatibility),
            "unavailable"
        );
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (JSON_LIMIT, "limit-exceeded")
        );
    }

    #[test]
    fn public_provider_prepare_wire_receives_one_body_then_rechecks_each_observation() {
        for cancelled in [false, true] {
            let input = br#"{"request":{"connection_name":"remote","protocol":"anthropic","endpoint":"https://example.test/v1"},"request_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert!(!wire.funded_input_received);
                assert_eq!(
                    wire.receive_funded_input(input.len(), deadline).unwrap(),
                    input
                );
                assert!(wire.funded_input_received);
                // The physical Registry callback checks before/after each of
                // its two observations; cancellation cannot reuse prior LIVE.
                for index in 0..4 {
                    let checked = wire.exchange_authority(AuthorityCheck::Live, deadline);
                    if cancelled && index == 2 {
                        assert!(checked.is_err());
                        return;
                    }
                    checked.unwrap();
                }
                assert!(wire.receive_funded_input(input.len(), deadline).is_err());
                send_frame(&mut wire.stream, PLAN, b"{}", deadline).unwrap();
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            for index in 0..4 {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
                send_frame(
                    &mut client,
                    if cancelled && index == 2 {
                        CANCEL
                    } else {
                        LIVE
                    },
                    &[],
                    deadline,
                )
                .unwrap();
                if cancelled && index == 2 {
                    break;
                }
            }
            if !cancelled {
                assert_eq!(read_header(&mut client, deadline).unwrap(), (PLAN, 2));
                assert_eq!(read_input_bytes(&mut client, 2, deadline).unwrap(), b"{}");
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn start_distinguishes_provider_prepare_apply_and_registry_reads() {
        let prepare = start_frame(PROVIDER_REQUEST);
        let prepare: Start<'_> = serde_json::from_str(&prepare).unwrap();
        assert!(prepare.apply.is_none());
        assert_eq!(prepare.request.as_ref().unwrap().connection_name, "local");
        assert!(matches!(
            prepare.operation().unwrap(),
            NativeRegistryRequest::Provider { apply: None, .. }
        ));

        // Leave semantic checks, including duplicate object keys, to the Core.
        let plan = r#"{"record": {"name":"ä", "name":"same"}}"#;
        let apply = start_frame(&format!(r#"{PROVIDER_REQUEST}, "apply": {plan}"#));
        let apply: Start<'_> = serde_json::from_str(&apply).unwrap();
        assert_eq!(apply.apply.unwrap().get(), plan);
        let list = start_frame(r#", "model_list": {}"#);
        let list: Start<'_> = serde_json::from_str(&list).unwrap();
        assert!(matches!(
            list.operation().unwrap(),
            NativeRegistryRequest::ModelList
        ));
    }

    #[test]
    fn provider_snapshot_start_decodes_the_closed_role_set() {
        use tobkiri_harness_native::OriginalReviewerHealthRole;
        use OriginalProviderSnapshotRole::{
            Adapter, CommandDatasource, ConversationCompleteHealth, Gateway, GatewayHealth,
            ModelAccessCatalog, ModelAccessRead, ModelSave, ModelSearch, ReviewerHealth,
            ShellSettings,
        };

        let assert_role = |name: &str, expected| {
            let frame = start_frame(&format!(r#", "provider_snapshot":{{"role":"{name}"}}"#));
            let start = parse_start(START, frame.as_bytes()).unwrap();
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            assert!(matches!(
                start.operation().unwrap(),
                NativeRegistryRequest::ProviderSnapshot { role } if role == expected
            ));
        };
        for (name, expected) in [
            ("generate", OriginalSavedLocalChatRole::Generate),
            ("stream", OriginalSavedLocalChatRole::Stream),
            (
                "side-chat-generate",
                OriginalSavedLocalChatRole::SideChatGenerate,
            ),
            (
                "side-chat-stream",
                OriginalSavedLocalChatRole::SideChatStream,
            ),
        ] {
            assert_role(name, Adapter(expected));
        }
        for (name, role) in [
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
        ] {
            for (prefix, side_chat) in [("", false), ("side-chat-", true)] {
                assert_role(
                    &format!("{prefix}gateway-{name}"),
                    Gateway { role, side_chat },
                );
                assert_role(
                    &format!("{prefix}gateway-health-{name}"),
                    GatewayHealth { role, side_chat },
                );
            }
        }
        assert_role("shell-settings", ShellSettings);
        assert_role("model-save", ModelSave);
        assert_role("model-search", ModelSearch);
        assert_role("command-datasource", CommandDatasource);
        assert_role("model-access-read", ModelAccessRead);
        assert_role("model-access-catalog", ModelAccessCatalog);
        assert_role("conversation-complete-health", ConversationCompleteHealth);
        assert_role(
            "reviewer-health-quote",
            ReviewerHealth(OriginalReviewerHealthRole::Quote),
        );
        assert_role(
            "reviewer-health-generate",
            ReviewerHealth(OriginalReviewerHealthRole::Generate),
        );
    }

    #[test]
    fn model_access_provider_snapshot_accepts_only_its_named_role() {
        for role in ["model-access-read", "model-access-catalog"] {
            let positional = start_frame(&format!(r#", "provider_snapshot":["{role}"]"#));
            assert!(parse_start(START, positional.as_bytes()).is_err());
            for extra in [
                r#", "entry":"run.advance""#,
                r#", "entry":null"#,
                r#", "input_bytes":32"#,
                r#", "body":{}"#,
                r#", "profile_id":"elsewhere""#,
                r#", "connection_id":"provider""#,
                r#", "settings_projection":true"#,
                r#", "role":"model-access-read""#,
            ] {
                let frame = start_frame(&format!(
                    r#", "provider_snapshot":{{"role":"{role}"{extra}}}"#
                ));
                assert!(
                    parse_start(START, frame.as_bytes()).is_err(),
                    "{role}{extra}"
                );
            }
            let multiple = start_frame(&format!(
                r#", "provider_snapshot":{{"role":"{role}"}}, "saved_orchestration":{{"input_bytes":32}}"#
            ));
            let start = parse_start(START, multiple.as_bytes()).unwrap();
            assert!(start.operation().is_err());
        }
    }

    #[test]
    fn workflow_provider_snapshot_start_decodes_exact_callers_and_entries() {
        use tobkiri_harness_native::OriginalWorkflowHealthCaller;
        use OriginalWorkflowSnapshotCaller::{
            AudioSpeech, AudioTranscribe, Messages, MessagesAdapter, Text, TextAdapter,
        };
        use OriginalWorkflowSnapshotEntry::{
            Advance, Cancel, Selected, StepExecute, StepResume, StepRetry,
        };

        for (entry_name, entry) in [
            ("run.advance", Advance),
            ("run.cancel", Cancel),
            ("run.selected", Selected),
            ("run.step.execute", StepExecute),
            ("run.step.resume", StepResume),
            ("run.step.retry", StepRetry),
        ] {
            let workflow = |caller| OriginalProviderSnapshotRole::Workflow { caller, entry };
            let health = |caller| OriginalProviderSnapshotRole::WorkflowHealth { caller, entry };
            for (role_name, expected) in [
                ("workflow-text", workflow(Text)),
                ("workflow-messages", workflow(Messages)),
                ("workflow-text-adapter", workflow(TextAdapter)),
                ("workflow-messages-adapter", workflow(MessagesAdapter)),
                ("workflow-audio-transcribe", workflow(AudioTranscribe)),
                ("workflow-audio-speech", workflow(AudioSpeech)),
                (
                    "workflow-health-text",
                    health(OriginalWorkflowHealthCaller::Text),
                ),
                (
                    "workflow-health-messages",
                    health(OriginalWorkflowHealthCaller::Messages),
                ),
            ] {
                let fields = format!(
                    r#", "provider_snapshot":{{"role":"{role_name}","entry":"{entry_name}"}}"#
                );
                let frame = start_frame(&fields);
                let start = parse_start(START, frame.as_bytes()).unwrap();
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
                assert!(matches!(
                    start.operation().unwrap(),
                    NativeRegistryRequest::ProviderSnapshot { role } if role == expected
                ));
            }
        }
    }

    #[test]
    fn start_rejects_nonobject_plans_and_extra_envelope_fields() {
        for extra in [
            r#","plan":{}"#,
            r#","plan":{},"apply":{}"#,
            r#","apply":"{}""#,
            r#","apply":42"#,
            r#","apply":{},"apply":{}"#,
            r#","apply":{},"approved":true"#,
            r#","apply":null"#,
            r#","apply":[] "#,
        ] {
            let payload = start_frame(&format!("{PROVIDER_REQUEST}{extra}"));
            assert!(
                serde_json::from_str::<Start<'_>>(&payload).is_err(),
                "{extra}"
            );
        }
        for extra in [
            r#", "request":null, "model_list":{}"#,
            r#", "model_list":null"#,
            r#", "model_list":true"#,
            r#", "model_list":{"profile_id":"elsewhere"}"#,
            r#", "model_list":{}, "model_list":{}"#,
            r#", "provider_snapshot":null"#,
            r#", "provider_snapshot":["stream"]"#,
            r#", "provider_snapshot":{}"#,
            r#", "provider_snapshot":{"role":"quote-generate"}"#,
            r#", "provider_snapshot":{"role":"side-chat-quote-stream"}"#,
            r#", "provider_snapshot":{"role":"gateway-side-chat-stream"}"#,
            r#", "provider_snapshot":{"role":"side-chat-gateway-quote-health-stream"}"#,
            r#", "provider_snapshot":{"role":"gateway-health-quote-reconcile"}"#,
            r#", "provider_snapshot":{"role":"conversation-complete-health","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"conversation-complete-health","input_bytes":32}"#,
            r#", "provider_snapshot":{"role":"conversation-complete-health","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"conversation-complete-health-stream"}"#,
            r#", "provider_snapshot":{"role":"reviewer-health-stream"}"#,
            r#", "provider_snapshot":{"role":"reviewer-health-quote","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"reviewer-health-quote","input_bytes":32}"#,
            r#", "provider_snapshot":{"role":"reviewer-health-generate","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"reviewer-health-generate","settings_projection":true}"#,
            r#", "provider_snapshot":{"role":"gateway-health-quote-stream","delivery_mode":"incremental"}"#,
            r#", "provider_snapshot":{"role":"gateway-health-stream","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"gateway-health-stream","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"side-chat-gateway-health-stream","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"side-chat-gateway-health-stream","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"side-chat-gateway-health-stream","role":"gateway-health-stream"}"#,
            r#", "provider_snapshot":{"role":{"role":"generate","side_chat":true}}"#,
            r#", "provider_snapshot":{"role":"gateway-quote-stream","side_chat":true}"#,
            r#", "provider_snapshot":{"role":"stream","role":"generate"}"#,
            r#", "provider_snapshot":{"role":"stream","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"stream","settings_projection":true}"#,
            r#", "provider_snapshot":{"role":"shell-settings","settings_projection":false}"#,
            r#", "provider_snapshot":{"role":"model-save","settings_projection":false}"#,
            r#", "provider_snapshot":{"role":"model-search","settings_projection":false}"#,
            r#", "provider_snapshot":{"role":"model-search","query":"example"}"#,
            r#", "provider_snapshot":{"role":"command-datasource","settings_projection":false}"#,
            r#", "provider_snapshot":{"role":"command-datasource","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"command-data-source"}"#,
            r#", "provider_snapshot":{"role":"stream","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"gateway-generate","entry":null}"#,
            r#", "provider_snapshot":{"role":"model-search","entry":"run.step.resume"}"#,
            r#", "provider_snapshot":{"role":"workflow-text"}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":null}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":false}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"advance"}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"run.step.cancel"}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"run.advance","entry":"run.cancel"}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"run.advance","input_bytes":32}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"run.advance","settings_projection":true}"#,
            r#", "provider_snapshot":{"role":"workflow-text","entry":"run.advance","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"workflow-text-adapter"}"#,
            r#", "provider_snapshot":{"role":"workflow-messages-adapter","entry":null}"#,
            r#", "provider_snapshot":{"role":"workflow-text-adapter","entry":"run.step.cancel"}"#,
            r#", "provider_snapshot":{"role":"workflow-messages-adapter","entry":"run.advance","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"workflow-generate-adapter","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"workflow-stream","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"workflow-health-text"}"#,
            r#", "provider_snapshot":{"role":"workflow-health-messages","entry":null}"#,
            r#", "provider_snapshot":{"role":"workflow-health-text","entry":"run.resume"}"#,
            r#", "provider_snapshot":{"role":"workflow-health-text","entry":"run.advance","input_bytes":32}"#,
            r#", "provider_snapshot":{"role":"workflow-health-messages","entry":"run.advance","profile_id":"elsewhere"}"#,
            r#", "provider_snapshot":{"role":"workflow-health-text-adapter","entry":"run.advance"}"#,
            r#", "provider_snapshot":{"role":"workflow-health-audio-speech","entry":"run.advance"}"#,
            r#", "provider_snapshot":["workflow-text","run.advance"]"#,
            r#", "provider_snapshot":{"role":"stream"}, "provider_snapshot":{"role":"stream"}"#,
        ] {
            let payload = start_frame(extra);
            assert!(
                serde_json::from_str::<Start<'_>>(&payload).is_err(),
                "{extra}"
            );
        }
        for extra in [
            String::new(),
            format!(r#"{PROVIDER_REQUEST}, "model_list":{{}}"#),
            r#", "apply":{}, "model_list":{}"#.to_owned(),
            r#", "apply":{}, "provider_snapshot":{"role":"stream"}"#.to_owned(),
            r#", "model_list":{}, "provider_snapshot":{"role":"stream"}"#.to_owned(),
            format!(r#"{PROVIDER_REQUEST}, "provider_snapshot":{{"role":"stream"}}"#),
            r#", "model_list":{}, "provider_snapshot":{"role":"workflow-text","entry":"run.advance"}"#.to_owned(),
            r#", "saved_orchestration":{"input_bytes":32}, "provider_snapshot":{"role":"workflow-text","entry":"run.advance"}"#.to_owned(),
        ] {
            let payload = start_frame(&extra);
            let parsed: Start<'_> = serde_json::from_str(&payload).unwrap();
            assert!(parsed.operation().is_err(), "{extra}");
        }
    }

    #[test]
    fn frames_preserve_utf8_payload_bytes() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let utf8 = "{\"ä\":null}".as_bytes();
        send_frame(&mut sender, PLAN, utf8, deadline).unwrap();
        assert_eq!(
            read_header(&mut receiver, deadline).unwrap(),
            (PLAN, utf8.len())
        );
        let mut received = [0u8; 11];
        read_exact(&mut receiver, &mut received[..utf8.len()], deadline).unwrap();
        assert_eq!(received[..utf8.len()], *utf8);
    }

    #[test]
    fn ai_routing_requires_one_known_role_and_a_bounded_body() {
        for (role, expected) in [
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
        ] {
            let frame = start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":{AI_GATEWAY_DATA_LIMIT}}}"#
            ));
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::Route(role),
                    input_bytes,
                }) if role == expected && input_bytes == AI_GATEWAY_DATA_LIMIT
            ));
        }
        for fields in [
            r#", "ai_route":null"#.to_owned(),
            r#", "ai_route":{"role":"stream","input_bytes":0}"#.to_owned(),
            r#", "ai_route":{"role":"shell","input_bytes":2}"#.to_owned(),
            r#", "ai_route":{"role":"generate","input_bytes":2},"model_list":{}"#.to_owned(),
            r#", "ai_route":{"role":"generate","input_bytes":2},"saved_orchestration":{"input_bytes":2}"#.to_owned(),
            format!(
                r#", "ai_route":{{"role":"stream","input_bytes":{}}}"#,
                AI_GATEWAY_DATA_LIMIT + 1
            ),
        ] {
            let frame = start_frame(&fields);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn ai_stream_result_selects_an_independent_stream_only_operation() {
        let start = |role, flag| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12,"stream_result":{flag}}}"#
            ))
        };
        let frame = start("stream", "true");
        assert!(matches!(
            parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start(),
            Ok(RequestStart::AiGatewayData {
                operation: AiGatewayDataOperation::StreamResult,
                input_bytes: 12,
            })
        ));
        for (role, flag) in [
            ("generate", "true"),
            ("quote-generate", "true"),
            ("quote-stream", "true"),
            ("stream", "1"),
            ("stream", "null"),
        ] {
            let frame = start(role, flag);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
        let frame = start("stream", "false");
        assert!(matches!(
            parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start(),
            Ok(RequestStart::AiGatewayData {
                operation: AiGatewayDataOperation::Route(OriginalModelResolveRole::Stream),
                input_bytes: 12,
            })
        ));
    }

    #[test]
    fn ai_usage_cost_requires_a_generation_role_and_excludes_stream_result() {
        let start = |role, flags| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        for (role, expected) in [
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
        ] {
            let frame = start(role, r#","usage_cost":true"#);
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::UsageCost(role),
                    input_bytes: 12,
                }) if role == expected
            ));
        }
        for (role, flags) in [
            ("quote-generate", r#","usage_cost":true"#),
            ("quote-stream", r#","usage_cost":true"#),
            ("stream", r#","usage_cost":true,"stream_result":true"#),
            ("stream", r#","usage_cost":1"#),
            ("stream", r#","usage_cost":null"#),
        ] {
            let frame = start(role, flags);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn ai_tool_intents_require_a_generation_role_and_exclude_other_operations() {
        let start = |role, flags| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        for (role, expected) in [
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
        ] {
            let frame = start(role, r#","tool_intents":true"#);
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::ToolIntents(role),
                    input_bytes: 12,
                }) if role == expected
            ));
        }
        for (role, flags) in [
            ("quote-generate", r#","tool_intents":true"#),
            ("quote-stream", r#","tool_intents":true"#),
            ("stream", r#","tool_intents":true,"stream_result":true"#),
            ("stream", r#","tool_intents":true,"usage_cost":true"#),
            ("stream", r#","tool_intents":1"#),
            ("stream", r#","tool_intents":null"#),
        ] {
            let frame = start(role, flags);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
        let frame = start("generate", r#","tool_intents":false,"usage_cost":true"#);
        assert!(matches!(
            parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start(),
            Ok(RequestStart::AiGatewayData {
                operation: AiGatewayDataOperation::UsageCost(OriginalModelResolveRole::Generate),
                input_bytes: 12,
            })
        ));
    }

    #[test]
    fn ai_pipeline_start_preserves_each_signed_role_and_selects_one_operation() {
        let start = |role, flags| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        for (role, expected) in [
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
        ] {
            let frame = start(role, r#","pipeline":"prepare""#);
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::RequestPrepare(role),
                    input_bytes: 12,
                }) if role == expected
            ));
        }
        let frame = start("generate", r#","pipeline":"failover""#);
        assert!(matches!(
            parse_start(START, frame.as_bytes())
                .unwrap()
                .request_start(),
            Ok(RequestStart::AiGatewayData {
                operation: AiGatewayDataOperation::Failover,
                input_bytes: 12,
            })
        ));
        for (role, flags) in [
            ("quote-generate", r#","pipeline":"failover""#),
            ("quote-stream", r#","pipeline":"failover""#),
            ("stream", r#","pipeline":"failover""#),
            ("stream", r#","pipeline":"prepare","stream_result":true"#),
            ("generate", r#","pipeline":"prepare","usage_cost":true"#),
            ("generate", r#","pipeline":"failover","tool_intents":true"#),
            ("generate", r#","pipeline":"off""#),
            ("generate", r#","pipeline":true"#),
            ("generate", r#","pipeline":null"#),
            ("generate", r#","pipeline":"prepare","pipeline":"failover""#),
        ] {
            let frame = start(role, flags);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn ai_gateway_result_selects_each_original_role_without_siblings() {
        let start = |role, flags| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        for (role, expected) in [
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
        ] {
            let frame = start(role, r#","gateway_result":true"#);
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::GatewayResult(role),
                    input_bytes: 12,
                }) if role == expected
            ));
        }
        for (role, flags) in [
            ("reviewer-quote", r#","gateway_result":true"#),
            (
                "quote-generate",
                r#","gateway_result":true,"gateway_policy":true"#,
            ),
            (
                "quote-stream",
                r#","gateway_result":true,"stream_result":true"#,
            ),
            ("stream", r#","gateway_result":true,"stream_result":true"#),
            ("generate", r#","gateway_result":true,"usage_cost":true"#),
            ("generate", r#","gateway_result":true,"tool_intents":true"#),
            ("generate", r#","gateway_result":true,"pipeline":"prepare""#),
            ("generate", r#","gateway_result":"true""#),
            ("generate", r#","gateway_result":null"#),
        ] {
            let frame = start(role, flags);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn reviewer_gateway_results_select_only_their_exact_roles_and_launch_proofs() {
        use OriginalModelResolveRole::{Generate, QuoteGenerate};
        use OriginalReviewerHealthRole::{Generate as ReviewerGenerate, Quote};

        let start = |role, flags: &str| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let reviewer_quote = r#","reviewer_quote_result":true"#;
        let reviewer_generate = r#","reviewer_generate_result":true"#;
        for (reviewer_role, role, ordinary_role, select) in [
            (Quote, "quote-generate", QuoteGenerate, reviewer_quote),
            (ReviewerGenerate, "generate", Generate, reviewer_generate),
        ] {
            let frame = start(role, select);
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            let request = parsed.request_start().unwrap();
            assert!(matches!(
                request,
                RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::ReviewerGatewayResult(actual),
                    input_bytes: 12,
                } if actual == reviewer_role
            ));
            assert!(operation_needs_active_host(&request));
            let ordinary = VerifiedRegistryLaunch::test_gateway_result_proof(
                identity.clone(),
                "catalog",
                ordinary_role,
            );
            assert!(!request.has_launch_proof(&ordinary));

            let frame = start(role, r#","gateway_result":true"#);
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            let ordinary_request = parsed.request_start().unwrap();
            assert!(ordinary_request.has_launch_proof(&ordinary));

            for candidate in OriginalReviewerHealthRole::ALL {
                let proof = VerifiedRegistryLaunch::test_reviewer_gateway_result_proof(
                    identity.clone(),
                    "catalog",
                    candidate,
                );
                assert_eq!(request.has_launch_proof(&proof), reviewer_role == candidate);
                assert!(!ordinary_request.has_launch_proof(&proof));
                let health = VerifiedRegistryLaunch::test_provider_snapshot_proof(
                    identity.clone(),
                    "catalog",
                    OriginalProviderSnapshotRole::ReviewerHealth(candidate),
                );
                assert!(!request.has_launch_proof(&health));
            }

            for wrong in [
                "generate",
                "quote-generate",
                "stream",
                "quote-stream",
                "reviewer-quote",
            ]
            .into_iter()
            .filter(|wrong| *wrong != role)
            {
                let frame = start(wrong, select);
                assert!(parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err());
            }
            for sibling in [
                r#","gateway_result":true"#,
                r#","gateway_policy":true"#,
                r#","stream_result":true"#,
                r#","usage_cost":true"#,
                r#","tool_intents":true"#,
                r#","pipeline":"prepare""#,
                reviewer_quote,
                reviewer_generate,
            ] {
                let frame = start(role, &format!("{select}{sibling}"));
                assert!(parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err());
            }
        }
    }

    #[test]
    fn ai_gateway_policy_selects_each_original_role_and_excludes_other_operations() {
        let start = |role, flags| {
            start_frame(&format!(
                r#", "ai_route":{{"role":"{role}","input_bytes":12{flags}}}"#
            ))
        };
        for (role, expected) in [
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
        ] {
            let frame = start(role, r#","gateway_policy":true"#);
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::AiGatewayData {
                    operation: AiGatewayDataOperation::GatewayPolicy(role),
                    input_bytes: 12,
                }) if role == expected
            ));
        }
        for flags in [
            r#","gateway_policy":true,"gateway_result":true"#,
            r#","gateway_policy":true,"tool_intents":true"#,
            r#","gateway_policy":true,"usage_cost":true"#,
            r#","gateway_policy":true,"stream_result":true"#,
            r#","gateway_policy":true,"pipeline":"prepare""#,
            r#","gateway_policy":true,"pipeline":"failover""#,
            r#","gateway_policy":1"#,
            r#","gateway_policy":null"#,
        ] {
            let frame = start("stream", flags);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn ai_gateway_data_replies_require_live_read_only_authority() {
        let role = ReplyRole::AiGatewayData;
        assert!(role.effect_check().is_none());
        let declined = AiGatewayDataRequiresLegacyCodec.into();
        assert_eq!(
            role.failure_code(WireAuthority::Live, &declined),
            "legacy-read-required"
        );
        for phase in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(phase, b"{}"), Err("unavailable"));
            assert_eq!(role.failure_code(phase, &declined), "unavailable");
        }
        let live = WireAuthority::Live;
        assert_eq!(role.validate_result(live, b"{}"), Ok(()));
        assert_eq!(role.validate_result(live, b"[]"), Err("internal"));
        assert_eq!(
            role.result_limit(live),
            (AI_GATEWAY_DATA_LIMIT, "limit-exceeded")
        );
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
    }

    #[test]
    fn ui_settings_view_start_requires_one_exact_role_and_a_funded_length() {
        use OriginalUiSettingsViewRole::{FullCatalog, ReviewerSettings, Settings};

        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "ui_settings_view":{descriptor}{extra}"#))
        };
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let roles = [
            ("settings", Settings),
            ("full-catalog", FullCatalog),
            ("reviewer-settings", ReviewerSettings),
        ];
        let proofs = roles.map(|(_, role)| {
            VerifiedRegistryLaunch::test_ui_settings_view_proof(
                identity.clone(),
                "catalog",
                role == Settings,
                role == FullCatalog,
                role == ReviewerSettings,
            )
        });
        let unrelated = VerifiedRegistryLaunch::test_application_presentation_proof(
            identity,
            "catalog",
            ApplicationPresentationRole::Settings,
        );
        for (name, role) in roles {
            for input_bytes in [1, UI_SETTINGS_VIEW_INPUT_LIMIT] {
                let frame = start(
                    &format!(r#"{{"role":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                let parsed = parse_start(START, frame.as_bytes()).unwrap();
                assert!(parsed.operation().is_err());
                let request = parsed.request_start().unwrap();
                assert!(matches!(request,
                    RequestStart::UiSettingsView { role: actual, input_bytes: declared }
                        if actual == role && declared == input_bytes
                ));
                assert!(operation_needs_active_host(&request));
                for ((_, proof_role), proof) in roles.iter().zip(&proofs) {
                    assert_eq!(request.has_launch_proof(proof), role == *proof_role);
                }
                assert!(!request.has_launch_proof(&unrelated));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
                assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes()).is_err());
            }
        }
        for (input_bytes, code) in [
            (0, "invalid"),
            (UI_SETTINGS_VIEW_INPUT_LIMIT + 1, "limit-exceeded"),
        ] {
            let frame = start(
                &format!(r#"{{"role":"settings","input_bytes":{input_bytes}}}"#),
                "",
            );
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            let Err(error) = parsed.request_start() else {
                panic!("invalid declared length was accepted")
            };
            assert_eq!(
                ReplyRole::UiSettingsView.failure_code(WireAuthority::AwaitingLive, &error),
                code
            );
        }
        for descriptor in [
            "null",
            r#"["settings",1]"#,
            r#"{"input_bytes":1}"#,
            r#"{"role":"reviewer","input_bytes":1}"#,
            r#"{"role":"catalog","input_bytes":1}"#,
            r#"{"role":"settings","input_bytes":true}"#,
            r#"{"role":"settings","input_bytes":1.0}"#,
            r#"{"role":"settings","role":"full-catalog","input_bytes":1}"#,
            r#"{"role":"settings","input_bytes":1,"presentation":{}}"#,
        ] {
            assert!(
                parse_start(START, start(descriptor, "").as_bytes()).is_err(),
                "{descriptor}"
            );
        }
        let workspace = format!(
            r#"{{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":2,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        for extra in [
            PROVIDER_REQUEST.to_owned(),
            r#", "apply":{}"#.into(),
            r#", "model_list":{}"#.into(),
            r#", "ui_settings_view":{"role":"full-catalog","input_bytes":1}"#.into(),
            r#", "application_presentation":{"role":"settings","input_bytes":1}"#.into(),
            r#", "shell_policy":{"input_bytes":4}"#.into(),
            r#", "mcp_gateway":{"phase":"prepare-call","input_bytes":1}"#.into(),
            format!(
                r#", "media_inspect":{{"phase":"prepare-inspection","input_bytes":1,"workspace":{workspace}}}"#
            ),
            format!(
                r#", "file_list":{{"input_bytes":1,"recursive":true,"workspace":{workspace}}}"#
            ),
            format!(r#", "file_read":{{"input_bytes":1,"workspace":{workspace}}}"#),
            format!(r#", "file_search":{{"input_bytes":6,"workspace":{workspace}}}"#),
        ] {
            let frame = start(r#"{"role":"settings","input_bytes":1}"#, &extra);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{extra}"
            );
        }
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        RequestStart::UiSettingsView {
            role: OriginalUiSettingsViewRole::Settings,
            input_bytes: 1,
        }
        .reject_missing_launch_proof(&mut server, deadline)
        .unwrap();
        let (tag, size) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, size, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn application_presentation_start_requires_an_exact_role_and_bounded_length() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(
                r#", "application_presentation":{descriptor}{extra}"#
            ))
        };
        for (name, role) in [
            ("settings", ApplicationPresentationRole::Settings),
            ("catalog", ApplicationPresentationRole::Catalog),
            ("commands", ApplicationPresentationRole::Commands),
        ] {
            for input_bytes in [1, APPLICATION_PRESENTATION_INPUT_LIMIT] {
                let frame = start(
                    &format!(r#"{{"role":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::ApplicationPresentation { role: parsed, input_bytes: declared })
                        if parsed == role && declared == input_bytes
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
        }
        for descriptor in [
            "null".to_owned(),
            r#"["settings",1]"#.to_owned(),
            r#"{"input_bytes":1}"#.to_owned(),
            r#"{"role":"Settings","input_bytes":1}"#.to_owned(),
            r#"{"role":"settings","input_bytes":0}"#.to_owned(),
            r#"{"role":"settings","input_bytes":-1}"#.to_owned(),
            r#"{"role":"settings","input_bytes":true}"#.to_owned(),
            r#"{"role":"settings","role":"catalog","input_bytes":1}"#.to_owned(),
            r#"{"role":"settings","input_bytes":1,"manifest":"sha256:untrusted"}"#.to_owned(),
            format!(
                r#"{{"role":"settings","input_bytes":{}}}"#,
                APPLICATION_PRESENTATION_INPUT_LIMIT + 1
            ),
        ] {
            assert!(
                parse_start(START, start(&descriptor, "").as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{descriptor}"
            );
        }
        for extra in [
            PROVIDER_REQUEST,
            r#", "model_list":{}"#,
            r#", "apply":{}"#,
            r#", "saved_orchestration":{"input_bytes":1}"#,
            r#", "ai_route":{"role":"generate","input_bytes":1}"#,
            r#", "application_presentation":{"role":"catalog","input_bytes":1}"#,
        ] {
            let frame = start(r#"{"role":"settings","input_bytes":1}"#, extra);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{extra}"
            );
        }
    }

    #[test]
    fn model_access_projection_start_requires_one_exact_phase_and_bounded_length() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(
                r#", "model_access_projection":{descriptor}{extra}"#
            ))
        };
        let limit = 1024 * 1024;
        for (name, expected) in [
            ("policy", ModelAccessProjectionPhase::Policy),
            (
                "prepare-catalog",
                ModelAccessProjectionPhase::PrepareCatalog,
            ),
            (
                "project-catalog",
                ModelAccessProjectionPhase::ProjectCatalog,
            ),
        ] {
            for input_bytes in [1, limit] {
                let frame = start(
                    &format!(r#"{{"phase":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::ModelAccessProjection { phase, input_bytes: declared })
                        if phase == expected && declared == input_bytes
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"["policy",1]"#, ""),
            (r#"{"phase":"Policy","input_bytes":1}"#, ""),
            (r#"{"phase":"policy","input_bytes":0}"#, ""),
            (r#"{"phase":"policy","input_bytes":1048577}"#, ""),
            (r#"{"phase":"policy","input_bytes":true}"#, ""),
            (
                r#"{"phase":"policy","phase":"prepare-catalog","input_bytes":1}"#,
                "",
            ),
            (
                r#"{"phase":"policy","input_bytes":1,"role":"model-access-catalog"}"#,
                "",
            ),
            (
                r#"{"phase":"policy","input_bytes":1}"#,
                r#", "provider_snapshot":{"role":"model-access-read"}"#,
            ),
            (
                r#"{"phase":"policy","input_bytes":1}"#,
                r#", "saved_orchestration":{"input_bytes":1}"#,
            ),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }
    }

    #[test]
    fn model_access_projection_requires_live_authority_and_only_falls_back_for_compatibility() {
        let role = ReplyRole::ModelAccessProjection;
        let live = WireAuthority::Live;
        let compatibility = ProviderSnapshotRequiresLegacyRead.into();
        let opaque = br#"{"result":{"number":NaN},"snapshot":{}}"#;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.failure_code(live, &compatibility),
            "legacy-read-required"
        );
        assert_eq!(
            role.failure_code(live, &NativeArtifactError::Denied.into()),
            "denied"
        );
        assert_eq!(
            role.failure_code(live, &SavedOrchestrationStepError::Invalid.into()),
            "invalid"
        );
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
        assert_eq!(role.validate_result(live, opaque), Ok(()));
        assert_eq!(
            role.result_limit(live),
            (PROVIDER_SNAPSHOT_REPLY_LIMIT, "legacy-read-required")
        );
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.failure_code(authority, &compatibility), "unavailable");
            assert_eq!(role.validate_result(authority, opaque), Err("unavailable"));
        }

        let (mut listener, mut host) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        RequestStart::ModelAccessProjection {
            phase: ModelAccessProjectionPhase::Policy,
            input_bytes: 1,
        }
        .reject_missing_launch_proof(&mut listener, deadline)
        .unwrap();
        assert_eq!(read_header(&mut host, deadline).unwrap(), (FAILURE, 6));
        let mut denied = [0; 6];
        read_exact(&mut host, &mut denied, deadline).unwrap();
        assert_eq!(&denied, b"denied");
    }

    #[test]
    fn workflow_messages_requires_an_exclusive_funded_start_and_live_result() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "workflow_messages":{descriptor}{extra}"#))
        };
        for input_bytes in [1, WORKFLOW_MESSAGES_FRAME_LIMIT] {
            let frame = start(&format!(r#"{{"input_bytes":{input_bytes}}}"#), "");
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::WorkflowMessages { input_bytes: declared })
                    if declared == input_bytes
            ));
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"{"input_bytes":0}"#, ""),
            (r#"{"input_bytes":524289}"#, ""),
            (r#"{"input_bytes":4,"caller":"shell"}"#, ""),
            (r#"{"input_bytes":4}"#, PROVIDER_REQUEST),
            (r#"{"input_bytes":4}"#, r#", "model_list":{}"#),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|request| request.request_start())
                .is_err());
        }
        let (mut listener, mut caller) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        RequestStart::WorkflowMessages { input_bytes: 4 }
            .reject_missing_launch_proof(&mut listener, deadline)
            .unwrap();
        assert_eq!(read_header(&mut caller, deadline).unwrap(), (FAILURE, 6));
        let mut denied = [0; 6];
        read_exact(&mut caller, &mut denied, deadline).unwrap();
        assert_eq!(&denied, b"denied");
        let role = ReplyRole::WorkflowMessages;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (WORKFLOW_MESSAGES_FRAME_LIMIT, "limit-exceeded")
        );
        assert_eq!(
            role.validate_result(WireAuthority::Live, br#"{"messages":[]}"#),
            Ok(())
        );
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, br#"{"messages":[]}"#),
            Err("unavailable")
        );
    }

    #[test]
    fn shell_policy_requires_an_exclusive_funded_start_and_live_result() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "shell_policy":{descriptor}{extra}"#))
        };
        for input_bytes in [1, SHELL_POLICY_FRAME_LIMIT] {
            let frame = start(&format!(r#"{{"input_bytes":{input_bytes}}}"#), "");
            assert!(matches!(
                parse_start(START, frame.as_bytes()).unwrap().request_start(),
                Ok(RequestStart::ShellPolicy { input_bytes: declared })
                    if declared == input_bytes
            ));
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"{"input_bytes":0}"#, ""),
            (r#"{"input_bytes":1048577}"#, ""),
            (r#"{"input_bytes":4,"caller":"shell"}"#, ""),
            (r#"{"input_bytes":4}"#, PROVIDER_REQUEST),
            (r#"{"input_bytes":4}"#, r#", "model_list":{}"#),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|request| request.request_start())
                .is_err());
        }
        let (mut listener, mut caller) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        RequestStart::ShellPolicy { input_bytes: 4 }
            .reject_missing_launch_proof(&mut listener, deadline)
            .unwrap();
        assert_eq!(read_header(&mut caller, deadline).unwrap(), (FAILURE, 6));
        let mut denied = [0; 6];
        read_exact(&mut caller, &mut denied, deadline).unwrap();
        assert_eq!(&denied, b"denied");
        let role = ReplyRole::ShellPolicy;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (SHELL_POLICY_FRAME_LIMIT, "limit-exceeded")
        );
        assert_eq!(
            role.validate_result(WireAuthority::Live, br#"{"risk_level":"low"}"#),
            Ok(())
        );
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, br#"{"risk_level":"low"}"#),
            Err("unavailable")
        );
    }

    #[test]
    fn conversation_complete_start_requires_one_exact_phase_and_its_length() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "conversation_complete":{descriptor}{extra}"#))
        };
        for (name, phase, limit) in [
            ("prepare", ConversationCompletePhase::Prepare, 1024 * 1024),
            ("finish", ConversationCompletePhase::Finish, 512 * 1024),
        ] {
            for input_bytes in [1, limit] {
                let frame = start(
                    &format!(r#"{{"phase":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::ConversationComplete { phase: actual, input_bytes: declared })
                        if actual == phase && declared == input_bytes
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
            for (input_bytes, expected) in [
                (0, SavedOrchestrationStepError::Invalid),
                (limit + 1, SavedOrchestrationStepError::Capacity),
            ] {
                let frame = start(
                    &format!(r#"{{"phase":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                let result = parse_start(START, frame.as_bytes())
                    .unwrap()
                    .request_start();
                assert!(
                    matches!(result, Err(error) if error.is::<SavedOrchestrationStepError>()
                    && error.downcast_ref() == Some(&expected))
                );
            }
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"["prepare",1]"#, ""),
            (r#"{"input_bytes":1}"#, ""),
            (r#"{"phase":"Prepare","input_bytes":1}"#, ""),
            (r#"{"phase":"finalize","input_bytes":1}"#, ""),
            (r#"{"phase":"prepare","input_bytes":true}"#, ""),
            (
                r#"{"phase":"prepare","phase":"finish","input_bytes":1}"#,
                "",
            ),
            (
                r#"{"phase":"prepare","input_bytes":1,"manifest":"sha256:untrusted"}"#,
                "",
            ),
            (r#"{"phase":"prepare","input_bytes":1}"#, PROVIDER_REQUEST),
            (
                r#"{"phase":"prepare","input_bytes":1}"#,
                r#", "model_list":{}"#,
            ),
            (r#"{"phase":"prepare","input_bytes":1}"#, r#", "apply":{}"#),
            (
                r#"{"phase":"prepare","input_bytes":1}"#,
                r#", "application_presentation":{"role":"catalog","input_bytes":1}"#,
            ),
            (
                r#"{"phase":"prepare","input_bytes":1}"#,
                r#", "conversation_complete":{"phase":"finish","input_bytes":1}"#,
            ),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.request_start())
                .is_err());
        }
    }

    #[test]
    fn conversation_complete_denies_missing_proof_before_body_admission() {
        for phase in [
            ConversationCompletePhase::Prepare,
            ConversationCompletePhase::Finish,
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            RequestStart::ConversationComplete {
                phase,
                input_bytes: 2,
            }
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
            let (tag, bytes) = read_header(&mut client, deadline).unwrap();
            assert_eq!(tag, FAILURE);
            assert_eq!(
                read_input_bytes(&mut client, bytes, deadline).unwrap(),
                b"denied"
            );
        }
    }

    #[test]
    fn mcp_gateway_start_requires_one_exact_phase_and_its_funded_length() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "mcp_gateway":{descriptor}{extra}"#))
        };
        for (name, phase, limit) in [
            (
                "prepare-call",
                McpGatewayPhase::PrepareCall,
                64 * 1024,
            ),
            (
                "project-result",
                McpGatewayPhase::ProjectResult,
                512 * 1024,
            ),
        ] {
            for input_bytes in [1, limit] {
                let frame = start(
                    &format!(r#"{{"phase":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::McpGateway { phase: actual, input_bytes: declared })
                        if actual == phase && declared == input_bytes
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
            for (input_bytes, expected) in [
                (0, SavedOrchestrationStepError::Invalid),
                (limit + 1, SavedOrchestrationStepError::Capacity),
            ] {
                let frame = start(
                    &format!(r#"{{"phase":"{name}","input_bytes":{input_bytes}}}"#),
                    "",
                );
                let result = parse_start(START, frame.as_bytes())
                    .unwrap()
                    .request_start();
                assert!(matches!(result, Err(error)
                    if error.is::<SavedOrchestrationStepError>()
                    && error.downcast_ref() == Some(&expected)));
            }
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"["prepare-call",1]"#, ""),
            (r#"{"input_bytes":1}"#, ""),
            (r#"{"phase":"PrepareCall","input_bytes":1}"#, ""),
            (r#"{"phase":"call","input_bytes":1}"#, ""),
            (r#"{"phase":"prepare-call","input_bytes":true}"#, ""),
            (
                r#"{"phase":"prepare-call","phase":"project-result","input_bytes":1}"#,
                "",
            ),
            (
                r#"{"phase":"prepare-call","input_bytes":1,"manifest":"untrusted"}"#,
                "",
            ),
            (
                r#"{"phase":"prepare-call","input_bytes":1}"#,
                PROVIDER_REQUEST,
            ),
            (
                r#"{"phase":"prepare-call","input_bytes":1}"#,
                r#", "conversation_complete":{"phase":"finish","input_bytes":1}"#,
            ),
            (
                r#"{"phase":"prepare-call","input_bytes":1}"#,
                r#", "media_inspect":{"phase":"prepare-inspection","input_bytes":1}"#,
            ),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|request| request.request_start())
                .is_err());
        }

        let request = RequestStart::McpGateway {
            phase: McpGatewayPhase::PrepareCall,
            input_bytes: 2,
        };
        assert!(operation_needs_active_host(&request));

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        let (tag, bytes) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, bytes, deadline).unwrap(),
            b"denied"
        );
        let role = ReplyRole::McpGateway;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (MCP_GATEWAY_RESULT_LIMIT, "limit-exceeded")
        );
        assert_eq!(role.validate_result(WireAuthority::Live, b"{}"), Ok(()));
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, b"{}"),
            Err("unavailable")
        );
    }

    #[test]
    fn media_inspect_start_requires_one_exact_phase_and_funded_length() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "media_inspect":{descriptor}{extra}"#))
        };
        let workspace = format!(
            r#"{{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":9007199254740993,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        let descriptor = |name: &str, input_bytes: usize| {
            format!(
                r#"{{"phase":"{name}","input_bytes":{input_bytes},"workspace":{workspace}}}"#
            )
        };
        for (name, phase, input_limit, output_limit) in [
            (
                "prepare-inspection",
                MediaInspectPhase::PrepareInspection,
                MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
                MEDIA_INSPECT_PREPARE_INPUT_LIMIT,
            ),
            (
                "project-result",
                MediaInspectPhase::ProjectResult,
                MEDIA_INSPECT_PROJECT_INPUT_LIMIT,
                MEDIA_INSPECT_RESULT_LIMIT,
            ),
            (
                "read-document-file",
                MediaInspectPhase::ReadDocumentFile,
                MediaInspectPhase::ReadDocumentFile.input_limit(),
                MediaInspectPhase::ReadDocumentFile.output_limit(),
            ),
            (
                "stat-media-file",
                MediaInspectPhase::StatMediaFile,
                MediaInspectPhase::StatMediaFile.input_limit(),
                MediaInspectPhase::StatMediaFile.output_limit(),
            ),
        ] {
            for input_bytes in [1, input_limit] {
                let frame = start(&descriptor(name, input_bytes), "");
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::MediaInspect { phase: actual, input_bytes: declared, workspace })
                        if actual == phase && declared == input_bytes
                            && workspace.binding().root_st_ino == 9_007_199_254_740_993
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
            for (input_bytes, expected) in [
                (0, SavedOrchestrationStepError::Invalid),
                (input_limit + 1, SavedOrchestrationStepError::Capacity),
            ] {
                let frame = start(&descriptor(name, input_bytes), "");
                let result = parse_start(START, frame.as_bytes())
                    .unwrap()
                    .request_start();
                assert!(matches!(result, Err(error)
                    if error.is::<SavedOrchestrationStepError>()
                    && error.downcast_ref() == Some(&expected)));
            }
            let role = ReplyRole::MediaInspect(phase);
            assert!(role.uses_funded_input());
            assert!(role.effect_check().is_none());
            assert_eq!(
                role.result_limit(WireAuthority::Live),
                (output_limit, "limit-exceeded")
            );
            if matches!(
                phase,
                MediaInspectPhase::PrepareInspection | MediaInspectPhase::ProjectResult
            ) {
                assert_eq!(
                    role.validate_result(WireAuthority::Live, b"{\"n\":9007199254740993}"),
                    Ok(())
                );
                assert_eq!(
                    role.validate_result(WireAuthority::Live, b"{\xff}"),
                    Err("internal")
                );
            }
            assert_eq!(
                role.validate_result(WireAuthority::AwaitingLive, b"{}"),
                Err("unavailable")
            );
            assert_eq!(
                role.validate_result(WireAuthority::Live, &vec![b'x'; output_limit + 1]),
                Err("limit-exceeded")
            );
        }
        for (descriptor, extra) in [
            ("null", ""),
            (r#"["prepare-inspection",1]"#, ""),
            (r#"{"input_bytes":1}"#, ""),
            (r#"{"phase":"PrepareInspection","input_bytes":1}"#, ""),
            (r#"{"phase":"inspect","input_bytes":1}"#, ""),
            (r#"{"phase":"prepare-inspection","input_bytes":true}"#, ""),
            (
                r#"{"phase":"prepare-inspection","phase":"project-result","input_bytes":1}"#,
                "",
            ),
            (
                r#"{"phase":"prepare-inspection","input_bytes":1,"proof":"untrusted"}"#,
                "",
            ),
            (r#"{"phase":"prepare-inspection","input_bytes":1}"#, ""),
        ] {
            let frame = start(descriptor, extra);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }
        let valid = descriptor("prepare-inspection", 1);
        for extra in [
            PROVIDER_REQUEST,
            r#", "mcp_gateway":{"phase":"prepare-call","input_bytes":1}"#,
        ] {
            assert!(
                parse_start(START, start(&valid, extra).as_bytes())
                    .and_then(|parsed| parsed.request_start())
                    .is_err()
            );
        }
        for invalid in [
            valid.replace("read_only", "read_write"),
            valid.replace("project:one", "../other"),
            valid.replace("/private/workspace", "relative/root"),
            valid.replace("9007199254740993", "18446744073709551616"),
            valid.replace("9007199254740993", "true"),
            valid.replace(r#""access":"read_only","#, ""),
            valid.replace(
                r#""mount_revision":3"#,
                r#""mount_revision":3,"access":"read_only""#,
            ),
            valid.replace(&"0".repeat(64), &"Z".repeat(64)),
            valid.replace(
                r#""root_st_dev":1"#,
                r#""root_st_dev":1,"root_path":"untrusted""#,
            ),
        ] {
            assert!(parse_start(START, start(&invalid, "").as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }

        for (name, camel_case, snake_case) in [
            (
                "read-document-file",
                "ReadDocumentFile",
                "read_document_file",
            ),
            ("stat-media-file", "StatMediaFile", "stat_media_file"),
        ] {
            let raw = descriptor(name, 1);
            for invalid in [
                raw.replace(name, camel_case),
                raw.replace(name, snake_case),
                raw.replace(r#""input_bytes":1"#, r#""input_bytes":true"#),
                raw.replace(r#""input_bytes":1"#, r#""input_bytes":1.0"#),
                raw.replace(r#""input_bytes":1"#, r#""input_bytes":1,"path":"note.txt""#),
                raw.replace(r#""input_bytes":1"#, r#""input_bytes":1,"max_bytes":1"#),
                raw.replace(r#""input_bytes":1"#, r#""input_bytes":1,"approved":true"#),
                raw.replace(
                    r#""input_bytes":1"#,
                    r#""input_bytes":1,"phase":"project-result""#,
                ),
            ] {
                assert!(parse_start(START, start(&invalid, "").as_bytes())
                    .and_then(|parsed| parsed.request_start())
                    .is_err());
            }
        }
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let legacy =
            VerifiedRegistryLaunch::test_legacy_media_inspect_proof(identity.clone(), "catalog");
        let raw_only =
            VerifiedRegistryLaunch::test_media_file_read_proof(identity.clone(), "catalog");
        let current = VerifiedRegistryLaunch::test_media_inspect_proof(identity, "catalog");
        for name in ["read-document-file", "stat-media-file"] {
            let raw = descriptor(name, 1);
            let request = parse_start(START, start(&raw, "").as_bytes())
                .unwrap()
                .request_start()
                .unwrap();
            assert!(!request.has_launch_proof(&legacy));
            assert_eq!(
                request.has_launch_proof(&raw_only),
                name == "read-document-file"
            );
            assert!(request.has_launch_proof(&current));
            assert!(operation_needs_active_host(&request));
            for extra in [
                PROVIDER_REQUEST,
                r#", "mcp_gateway":{"phase":"prepare-call","input_bytes":1}"#,
            ] {
                assert!(parse_start(START, start(&raw, extra).as_bytes())
                    .and_then(|parsed| parsed.request_start())
                    .is_err());
            }
        }

        let request = RequestStart::MediaInspect {
            phase: MediaInspectPhase::PrepareInspection,
            input_bytes: 2,
            workspace: MediaWorkspaceInput::fixture(),
        };
        assert!(operation_needs_active_host(&request));
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        let (tag, bytes) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, bytes, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn file_list_start_is_exact_funded_and_requires_its_saved_proof() {
        let workspace = format!(
            r#"{{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":9007199254740993,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        let descriptor = |input_bytes: usize, recursive: bool| {
            format!(
                r#"{{"input_bytes":{input_bytes},"recursive":{recursive},"workspace":{workspace}}}"#
            )
        };
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "file_list":{descriptor}{extra}"#))
        };

        for input_bytes in [1, FILE_LIST_INPUT_LIMIT] {
            let raw = descriptor(input_bytes, true);
            let frame = start(&raw, "");
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            assert!(matches!(
                parsed.request_start(),
                Ok(RequestStart::FileList {
                    input_bytes: declared,
                    recursive: true,
                    workspace,
                }) if declared == input_bytes
                    && workspace.binding().root_st_ino == 9_007_199_254_740_993
            ));
            assert!(parse_start(START_APPEND, start(&raw, "").as_bytes()).is_err());
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (
                FILE_LIST_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let result = parse_start(START, start(&descriptor(input_bytes, false), "").as_bytes())
                .unwrap()
                .request_start();
            assert!(matches!(result, Err(error)
                if error.is::<SavedOrchestrationStepError>()
                && error.downcast_ref() == Some(&expected)));
        }

        let raw_cases = vec![
            ("null".to_owned(), String::new()),
            (r#"[1,true]"#.to_owned(), String::new()),
            (
                r#"{"recursive":false,"workspace":{}}"#.to_owned(),
                String::new(),
            ),
            (
                descriptor(1, false).replace("\"input_bytes\":1", "\"input_bytes\":true"),
                String::new(),
            ),
            (
                descriptor(1, false).replace("\"recursive\":false", "\"recursive\":0"),
                String::new(),
            ),
            (
                descriptor(1, false).replace("\"recursive\":false,", ""),
                String::new(),
            ),
            (
                descriptor(1, false)
                    .replace("\"workspace\":", "\"untrusted\":true,\"workspace\":"),
                String::new(),
            ),
            (
                descriptor(1, false).replace("read_only", "read_write"),
                String::new(),
            ),
            (descriptor(1, false), PROVIDER_REQUEST.to_owned()),
            (
                descriptor(1, false),
                r#", "media_inspect":{"phase":"prepare-inspection","input_bytes":1,"workspace":{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":1,"root_identity":"0000000000000000000000000000000000000000000000000000000000000000"}}"#
                    .to_owned(),
            ),
        ];
        for (raw, extra) in raw_cases {
            assert!(
                parse_start(START, start(&raw, &extra).as_bytes())
                    .and_then(|parsed| parsed.request_start())
                    .is_err()
            );
        }

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_list_proof(identity, "catalog");
        let request = parse_start(START, start(&descriptor(1, false), "").as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(!request.has_launch_proof(&other));
        assert!(request.has_launch_proof(&proof));
        assert!(operation_needs_active_host(&request));

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        let (tag, bytes) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, bytes, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn file_list_reply_requires_a_live_bounded_exact_binary_list() {
        let role = ReplyRole::FileList;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (FILE_LIST_REPLY_LIMIT, "limit-exceeded")
        );

        let mut valid = vec![0, 0, 0, 1, 0, 0, 0, 3];
        valid.extend_from_slice(b"a/b");
        valid.push(1);
        valid.extend_from_slice(&(-4_i64).to_be_bytes());
        assert_eq!(role.validate_result(WireAuthority::Live, &valid), Ok(()));
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, &valid),
            Err("unavailable")
        );
        let mut max_rows = Vec::with_capacity(4 + FILE_LIST_MAX_ROWS * 14);
        max_rows.extend_from_slice(&(FILE_LIST_MAX_ROWS as u32).to_be_bytes());
        for _ in 0..FILE_LIST_MAX_ROWS {
            max_rows.extend_from_slice(&1_u32.to_be_bytes());
            max_rows.push(b'x');
            max_rows.push(0);
            max_rows.extend_from_slice(&0_i64.to_be_bytes());
        }
        assert_eq!(role.validate_result(WireAuthority::Live, &max_rows), Ok(()));
        assert_eq!(
            role.validate_result(WireAuthority::Live, &vec![b'x'; FILE_LIST_REPLY_LIMIT + 1]),
            Err("limit-exceeded")
        );

        let mut too_many = (u32::try_from(FILE_LIST_MAX_ROWS + 1).unwrap())
            .to_be_bytes()
            .to_vec();
        assert_eq!(
            role.validate_result(WireAuthority::Live, &too_many),
            Err("internal")
        );
        too_many.clear();
        for malformed in [
            &[][..],
            &[0, 0, 0, 1][..],
            &[0, 0, 0, 0, 0][..],
            &[0, 0, 0, 1, 0, 0, 0, 1, b'x', 3, 0, 0, 0, 0, 0, 0, 0, 0][..],
            &[0, 0, 0, 0, 0][..],
        ] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, malformed),
                Err("internal")
            );
        }
    }

    #[test]
    fn file_read_start_is_exact_funded_and_requires_its_read_proof() {
        let workspace = format!(
            r#"{{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":9007199254740993,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        let descriptor = |input_bytes: usize| {
            format!(r#"{{"input_bytes":{input_bytes},"workspace":{workspace}}}"#)
        };
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "file_read":{descriptor}{extra}"#))
        };

        for input_bytes in [1, FILE_READ_INPUT_LIMIT] {
            let frame = start(&descriptor(input_bytes), "");
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            assert!(matches!(
                parsed.request_start(),
                Ok(RequestStart::FileRead {
                    input_bytes: declared,
                    workspace,
                }) if declared == input_bytes
                    && workspace.binding().root_st_ino == 9_007_199_254_740_993
            ));
            assert!(
                parse_start(START_APPEND, start(&descriptor(input_bytes), "").as_bytes()).is_err()
            );
        }

        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (
                FILE_READ_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let result = parse_start(START, start(&descriptor(input_bytes), "").as_bytes())
                .unwrap()
                .request_start();
            assert!(matches!(result, Err(error)
                if error.is::<SavedOrchestrationStepError>()
                && error.downcast_ref() == Some(&expected)));
        }

        for malformed in [
            "null".to_owned(),
            r#"[1,true]"#.to_owned(),
            r#"{"workspace":{},"input_bytes":1,"extra":false}"#.to_owned(),
            descriptor(1).replace("\"input_bytes\":1", "\"input_bytes\":true"),
        ] {
            assert!(parse_start(START, start(&malformed, "").as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }
        assert!(
            parse_start(START, start(&descriptor(1), PROVIDER_REQUEST).as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err()
        );

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let file_list = VerifiedRegistryLaunch::test_file_list_proof(identity.clone(), "catalog");
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_read_proof(identity, "catalog");
        let request = parse_start(START, start(&descriptor(1), "").as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(!request.has_launch_proof(&file_list));
        assert!(!request.has_launch_proof(&other));
        assert!(request.has_launch_proof(&proof));
        assert!(operation_needs_active_host(&request));

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        let (tag, bytes) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, bytes, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn file_read_reply_requires_live_authority_and_exact_bounded_tags() {
        let role = ReplyRole::FileRead;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (FILE_READ_REPLY_LIMIT, "limit-exceeded")
        );

        let mut success = vec![0];
        success.extend_from_slice(&4_u64.to_be_bytes());
        success.extend_from_slice(b"data");
        assert_eq!(role.validate_result(WireAuthority::Live, &success), Ok(()));
        let mut maximum = vec![0];
        maximum.extend_from_slice(&(FILE_READ_CONTENT_LIMIT as u64).to_be_bytes());
        maximum.resize(9 + FILE_READ_CONTENT_LIMIT, b'x');
        assert_eq!(role.validate_result(WireAuthority::Live, &maximum), Ok(()));

        let mut io_error = vec![1];
        io_error.extend_from_slice(&2_u32.to_be_bytes());
        io_error.extend_from_slice(&3_u32.to_be_bytes());
        assert_eq!(role.validate_result(WireAuthority::Live, &io_error), Ok(()));
        let mut no_component = vec![1];
        no_component.extend_from_slice(&2_u32.to_be_bytes());
        no_component.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &no_component),
            Ok(())
        );
        assert_eq!(role.validate_result(WireAuthority::Live, &[2]), Ok(()));
        assert_eq!(role.validate_result(WireAuthority::Live, &[3]), Ok(()));

        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, &success),
            Err("unavailable")
        );
        assert_eq!(
            role.validate_result(WireAuthority::PublicationPermitted, &success),
            Err("unavailable")
        );
        let mut oversized_size = vec![0];
        oversized_size.extend_from_slice(&(FILE_READ_CONTENT_LIMIT as u64 + 1).to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &oversized_size),
            Err("limit-exceeded")
        );
        for malformed in [
            &[][..],
            &[0][..],
            &[1][..],
            &[1, 0, 0, 0, 0, 0, 0, 0, 0][..],
            &[2, 0][..],
            &[3, 0][..],
            &[4][..],
        ] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, malformed),
                Err("internal")
            );
        }
        let mut invalid_errno = vec![1];
        invalid_errno.extend_from_slice(&0_u32.to_be_bytes());
        invalid_errno.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &invalid_errno),
            Err("internal")
        );
        let mut unrepresentable_errno = vec![1];
        unrepresentable_errno.extend_from_slice(&((i32::MAX as u32) + 1).to_be_bytes());
        unrepresentable_errno.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &unrepresentable_errno),
            Err("internal")
        );
        assert_eq!(
            role.validate_result(WireAuthority::Live, &vec![b'x'; FILE_READ_REPLY_LIMIT + 1]),
            Err("limit-exceeded")
        );
    }

    #[test]
    fn file_search_start_is_exact_funded_and_requires_its_own_proof() {
        let workspace = format!(
            r#"{{"workspace_id":"project:one","access":"read_only","mount_revision":3,"canonical_root":"/private/workspace","root_st_dev":1,"root_st_ino":9007199254740993,"root_identity":"{}"}}"#,
            "0".repeat(64),
        );
        let descriptor = |input_bytes: usize| {
            format!(r#"{{"input_bytes":{input_bytes},"workspace":{workspace}}}"#)
        };
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "file_search":{descriptor}{extra}"#))
        };

        for input_bytes in [6, FILE_SEARCH_INPUT_LIMIT] {
            let frame = start(&descriptor(input_bytes), "");
            let parsed = parse_start(START, frame.as_bytes()).unwrap();
            assert!(matches!(
                parsed.request_start(),
                Ok(RequestStart::FileSearch {
                    input_bytes: declared,
                    workspace,
                }) if declared == input_bytes
                    && workspace.binding().root_st_ino == 9_007_199_254_740_993
            ));
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        }
        for (input_bytes, expected) in [
            (0, SavedOrchestrationStepError::Invalid),
            (5, SavedOrchestrationStepError::Invalid),
            (
                FILE_SEARCH_INPUT_LIMIT + 1,
                SavedOrchestrationStepError::Capacity,
            ),
        ] {
            let result = parse_start(START, start(&descriptor(input_bytes), "").as_bytes())
                .unwrap()
                .request_start();
            assert!(matches!(result, Err(error)
                if error.is::<SavedOrchestrationStepError>()
                && error.downcast_ref() == Some(&expected)));
        }

        let file_read = format!(r#", "file_read":{{"input_bytes":1,"workspace":{workspace}}}"#);
        for extra in [PROVIDER_REQUEST, file_read.as_str()] {
            assert!(parse_start(START, start(&descriptor(6), extra).as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }
        for malformed in [
            "null".to_owned(),
            r#"[1,true]"#.to_owned(),
            r#"{"input_bytes":6,"workspace":{},"extra":false}"#.to_owned(),
            descriptor(6).replace("\"input_bytes\":6", "\"input_bytes\":true"),
            descriptor(6).replace("read_only", "read_write"),
        ] {
            assert!(parse_start(START, start(&malformed, "").as_bytes())
                .and_then(|parsed| parsed.request_start())
                .is_err());
        }

        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let file_list = VerifiedRegistryLaunch::test_file_list_proof(identity.clone(), "catalog");
        let file_read = VerifiedRegistryLaunch::test_file_read_proof(identity.clone(), "catalog");
        let other =
            VerifiedRegistryLaunch::test_saved_orchestration_proof(identity.clone(), "catalog");
        let proof = VerifiedRegistryLaunch::test_file_search_proof(identity, "catalog");
        let request = parse_start(START, start(&descriptor(6), "").as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(!request.has_launch_proof(&file_list));
        assert!(!request.has_launch_proof(&file_read));
        assert!(!request.has_launch_proof(&other));
        assert!(request.has_launch_proof(&proof));
        assert!(operation_needs_active_host(&request));

        let (mut server, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        let (tag, bytes) = read_header(&mut client, deadline).unwrap();
        assert_eq!(tag, FAILURE);
        assert_eq!(
            read_input_bytes(&mut client, bytes, deadline).unwrap(),
            b"denied"
        );
    }

    #[test]
    fn file_search_reply_requires_live_bounded_exact_binary_framing() {
        let role = ReplyRole::FileSearch;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (FILE_SEARCH_REPLY_LIMIT, "limit-exceeded")
        );

        let empty = [0, 0, 0, 0, 0];
        assert_eq!(role.validate_result(WireAuthority::Live, &empty), Ok(()));
        let mut success = vec![0, 0, 0, 0, 1];
        success.extend_from_slice(&3_u32.to_be_bytes());
        success.extend_from_slice(b"a/b");
        assert_eq!(role.validate_result(WireAuthority::Live, &success), Ok(()));

        let mut maximum = vec![0];
        maximum.extend_from_slice(&(FILE_SEARCH_MAX_ROWS as u32).to_be_bytes());
        for _ in 0..FILE_SEARCH_MAX_ROWS {
            maximum.extend_from_slice(&1_u32.to_be_bytes());
            maximum.push(b'x');
        }
        assert_eq!(role.validate_result(WireAuthority::Live, &maximum), Ok(()));

        let mut io_error = vec![1];
        io_error.extend_from_slice(&13_u32.to_be_bytes());
        io_error.extend_from_slice(&1_u32.to_be_bytes());
        assert_eq!(role.validate_result(WireAuthority::Live, &io_error), Ok(()));
        let mut no_component = vec![1];
        no_component.extend_from_slice(&2_u32.to_be_bytes());
        no_component.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &no_component),
            Ok(())
        );
        assert_eq!(role.validate_result(WireAuthority::Live, &[2]), Ok(()));

        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, &success),
            Err("unavailable")
        );
        assert_eq!(
            role.validate_result(WireAuthority::PublicationPermitted, &success),
            Err("unavailable")
        );
        for malformed in [
            &[][..],
            &[0][..],
            &[0, 0, 0, 0, 1][..],
            &[0, 0, 0, 0, 0, 0][..],
            &[0, 0, 0, 0, 1, 0, 0, 0, 0][..],
            &[1][..],
            &[1, 0, 0, 0, 0, 0, 0, 0, 0][..],
            &[2, 0][..],
            &[3][..],
        ] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, malformed),
                Err("internal")
            );
        }
        let mut too_many = vec![0];
        too_many.extend_from_slice(&((FILE_SEARCH_MAX_ROWS + 1) as u32).to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &too_many),
            Err("internal")
        );
        let mut invalid_errno = vec![1];
        invalid_errno.extend_from_slice(&0_u32.to_be_bytes());
        invalid_errno.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &invalid_errno),
            Err("internal")
        );
        let mut unrepresentable_errno = vec![1];
        unrepresentable_errno.extend_from_slice(&((i32::MAX as u32) + 1).to_be_bytes());
        unrepresentable_errno.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            role.validate_result(WireAuthority::Live, &unrepresentable_errno),
            Err("internal")
        );
        assert_eq!(
            role.validate_result(
                WireAuthority::Live,
                &vec![b'x'; FILE_SEARCH_REPLY_LIMIT + 1],
            ),
            Err("limit-exceeded")
        );
    }

    #[test]
    fn media_file_reply_requires_live_binary_header_and_independent_size_limits() {
        let phase = MediaInspectPhase::ReadDocumentFile;
        let role = ReplyRole::MediaInspect(phase);
        let file_limit = phase.output_limit() - 8;
        assert!(!role.permits_publication());
        assert!(role.effect_check().is_none());
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(authority, &[0; 8]), Err("unavailable"));
        }
        for bytes in [&b""[..], &[0; 7][..]] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, bytes),
                Err("internal")
            );
        }
        assert_eq!(role.validate_result(WireAuthority::Live, &[0; 8]), Ok(()));
        let mut binary = (file_limit as u64).to_be_bytes().to_vec();
        binary.extend_from_slice(b"\xff\0");
        assert_eq!(role.validate_result(WireAuthority::Live, &binary), Ok(()));
        for size in [file_limit as u64 + 1, u64::MAX] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, &size.to_be_bytes()),
                Err("limit-exceeded")
            );
        }
        let mut maximum = vec![0; phase.output_limit()];
        maximum[..8].copy_from_slice(&(file_limit as u64).to_be_bytes());
        assert_eq!(role.validate_result(WireAuthority::Live, &maximum), Ok(()));
        maximum.push(0);
        assert_eq!(
            role.validate_result(WireAuthority::Live, &maximum),
            Err("limit-exceeded")
        );
        assert_ne!(
            role.failure_code(WireAuthority::Live, &anyhow!("unavailable")),
            "legacy-read-required"
        );
    }

    #[test]
    fn media_file_stat_reply_requires_live_exact_kind_and_lossless_integers() {
        let phase = MediaInspectPhase::StatMediaFile;
        let role = ReplyRole::MediaInspect(phase);
        assert_eq!(phase.output_limit(), 25);
        assert!(!role.permits_publication());
        assert!(role.effect_check().is_none());
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(
                role.validate_result(authority, &[0; 25]),
                Err("unavailable")
            );
        }
        for bytes in [&b""[..], &[0; 24][..]] {
            assert_eq!(
                role.validate_result(WireAuthority::Live, bytes),
                Err("internal")
            );
        }
        assert_eq!(
            role.validate_result(WireAuthority::Live, &[0; 26]),
            Err("limit-exceeded")
        );
        for (size, modified_ns) in [(0, 0), (u64::MAX, i128::MAX), (u64::MAX, i128::MIN)] {
            let mut bytes = [0; 25];
            bytes[1..9].copy_from_slice(&size.to_be_bytes());
            bytes[9..25].copy_from_slice(&modified_ns.to_be_bytes());
            for kind in 0..=2 {
                bytes[0] = kind;
                assert_eq!(role.validate_result(WireAuthority::Live, &bytes), Ok(()));
            }
            for kind in [3, u8::MAX] {
                bytes[0] = kind;
                assert_eq!(
                    role.validate_result(WireAuthority::Live, &bytes),
                    Err("internal")
                );
            }
        }
        assert_ne!(
            role.failure_code(WireAuthority::Live, &anyhow!("legacy-read-required")),
            "legacy-read-required"
        );
    }

    #[test]
    fn saved_calculator_start_requires_the_exact_funded_operation_and_launch_proof() {
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let verified =
            VerifiedRegistryLaunch::test_saved_calculator_proof(identity.clone(), "catalog");
        let unrelated = VerifiedRegistryLaunch::test_job_dispatch_status_proof(identity, "catalog");
        let valid = r#", "saved_calculator":{"input_bytes":458752}"#;
        let frame = start_frame(valid);
        let start = parse_start(START, frame.as_bytes()).unwrap();
        assert!(start.operation().is_err());
        let request = start.request_start().unwrap();
        assert!(matches!(
            request,
            RequestStart::SavedCalculator(SavedCalculatorStart {
                input_bytes: 458752,
                phase: SavedCalculatorPhase::Settle,
                caller: SavedCalculatorCaller::Ordinary,
            })
        ));
        assert!(operation_needs_active_host(&request));
        assert!(request.has_launch_proof(&verified));
        assert!(!request.has_launch_proof(&unrelated));
        assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        assert!(parse_start(START_UI_PREFERENCES, frame.as_bytes()).is_err());

        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(
            read_input_bytes(&mut client, 6, deadline).unwrap(),
            b"denied"
        );

        for invalid in [
            r#", "saved_calculator":null"#.to_owned(),
            valid.replace("458752", "0"),
            valid.replace("458752", "458753"),
            valid.replace("458752", "1,\"approved\":true"),
            valid.replace("458752", "1,\"caller\":\"side-chat\""),
            valid.replace("458752", "1,\"caller\":\"calendar\""),
            valid.replace("458752", "1,\"caller\":\"calendar-manual\""),
            valid.replace("458752", "1,\"caller\":\"calendar-status\""),
            valid.replace("458752", "1,\"caller\":\"incoming-ordinary\""),
            valid.replace("458752", "1,\"caller\":\"incoming-calendar\""),
            valid.replace("458752", "1,\"caller\":\"incoming-calendar-manual\""),
            valid.replace(
                "458752",
                "1,\"phase\":\"validate\",\"caller\":\"incoming-calendar-status\"",
            ),
            valid.replace("458752", "1,\"caller\":\"future-caller\""),
            valid.replace("458752", "\"1\""),
            format!("{valid}{valid}"),
            format!("{valid}{PROVIDER_REQUEST}"),
            format!(r#"{valid},"ui_settings_view":{{"role":"settings","input_bytes":1}}"#),
            format!(r#"{valid},"job_dispatch_status":{{"operation":"settle","input_bytes":1}}"#),
        ] {
            let frame = start_frame(&invalid);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn calculator_evaluation_requires_its_own_archive_and_live_read_only_reply() {
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let settlement =
            VerifiedRegistryLaunch::test_saved_calculator_proof(identity.clone(), "catalog");
        let evaluation =
            VerifiedRegistryLaunch::test_saved_calculator_evaluation_proof(identity, "catalog");
        let frame = start_frame(r#", "saved_calculator":{"phase":"evaluate","input_bytes":42}"#);
        let request = parse_start(START, frame.as_bytes())
            .unwrap()
            .request_start()
            .unwrap();
        assert!(!request.has_launch_proof(&settlement));
        assert!(request.has_launch_proof(&evaluation));
        assert!(operation_needs_active_host(&request));
        for caller in [
            "side-chat",
            "calendar",
            "calendar-manual",
            "calendar-status",
            "incoming-ordinary",
            "incoming-calendar",
            "incoming-calendar-manual",
        ] {
            for phase in ["validate", "evaluate"] {
                let frame = start_frame(&format!(
                    r#", "saved_calculator":{{"phase":"{phase}","input_bytes":42,"caller":"{caller}"}}"#
                ));
                let start = parse_start(START, frame.as_bytes()).unwrap();
                let request = start.request_start().unwrap();
                assert!(!request.has_launch_proof(&settlement));
                assert!(!request.has_launch_proof(&evaluation));
                assert!(operation_needs_active_host(&request));
            }
        }

        let role = saved_calculator_reply_role(SavedCalculatorPhase::Evaluate);
        let reply = br#"{"result":"Calculated: (7\n+2) = 9","is_error":false,"widget":null}"#;
        assert!(role.uses_funded_input());
        assert!(!role.permits_publication());
        assert!(role
            .validate_result(WireAuthority::AwaitingLive, reply)
            .is_err());
        assert!(role.validate_result(WireAuthority::Live, reply).is_ok());
        assert!(role
            .validate_result(WireAuthority::Live, br#"{"grant_id":"not a tool result"}"#,)
            .is_err());
        assert!(role
            .validate_result(
                WireAuthority::Live,
                br#"{"result":"9","is_error":false,"widget":{}}"#,
            )
            .is_err());
    }

    #[test]
    fn calculator_validation_funds_only_the_expression_and_requires_a_live_reply() {
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let legacy = VerifiedRegistryLaunch::test_saved_calculator_proof(identity.clone(), "catalog");
        let packed = VerifiedRegistryLaunch::test_saved_calculator_evaluation_proof(identity, "catalog");
        for size in [0, 2048, 2049] {
            let frame = start_frame(&format!(
                r#", "saved_calculator":{{"phase":"validate","input_bytes":{size}}}"#
            ));
            let start = parse_start(START, frame.as_bytes()).unwrap();
            let request = start.request_start();
            if size != 2048 {
                assert!(request.is_err());
                continue;
            }
            let request = request.unwrap();
            assert!(!request.has_launch_proof(&legacy));
            assert!(request.has_launch_proof(&packed));
            assert!(operation_needs_active_host(&request));
        }
        let role = saved_calculator_reply_role(SavedCalculatorPhase::Validate);
        assert!(role.uses_funded_input());
        assert!(!role.permits_publication());
        for reply in [
            br#"{"error":null}"#.as_slice(),
            br#"{"error":"Calculator exponent is too large"}"#,
        ] {
            assert!(role.validate_result(WireAuthority::Live, reply).is_ok());
            assert!(role.validate_result(WireAuthority::AwaitingLive, reply).is_err());
        }
        for reply in [
            br#"{}"#.as_slice(),
            br#"{"error":""}"#,
            br#"{"error":"\u0061"}"#,
            br#"{"error":null,"error":null}"#,
            br#"{"result":"42","is_error":false,"widget":null}"#,
        ] {
            assert!(role.validate_result(WireAuthority::Live, reply).is_err());
        }
    }

    #[test]
    fn saved_calculator_terminal_reply_is_bounded_and_requires_publication() {
        let role = ReplyRole::SavedCalculator;
        assert!(role.uses_funded_input());
        assert!(role.permits_publication());
        assert!(matches!(
            role.effect_check(),
            Some(AuthorityCheck::Publication)
        ));
        assert!(role.reports_uncertain_publication());
        let id = format!("policy-derived-v1-{}-{}", "a".repeat(64), "b".repeat(64));
        let digest = format!("sha256:{}", "c".repeat(64));
        let reply =
            format!(r#"{{"grant_id":"{id}","operation_capture_digest":"{digest}","scope":{{}}}}"#);
        for authority in [WireAuthority::AwaitingLive, WireAuthority::Live] {
            assert_eq!(
                role.validate_result(authority, reply.as_bytes()),
                Err("unavailable")
            );
        }
        let permitted = WireAuthority::PublicationPermitted;
        assert_eq!(role.validate_result(permitted, reply.as_bytes()), Ok(()));
        for invalid in [
            reply.replace(&id, "ordinary-grant"),
            reply.replace(&digest, "sha256:bad"),
            reply.replace("{}", "[]"),
            reply.replace("{}", "\"{}\""),
            reply.replace("\"scope\":", "\"unexpected\":true,\"scope\":"),
            reply.replace("\"scope\":", "\"scope\":{},\"scope\":"),
            format!(" {reply}"),
            format!("{reply} "),
            "x".repeat(saved_calculator::REPLY_LIMIT + 1),
        ] {
            assert_eq!(
                role.validate_result(permitted, invalid.as_bytes()),
                Err("publication-unconfirmed")
            );
        }
        assert_eq!(
            role.failure_code(permitted, &anyhow!("failed after permit")),
            "publication-unconfirmed"
        );
        assert_ne!(
            role.failure_code(WireAuthority::Live, &ModelRegistryRequiresLegacyRead.into()),
            "legacy-read-required"
        );
    }

    #[test]
    fn saved_calculator_socket_authorizes_once_and_has_no_post_permit_fallback() {
        let role = ReplyRole::SavedCalculator;
        let input = br#"{"operation":{"number":1e-07}}"#;
        let id = format!("policy-derived-v1-{}-{}", "a".repeat(64), "b".repeat(64));
        let digest = format!("sha256:{}", "c".repeat(64));
        let reply =
            format!(r#"{{"grant_id":"{id}","operation_capture_digest":"{digest}","scope":{{}}}}"#);
        for cancelled in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let response = reply.as_bytes().to_vec();
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert_eq!(wire.receive_funded_input(input.len(), deadline).unwrap(), input);
                wire.exchange_authority(AuthorityCheck::Live, deadline).unwrap();
                wire.exchange_authority(role.effect_check().unwrap(), deadline).unwrap();
                let final_check = wire.exchange_authority(AuthorityCheck::Live, deadline);
                if cancelled {
                    let error = final_check.expect_err("post-permit cancellation stops delivery");
                    let failure = role.failure_code(wire.authority, &error);
                    send_frame(&mut wire.stream, FAILURE, failure.as_bytes(), deadline).unwrap();
                } else {
                    final_check.unwrap();
                    role.validate_result(wire.authority, &response).unwrap();
                    send_frame(&mut wire.stream, PLAN, &response, deadline).unwrap();
                }
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input, deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (PUBLISH_CHECK, 0));
            send_frame(&mut client, PUBLISH_PERMIT, &[], deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, if cancelled { CANCEL } else { LIVE }, &[], deadline).unwrap();
            let (tag, bytes) = read_header(&mut client, deadline).unwrap();
            let body = read_input_bytes(&mut client, bytes, deadline).unwrap();
            if cancelled {
                assert_eq!((tag, body.as_slice()), (FAILURE, b"publication-unconfirmed".as_slice()));
            } else {
                assert_eq!((tag, body.as_slice()), (PLAN, reply.as_bytes()));
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn funded_data_reads_exact_body_before_the_live_check() {
        for input_bytes in [
            APPLICATION_PRESENTATION_INPUT_LIMIT,
            UI_SETTINGS_VIEW_INPUT_LIMIT,
            ConversationCompletePhase::Prepare.input_limit(),
            ConversationCompletePhase::Finish.input_limit(),
            McpGatewayPhase::PrepareCall.input_limit(),
            McpGatewayPhase::ProjectResult.input_limit(),
            SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT,
            448 * 1024,
        ] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let input = format!(
                r#"{{"scale":0.625,"example":"猫{}"}}"#,
                "a".repeat(input_bytes - r#"{"scale":0.625,"example":"猫"}"#.len())
            );
            assert_eq!(input.len(), input_bytes);
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert!(!wire.funded_input_received);
                let input = wire.receive_funded_input(input_bytes, deadline).unwrap();
                assert!(wire.funded_input_received);
                wire.exchange_authority(AuthorityCheck::Live, deadline)
                    .unwrap();
                assert!(wire.authority == WireAuthority::Live);
                assert!(wire.receive_funded_input(input_bytes, deadline).is_err());
                input
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            send_frame(&mut client, ORCHESTRATION_INPUT, input.as_bytes(), deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(worker.join().unwrap(), input.as_bytes());
        }
    }

    #[test]
    fn funded_data_body_stops_on_cancel_bad_framing_or_deadline() {
        for (tag, size, expected) in [
            (CANCEL, 0u32, "cancelled"),
            (ORCHESTRATION_INPUT, 1u32, "invalid"),
            (PUBLISH_PERMIT, 0u32, "invalid"),
        ] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let worker = thread::spawn(move || {
                let mut wire = Wire::new(server);
                assert!(wire.receive_funded_input(2, deadline).is_err());
                assert!(!wire.funded_input_received);
                assert_eq!(wire.stop.unwrap().reply(), Some(expected));
            });
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
            let [a, b, c, d] = size.to_be_bytes();
            client.write_all(&[tag, a, b, c, d]).unwrap();
            worker.join().unwrap();
        }
        let (_client, server) = UnixStream::pair().unwrap();
        let mut wire = Wire::new(server);
        let deadline = Instant::now() + Duration::from_millis(30);
        assert!(wire.receive_funded_input(2, deadline).is_err());
        assert!(matches!(wire.stop, Some(Stop::Deadline)));
        assert!(!wire.funded_input_received);
    }

    #[test]
    fn ui_settings_view_replies_require_live_authority_and_allow_finite_decimals() {
        let role = ReplyRole::UiSettingsView;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        let invalid = OriginalUiSettingsViewError::Invalid.into();
        let legacy = OriginalUiSettingsViewError::RequiresLegacyCodec.into();
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(authority, b"{}"), Err("unavailable"));
            assert_eq!(role.failure_code(authority, &invalid), "unavailable");
            assert_eq!(role.failure_code(authority, &legacy), "unavailable");
        }
        let live = WireAuthority::Live;
        assert_eq!(role.failure_code(live, &invalid), "invalid");
        assert_eq!(role.failure_code(live, &legacy), "legacy-read-required");
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(live, &anyhow!("legacy-read-required")),
            "unavailable"
        );
        let at_limit = format!(
            r#"{{"scale":0.625,"title":"猫{}"}}"#,
            "a".repeat(UI_SETTINGS_VIEW_RESULT_LIMIT - r#"{"scale":0.625,"title":"猫"}"#.len()),
        );
        assert_eq!(at_limit.len(), UI_SETTINGS_VIEW_RESULT_LIMIT);
        assert_eq!(role.validate_result(live, at_limit.as_bytes()), Ok(()));
        assert_eq!(
            role.validate_result(live, (at_limit + " ").as_bytes()),
            Err("limit-exceeded")
        );
        for invalid in [
            b"null".as_slice(),
            b"[]",
            b"{}{}",
            b"{\"n\":NaN}",
            b"{\"\xff\":1}",
        ] {
            assert_eq!(role.validate_result(live, invalid), Err("internal"));
        }
    }

    #[test]
    fn application_presentation_returns_live_bounded_objects_without_effects_or_fallback() {
        let role = ReplyRole::ApplicationPresentation;
        assert!(role.effect_check().is_none());
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(authority, b"{}"), Err("unavailable"));
        }
        let live = WireAuthority::Live;
        let at_limit = format!(
            r#"{{"data":"{}"}}"#,
            "a".repeat(APPLICATION_PRESENTATION_RESULT_LIMIT - r#"{"data":""}"#.len())
        );
        assert_eq!(at_limit.len(), APPLICATION_PRESENTATION_RESULT_LIMIT);
        assert_eq!(role.validate_result(live, at_limit.as_bytes()), Ok(()));
        assert_eq!(
            role.validate_result(live, (at_limit + " ").as_bytes()),
            Err("limit-exceeded")
        );
        for invalid in [b"null".as_slice(), b"[]", b"{}{}", b"{\"\xff\":1}"] {
            assert_eq!(role.validate_result(live, invalid), Err("internal"));
        }
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(live, &SavedOrchestrationStepError::Invalid.into()),
            "invalid"
        );
        assert_eq!(
            role.failure_code(live, &SavedOrchestrationStepError::Capacity.into()),
            "limit-exceeded"
        );
    }

    #[test]
    fn conversation_complete_returns_live_bounded_objects_without_effects_or_fallback() {
        let role = ReplyRole::ConversationComplete;
        assert!(role.uses_funded_input());
        assert!(role.effect_check().is_none());
        assert!(role
            .validate_result(WireAuthority::AwaitingLive, b"{}")
            .is_err());
        assert!(role
            .validate_result(WireAuthority::PublicationPermitted, b"{}")
            .is_err());
        let live = WireAuthority::Live;
        let mut output = format!(
            r#"{{"data":"{}"}}"#,
            "a".repeat(CONVERSATION_COMPLETE_RESULT_LIMIT - r#"{"data":""}"#.len())
        );
        assert!(role.validate_result(live, output.as_bytes()).is_ok());
        output.push(' ');
        assert_eq!(
            role.validate_result(live, output.as_bytes()),
            Err("limit-exceeded")
        );
        assert!(role.validate_result(live, b"[]").is_err());
        for (error, code) in [
            (ModelRegistryRequiresLegacyRead.into(), "unavailable"),
            (NativeArtifactError::Denied.into(), "denied"),
            (
                NativeArtifactError::Execution(NativeDataIoError::Cancelled).into(),
                "cancelled",
            ),
            (SavedOrchestrationStepError::Invalid.into(), "invalid"),
            (
                SavedOrchestrationStepError::Capacity.into(),
                "limit-exceeded",
            ),
        ] {
            assert_eq!(role.failure_code(live, &error), code);
        }
    }

    #[test]
    fn saved_orchestration_start_requires_a_bounded_length_and_no_other_operation() {
        let start = |descriptor: &str, extra: &str| {
            start_frame(&format!(r#", "saved_orchestration":{descriptor}{extra}"#))
        };
        for (field, caller) in [
            ("", SavedOrchestrationCaller::Ordinary),
            (
                r#", "caller":"calendar""#,
                SavedOrchestrationCaller::Calendar,
            ),
            (
                r#", "caller":"calendar-manual""#,
                SavedOrchestrationCaller::CalendarManual,
            ),
            (
                r#", "caller":"calendar-status""#,
                SavedOrchestrationCaller::CalendarStatus,
            ),
        ] {
            for input_bytes in [1, SAVED_ORCHESTRATION_FRAME_LIMIT] {
                let frame = start(&format!(r#"{{"input_bytes":{input_bytes}{field}}}"#), "");
                validate_start_size(START, frame.len()).unwrap();
                assert!(matches!(
                    parse_start(START, frame.as_bytes()).unwrap().request_start(),
                    Ok(RequestStart::SavedOrchestration {
                        input_bytes: declared,
                        caller: actual,
                        calendar_source: None,
                    })
                        if declared == input_bytes && actual == caller
                ));
                assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            }
        }
        let bound = start(
            r#"{"input_bytes":1,"caller":"calendar","calendar_source":{"key":"job/day:1","turn_id":"calendar:turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
            "",
        );
        assert!(matches!(
            parse_start(START, bound.as_bytes())
                .unwrap()
                .request_start()
                .unwrap(),
            RequestStart::SavedOrchestration {
                caller: SavedOrchestrationCaller::Calendar,
                calendar_source: Some(CalendarSourceBinding {
                    key,
                    turn_id,
                    source_digest,
                }),
                ..
            } if key == "job/day:1"
                && turn_id == "calendar:turn"
                && source_digest == format!("sha256:{}", "a".repeat(64))
        ));
        for descriptor in [
            "{}".to_owned(),
            "null".to_owned(),
            "[1]".to_owned(),
            r#"{"input_bytes":0}"#.to_owned(),
            r#"{"input_bytes":-1}"#.to_owned(),
            r#"{"input_bytes":true}"#.to_owned(),
            r#"{"input_bytes":"1"}"#.to_owned(),
            r#"{"input_bytes":1,"input_bytes":1}"#.to_owned(),
            r#"{"input_bytes":1,"input":{}}"#.to_owned(),
            r#"{"input_bytes":1,"caller":null}"#.to_owned(),
            r#"{"input_bytes":1,"caller":true}"#.to_owned(),
            r#"{"input_bytes":1,"caller":{"calendar":null}}"#.to_owned(),
            r#"{"input_bytes":1,"caller":"ordinary"}"#.to_owned(),
            r#"{"input_bytes":1,"caller":"calendar","caller":"calendar"}"#.to_owned(),
            r#"{"input_bytes":1,"calendar_source":null}"#.to_owned(),
            r#"{"input_bytes":1,"calendar_source":{"key":"job","turn_id":"turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.to_owned(),
            r#"{"input_bytes":1,"calendar_source":{"key":"job","turn_id":"turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","extra":true}}"#.to_owned(),
            r#"{"input_bytes":1,"calendar_source":{"key":"../job","turn_id":"turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.to_owned(),
            r#"{"input_bytes":1,"caller":"calendar","calendar_source":{"key":"job","turn_id":"turn/path","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.to_owned(),
            r#"{"input_bytes":1,"caller":"calendar","calendar_source":{"key":"job","turn_id":"turn","source_digest":"sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}}"#.to_owned(),
            r#"{"input_bytes":1,"caller":"calendar","calendar_source":{"key":"job","turn_id":"turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"calendar_source":{"key":"job","turn_id":"turn","source_digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#.to_owned(),
            format!(
                r#"{{"input_bytes":{}}}"#,
                SAVED_ORCHESTRATION_FRAME_LIMIT + 1
            ),
        ] {
            let frame = start(&descriptor, "");
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{descriptor}"
            );
        }
        for extra in [
            PROVIDER_REQUEST,
            r#", "model_list":{}"#,
            r#", "apply":{}"#,
            r#", "saved_orchestration":{"input_bytes":1}"#,
        ] {
            let frame = start(r#"{"input_bytes":1}"#, extra);
            assert!(
                parse_start(START, frame.as_bytes())
                    .and_then(|start| start.request_start())
                    .is_err(),
                "{extra}"
            );
        }
    }

    #[test]
    fn saved_orchestration_admits_only_the_callers_proof_before_body_ready() {
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        for granted in SavedOrchestrationCaller::ALL {
            let proof = VerifiedRegistryLaunch::test_saved_orchestration_proof_for(
                identity.clone(),
                "catalog",
                granted,
            );
            for caller in SavedOrchestrationCaller::ALL {
                let request = RequestStart::SavedOrchestration {
                    caller,
                    input_bytes: 2,
                    calendar_source: None,
                };
                assert_eq!(request.has_launch_proof(&proof), caller == granted);
                if caller != granted {
                    let rejection = if caller == SavedOrchestrationCaller::Ordinary {
                        (INAPPLICABLE, b"".as_slice())
                    } else {
                        (FAILURE, b"denied".as_slice())
                    };
                    let (mut client, mut server) = UnixStream::pair().unwrap();
                    let deadline = Instant::now() + FRAME_TIMEOUT;
                    request
                        .reject_missing_launch_proof(&mut server, deadline)
                        .unwrap();
                    let (tag, bytes) = read_header(&mut client, deadline).unwrap();
                    assert_eq!(tag, rejection.0);
                    assert_eq!(
                        read_input_bytes(&mut client, bytes, deadline).unwrap(),
                        rejection.1
                    );
                }
                let bound_request = RequestStart::SavedOrchestration {
                    caller,
                    input_bytes: 2,
                    calendar_source: Some(CalendarSourceBinding {
                        key: "job/day:1".into(),
                        turn_id: "calendar:turn".into(),
                        source_digest: format!("sha256:{}", "a".repeat(64)),
                    }),
                };
                let source_caller = saved_orchestration_source_caller(caller);
                let expected = caller == granted
                    && source_caller.is_some_and(|source_caller| {
                        proof.permits_scheduled_source_ledger(source_caller)
                    });
                assert_eq!(bound_request.has_launch_proof(&proof), expected);
            }
        }
    }

    #[test]
    fn saved_orchestration_receives_large_exact_bytes_after_body_ready() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let padding_bytes = SAVED_ORCHESTRATION_FRAME_LIMIT - r#"{"input":""}"#.len();
        let padding = "猫".repeat(padding_bytes / "猫".len());
        let remainder = "a".repeat(padding_bytes % "猫".len());
        let input = format!(r#"{{"input":"{padding}{remainder}"}}"#).into_bytes();
        assert_eq!(input.len(), SAVED_ORCHESTRATION_FRAME_LIMIT);
        let input_bytes = input.len();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let worker = thread::spawn(move || {
            let input = receive_orchestration_input(&mut server, input_bytes, deadline)
                .unwrap()
                .unwrap();
            let mut wire = Wire::new(server);
            wire.exchange_authority(AuthorityCheck::Live, deadline)
                .unwrap();
            assert!(wire.authority == WireAuthority::Live);
            input
        });
        assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
        send_frame(&mut client, ORCHESTRATION_INPUT, &input, deadline).unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
        send_frame(&mut client, LIVE, &[], deadline).unwrap();
        assert_eq!(worker.join().unwrap(), input);
    }

    #[test]
    fn saved_orchestration_rejects_wrong_body_header_without_reading_a_body() {
        let input_bytes = 17;
        for (tag, size) in [
            (LIVE, input_bytes),
            (ORCHESTRATION_INPUT, 0),
            (ORCHESTRATION_INPUT, input_bytes - 1),
            (ORCHESTRATION_INPUT, input_bytes + 1),
            (ORCHESTRATION_INPUT, u32::MAX),
            (CANCEL, 1),
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let [a, b, c, d] = size.to_be_bytes();
            client.write_all(&[tag, a, b, c, d]).unwrap();
            let deadline = Instant::now() + FRAME_TIMEOUT;
            let error = receive_orchestration_input(&mut server, input_bytes as usize, deadline)
                .unwrap_err();
            assert_eq!(error.to_string(), "invalid Saved Orchestration input frame");
            assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));
        }
    }

    #[test]
    fn saved_orchestration_body_phase_honors_cancel_and_the_frame_deadline() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        send_frame(&mut client, CANCEL, &[], deadline).unwrap();
        assert!(receive_orchestration_input(&mut server, 2, deadline)
            .unwrap()
            .is_none());
        assert_eq!(read_header(&mut client, deadline).unwrap(), (BODY_READY, 0));

        client
            .write_all(&[ORCHESTRATION_INPUT, 0, 0, 0, 2, b'{'])
            .unwrap();
        let deadline = Instant::now() + Duration::from_millis(30);
        let error = receive_orchestration_input(&mut server, 2, deadline).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn saved_orchestration_requires_live_object_results_and_forbids_publication_and_fallback() {
        let role = ReplyRole::SavedOrchestration;
        assert!(!role.permits_publication());
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.validate_result(authority, b"{}"), Err("unavailable"));
        }
        let live = WireAuthority::Live;
        assert_eq!(
            role.validate_result(live, r#" {"猫":1} "#.as_bytes()),
            Ok(())
        );
        for invalid in [b"".as_slice(), b"null", b"[]", b"{}{}", b"{\"\xff\":1}"] {
            assert_eq!(role.validate_result(live, invalid), Err("internal"));
        }
        let at_limit = format!(
            "{{\"result\":\"{}\"}}",
            "a".repeat(SAVED_ORCHESTRATION_FRAME_LIMIT - 13)
        );
        assert_eq!(at_limit.len(), SAVED_ORCHESTRATION_FRAME_LIMIT);
        assert_eq!(role.validate_result(live, at_limit.as_bytes()), Ok(()));
        let too_large = at_limit + " ";
        assert_eq!(
            role.validate_result(live, too_large.as_bytes()),
            Err("limit-exceeded")
        );
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(live, &SavedOrchestrationStepError::Invalid.into()),
            "invalid"
        );
        assert_eq!(
            role.failure_code(live, &SavedOrchestrationStepError::Capacity.into()),
            "limit-exceeded"
        );
    }

    #[test]
    fn save_start_borrows_only_two_object_inputs() {
        let request = r#"{"model_id": "gemma-3-1b"}"#;
        let provider = r#"{"revision":1,"providers":[]}"#;
        let save = format!(r#", "model_save":{{"request":{request},"provider":{provider}}}"#);
        let frame = start_frame(&save);
        let start: Start<'_> = serde_json::from_str(&frame).unwrap();
        let NativeRegistryRequest::ModelSave {
            request: raw,
            provider: snapshot,
        } = start.operation().unwrap()
        else {
            panic!("expected Model Save");
        };
        assert_eq!(raw, request.as_bytes());
        assert_eq!(snapshot, provider.as_bytes());
        for extra in [
            PROVIDER_REQUEST,
            r#", "model_list": {}"#,
            r#", "apply": {}"#,
        ] {
            let frame = start_frame(&format!("{save}{extra}"));
            assert!(serde_json::from_str::<Start<'_>>(&frame)
                .unwrap()
                .operation()
                .is_err());
        }
        for body in [
            r#"null"#,
            r#"{}"#,
            r#"{"request":[],"provider":{}}"#,
            r#"{"request":{},"provider":{},"permit":true}"#,
        ] {
            let frame = start_frame(&format!(r#", "model_save":{body}"#));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err());
        }
    }

    #[test]
    fn conversation_record_presentation_is_requested_only_by_an_ordinary_shell_read() {
        let body =
            r#"{"caller":"shell","conversation_id":"stored","presentation":"conversation_record"}"#;
        let frame = start_frame(&format!(r#", "conversation_get":{body}"#));
        let start: Start<'_> = serde_json::from_str(&frame).unwrap();
        assert!(matches!(
            start.operation().unwrap(),
            NativeRegistryRequest::ConversationGet {
                caller: ConversationReadCaller::Shell,
                presentation: true,
                ..
            }
        ));

        for body in [
            r#"{"caller":"saved-turn","conversation_id":"stored","presentation":"conversation_record"}"#,
            r#"{"caller":"saved-orchestration","conversation_id":"stored","linked_context":true,"presentation":"conversation_record"}"#,
            r#"{"caller":"shell","conversation_id":"stored","presentation":"conversation_list"}"#,
            r#"{"caller":"shell","conversation_id":"stored","presentation":null}"#,
        ] {
            let frame = start_frame(&format!(r#", "conversation_get":{body}"#));
            let result = serde_json::from_str::<Start<'_>>(&frame)
                .map_err(anyhow::Error::from)
                .and_then(|start| start.operation());
            assert!(result.is_err(), "{body}");
        }
    }

    #[test]
    fn conversation_get_accepts_only_its_fixed_caller_and_conversation_id() {
        for (wire_caller, expected_caller) in [
            ("shell", ConversationReadCaller::Shell),
            ("saved-turn", ConversationReadCaller::SavedTurn),
            (
                "saved-orchestration",
                ConversationReadCaller::SavedOrchestration,
            ),
        ] {
            let frame = start_frame(&format!(
                r#", "conversation_get":{{"caller":"{wire_caller}","conversation_id":"会話"}}"#
            ));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            let NativeRegistryRequest::ConversationGet {
                caller,
                conversation_id,
                presentation,
            } = start.operation().unwrap()
            else {
                panic!("expected Conversation Get");
            };
            assert_eq!(caller, expected_caller);
            assert_eq!(conversation_id, "会話");
            assert!(!presentation);
        }

        for body in [
            r#"null"#,
            r#"{}"#,
            r#"["shell","stored"]"#,
            r#"{"caller":"shell"}"#,
            r#"{"conversation_id":"stored"}"#,
            r#"{"caller":"unknown","conversation_id":"stored"}"#,
            r#"{"caller":"saved_turn","conversation_id":"stored"}"#,
            r#"{"caller":{"shell":null},"conversation_id":"stored"}"#,
            r#"{"caller":"shell","conversation_id":123}"#,
            r#"{"caller":"shell","conversation_id":"stored","profile_id":"other"}"#,
            r#"{"caller":"shell","caller":"saved-turn","conversation_id":"stored"}"#,
        ] {
            let frame = start_frame(&format!(r#", "conversation_get":{body}"#));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err(), "{body}");
        }
    }

    #[test]
    fn linked_conversation_context_accepts_only_the_fixed_child_and_saved_caller() {
        let get = r#", "conversation_get":{"caller":"saved-orchestration","conversation_id":"Side.1:child","linked_context":true}"#;
        let frame = start_frame(get);
        let start = parse_start(START, frame.as_bytes()).unwrap();
        let NativeRegistryRequest::LinkedConversationContext { conversation_id } =
            start.operation().unwrap()
        else {
            panic!("expected private linked Conversation context");
        };
        assert_eq!(conversation_id, "Side.1:child");

        for rejected in [
            get.replace("saved-orchestration", "shell"),
            get.replace("saved-orchestration", "saved-turn"),
            get.replace("Side.1:child", "../child"),
            get.replace("Side.1:child", &"x".repeat(257)),
            get.replace("Side.1:child", ""),
            get.replace("true", "null"),
            get.replace("true", "true,\"parent_id\":\"chosen\""),
            format!("{get}{PROVIDER_REQUEST}"),
        ] {
            let frame = start_frame(&rejected);
            assert!(parse_start(START, frame.as_bytes())
                .and_then(|start| start.operation())
                .is_err());
        }

        let nonce = "0123456789abcdef0123456789abcdef";
        let linked_get = |parent: &str, context: &str| {
            start_frame(&format!(
                r#", "conversation_get":{{"caller":"saved-orchestration","conversation_id":"Side.1:child","linked_parent":{parent}{context}}}"#
            ))
        };
        for (mode, expected) in [
            ("retain", LinkedConversationReadMode::Retain),
            ("reuse", LinkedConversationReadMode::Reuse),
            (
                "retain-for-recheck",
                LinkedConversationReadMode::RetainForRecheck,
            ),
            ("recheck-child", LinkedConversationReadMode::RecheckChild),
            ("recheck-parent", LinkedConversationReadMode::RecheckParent),
        ] {
            let parent = format!(r#"{{"mode":"{mode}","nonce":"{nonce}"}}"#);
            for context in ["", r#","linked_context":false"#] {
                let frame = linked_get(&parent, context);
                let start = parse_start(START, frame.as_bytes()).unwrap();
                let NativeRegistryRequest::LinkedConversationRead {
                    conversation_id,
                    nonce: parsed_nonce,
                    mode: parsed_mode,
                } = start.operation().unwrap()
                else {
                    panic!("expected private linked Conversation read");
                };
                assert_eq!(conversation_id, "Side.1:child");
                assert_eq!(parsed_nonce.as_slice(), nonce.as_bytes());
                assert_eq!(parsed_mode, expected);
            }
        }

        let parent = format!(r#"{{"mode":"retain","nonce":"{nonce}"}}"#);
        let valid = linked_get(&parent, "");
        for rejected in [
            linked_get("null", ""),
            linked_get("[]", ""),
            linked_get("{}", ""),
            linked_get(&format!(r#"["retain","{nonce}"]"#), ""),
            linked_get(&format!(r#"{{"nonce":"{nonce}"}}"#), ""),
            linked_get(r#"{"mode":"retain"}"#, ""),
            linked_get(&parent.replace("retain", "fetch"), ""),
            linked_get(&parent.replace("retain", "Retain"), ""),
            linked_get(&parent.replace(nonce, &nonce.to_uppercase()), ""),
            linked_get(&parent.replace(nonce, &nonce[..31]), ""),
            linked_get(&parent.replace(nonce, &format!("{nonce}0")), ""),
            linked_get(&parent.replace("abcd", "abcz"), ""),
            linked_get(&parent.replace("abcd", "abc猫"), ""),
            linked_get(&parent.replace('}', r#","parent_id":"chosen"}"#), ""),
            linked_get(&parent.replace('}', r#","mode":"reuse"}"#), ""),
            linked_get(&parent, r#","linked_context":true"#),
            valid.replace("saved-orchestration", "shell"),
            valid.replace("saved-orchestration", "saved-turn"),
            valid.replace("Side.1:child", "../child"),
            valid.replace("Side.1:child", "子"),
            valid.replace("Side.1:child", &"x".repeat(257)),
            valid.replace("Side.1:child", ""),
        ] {
            assert!(
                parse_start(START, rejected.as_bytes())
                    .and_then(|start| start.operation())
                    .is_err(),
                "{rejected}"
            );
        }
    }

    #[test]
    fn conversation_get_cannot_share_a_start_with_another_operation() {
        let get = r#", "conversation_get":{"caller":"shell","conversation_id":"stored"}"#;
        for extra in [
            PROVIDER_REQUEST,
            r#", "apply": {}"#,
            r#", "model_list": {}"#,
            r#", "conversation_list": {}"#,
            r#", "model_save": {"request":{},"provider":{}}"#,
        ] {
            let frame = start_frame(&format!("{get}{extra}"));
            assert!(serde_json::from_str::<Start<'_>>(&frame)
                .unwrap()
                .operation()
                .is_err());
        }
        assert!(serde_json::from_str::<Start<'_>>(&start_frame(&format!("{get}{get}"))).is_err());
        assert_eq!(
            failure_code(&ConversationRegistryRequiresLegacyRead.into()),
            "legacy-read-required"
        );
    }

    #[test]
    fn conversation_list_start_accepts_only_the_fixed_optional_presentation() {
        let start = start_frame(r#", "conversation_list": {}"#);
        let raw = serde_json::from_str::<Start<'_>>(&start)
            .unwrap()
            .operation()
            .unwrap();
        assert!(matches!(&raw, NativeRegistryRequest::ConversationList));

        let start = start_frame(r#", "conversation_list": {"presentation":"conversation_list"}"#);
        let presentation = serde_json::from_str::<Start<'_>>(&start)
            .unwrap()
            .operation()
            .unwrap();
        assert!(matches!(
            &presentation,
            NativeRegistryRequest::ConversationListPresentation
        ));

        let raw_reply = reply_role_for_request(&raw);
        let presentation_reply = reply_role_for_request(&presentation);
        assert!(matches!(raw_reply, ReplyRole::ConversationRead));
        assert!(presentation_reply == raw_reply);
        assert!(!presentation_reply.permits_publication());
        assert_eq!(
            presentation_reply.result_limit(WireAuthority::Live),
            (1024 * 1024, "legacy-read-required")
        );
        assert!(presentation_reply
            .validate_result(WireAuthority::Live, br#"{"items":[]}"#)
            .is_ok());
        assert!(presentation_reply
            .validate_result(
                WireAuthority::Live,
                br#"{"owner":{"items":[]},"presentation":{"model":null,"total":0,"store_revision":0}}"#,
            )
            .is_ok());
        let at_limit = vec![b'x'; 1024 * 1024];
        assert_eq!(
            presentation_reply.validate_result(WireAuthority::Live, &at_limit),
            Ok(())
        );
        let over_limit = vec![b'x'; at_limit.len() + 1];
        assert_eq!(
            presentation_reply.validate_result(WireAuthority::Live, &over_limit),
            Err("legacy-read-required")
        );
        assert!(operation_needs_active_host(&RequestStart::Inline(raw)));
        assert!(operation_needs_active_host(&RequestStart::Inline(
            presentation
        )));

        for value in [
            "null",
            "[]",
            r#"{"caller":"shell"}"#,
            r#"{"conversation_id":"id"}"#,
            r#"{"presentation":null}"#,
            r#"{"presentation":""}"#,
            r#"{"presentation":"model"}"#,
            r#"{"presentation":"Conversation_List"}"#,
            r#"{"presentation":0}"#,
            r#"{"presentation":true}"#,
            r#"{"presentation":[]}"#,
            r#"{"presentation":{}}"#,
            r#"{"presentation":"conversation_list","unknown":true}"#,
            r#"{"presentation":"conversation_list","presentation":"conversation_list"}"#,
        ] {
            let start = start_frame(&format!(r#", "conversation_list": {value}"#));
            assert!(serde_json::from_str::<Start<'_>>(&start).is_err());
        }

        let presentation = r#", "conversation_list": {"presentation":"conversation_list"}"#;
        for extra in [PROVIDER_REQUEST, r#", "model_list": {}"#] {
            let start = start_frame(&format!("{presentation}{extra}"));
            assert!(serde_json::from_str::<Start<'_>>(&start)
                .unwrap()
                .operation()
                .is_err());
        }
    }

    #[test]
    fn saved_receipt_preserves_the_raw_bounded_turn_id_for_each_caller() {
        for (wire_caller, expected_caller, id) in [
            ("saved-turn", OriginalSavedReceiptRole::SavedTurn, ""),
            (
                "saved-reconcile",
                OriginalSavedReceiptRole::SavedReconcile,
                "\u{001c}  保存🧾-turn\t",
            ),
            (
                "side-chat-turn",
                OriginalSavedReceiptRole::SideChatTurn,
                "side-chat/保存",
            ),
            (
                "side-chat-reconcile",
                OriginalSavedReceiptRole::SideChatReconcile,
                &"🧾".repeat(SAVED_RECEIPT_TURN_ID_MAX_CHARS),
            ),
        ] {
            let encoded_id = serde_json::to_string(id).unwrap();
            let frame = start_frame(&format!(
                r#", "conversation_receipt":{{"caller":"{wire_caller}","turn_id":{encoded_id}}}"#
            ));
            assert!(frame.len() <= JSON_LIMIT);
            let start = parse_start(START, frame.as_bytes()).unwrap();
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            let NativeRegistryRequest::ConversationReceipt { caller, turn_id } =
                start.operation().unwrap()
            else {
                panic!("expected saved receipt lookup");
            };
            assert_eq!(caller, expected_caller);
            assert_eq!(turn_id, id);
        }

        let oversized = "🧾".repeat(SAVED_RECEIPT_TURN_ID_MAX_CHARS + 1);
        for caller in ["saved-turn", "side-chat-reconcile"] {
            let frame = start_frame(&format!(
                r#", "conversation_receipt":{{"caller":"{caller}","turn_id":"{oversized}"}}"#
            ));
            assert!(frame.len() <= JSON_LIMIT);
            assert!(parse_start(START, frame.as_bytes()).is_err());
        }
    }

    #[test]
    fn saved_receipt_rejects_other_operations_and_unrecognized_fields() {
        for body in [
            r#"null"#,
            r#"["saved-turn","turn-id"]"#,
            r#"{"caller":"shell","turn_id":"stored"}"#,
            r#"{"caller":"saved-orchestration","turn_id":"stored"}"#,
            r#"{"caller":"side-chat","turn_id":"stored"}"#,
            r#"{"caller":"side-chat-reconcile ","turn_id":"stored"}"#,
            r#"{"caller":"side_chat_turn","turn_id":"stored"}"#,
            r#"{"caller":"saved-turn"}"#,
            r#"{"caller":"saved-turn","turn_id":42}"#,
            r#"{"caller":"saved-turn","turn_id":"stored","profile_id":"elsewhere"}"#,
            r#"{"caller":"saved-turn","turn_id":"stored","publish":true}"#,
            r#"{"caller":"saved-turn","caller":"saved-reconcile","turn_id":"stored"}"#,
            r#"{"caller":"saved-turn","turn_id":"stored","turn_id":"elsewhere"}"#,
        ] {
            let frame = start_frame(&format!(r#", "conversation_receipt":{body}"#));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err(), "{body}");
        }

        let receipt = r#", "conversation_receipt":{"caller":"saved-turn","turn_id":"stored"}"#;
        for other in [
            PROVIDER_REQUEST,
            r#", "apply": {}"#,
            r#", "model_list": {}"#,
            r#", "model_save": {"request":{},"provider":{}}"#,
            r#", "conversation_get": {"caller":"saved-turn","conversation_id":"stored"}"#,
            r#", "model_resolve": {"role":"generate","identifier":"local"}"#,
        ] {
            let frame = start_frame(&format!("{receipt}{other}"));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            assert!(start.operation().is_err(), "{other}");
        }
        assert!(
            serde_json::from_str::<Start<'_>>(&start_frame(&format!("{receipt}{receipt}")))
                .is_err()
        );
    }

    #[test]
    fn model_resolve_accepts_only_fixed_roles_and_canonical_identifiers() {
        let identifier = format!("A._:/-{}", "9".repeat(250));
        for (wire_role, expected_role) in [
            ("quote-generate", OriginalModelResolveRole::QuoteGenerate),
            ("quote-stream", OriginalModelResolveRole::QuoteStream),
            ("generate", OriginalModelResolveRole::Generate),
            ("stream", OriginalModelResolveRole::Stream),
        ] {
            let frame = start_frame(&format!(
                r#", "model_resolve":{{"role":"{wire_role}","identifier":"{identifier}"}}"#
            ));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            let NativeRegistryRequest::ModelResolve {
                role,
                identifier: decoded_identifier,
            } = start.operation().unwrap()
            else {
                panic!("expected Model Resolve");
            };
            assert_eq!(role, expected_role);
            assert_eq!(decoded_identifier, identifier);
        }

        for invalid in ["", "-a", "a b", " a", "a ", "a\n", "a/猫", &"a".repeat(257)] {
            let invalid = serde_json::to_string(invalid).unwrap();
            let frame = start_frame(&format!(
                r#", "model_resolve":{{"role":"generate","identifier":{invalid}}}"#
            ));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err());
        }

        for body in [
            r#"null"#,
            r#"["generate","local"]"#,
            r#"{"identifier":"local"}"#,
            r#"{"role":"generate"}"#,
            r#"{"role":"quote_generate","identifier":"local"}"#,
            r#"{"role":{"generate":null},"identifier":"local"}"#,
            r#"{"role":"generate","identifier":123}"#,
            r#"{"role":"generate","identifier":"local","profile_id":"elsewhere"}"#,
            r#"{"role":"generate","role":"stream","identifier":"local"}"#,
            r#"{"role":"generate","identifier":"local","identifier":"elsewhere"}"#,
        ] {
            let frame = start_frame(&format!(r#", "model_resolve":{body}"#));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err(), "{body}");
        }
    }

    #[test]
    fn model_resolve_cannot_share_a_start_with_another_operation() {
        let resolve = r#", "model_resolve":{"role":"generate","identifier":"local"}"#;
        for extra in [
            PROVIDER_REQUEST,
            r#", "apply": {}"#,
            r#", "model_list": {}"#,
            r#", "model_save": {"request":{},"provider":{}}"#,
            r#", "conversation_get": {"caller":"shell","conversation_id":"stored"}"#,
        ] {
            let frame = start_frame(&format!("{resolve}{extra}"));
            assert!(serde_json::from_str::<Start<'_>>(&frame)
                .unwrap()
                .operation()
                .is_err());
        }
        let repeated = start_frame(&format!("{resolve}{resolve}"));
        assert!(serde_json::from_str::<Start<'_>>(&repeated).is_err());
        assert_eq!(
            failure_code(&ModelRegistryRequiresLegacyRead.into()),
            "legacy-read-required"
        );
        assert_eq!(failure_code(&NativeArtifactError::Denied.into()), "denied");
    }

    fn settlement_frame(settlement: &serde_json::Value) -> String {
        start_frame(&format!(r#", "turn_settlement":{settlement}"#))
    }

    fn settlement_body() -> serde_json::Value {
        serde_json::json!({
            "caller": "saved-turn",
            "turn_id": "turn:one-2",
            "input_digest": format!("sha256:{}", "a".repeat(64)),
            "expected_revision": null,
            "result_reference": r#"{"conversation_id":"会話 \"1\"","conversation_revision":7}"#,
        })
    }

    fn cancellation_frame(action: &str) -> String {
        start_frame(&format!(
            r#", "turn_cancellation":{{"turn_id":"turn:one-2","action":"{action}"}}"#
        ))
    }

    fn guidance_stop_frame(body: &str) -> String {
        start_frame(&format!(r#", "guidance_stop":{body}"#))
    }

    #[test]
    fn turn_cancellation_frame_is_private_exact_and_maps_both_actions() {
        for (action, expected_confirm) in [("request", false), ("confirm", true)] {
            let frame = cancellation_frame(action);
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            let NativeRegistryRequest::TurnCancellation { turn_id, confirm } =
                start.operation().unwrap()
            else {
                panic!("expected Turn cancellation");
            };
            assert_eq!(turn_id, "turn:one-2");
            assert_eq!(confirm, expected_confirm);
        }

        let request = RequestStart::Inline(NativeRegistryRequest::TurnCancellation {
            turn_id: "turn:one-2".to_owned(),
            confirm: false,
        });
        assert!(operation_needs_active_host(&request));

        for action in ["REQUEST", "confirm ", "publish", ""] {
            assert!(serde_json::from_str::<Start<'_>>(&cancellation_frame(action)).is_err());
        }
        for body in ["null", "[]", r#"{"turn_id":"turn:one-2"}"#] {
            let frame = start_frame(&format!(r#", "turn_cancellation":{body}"#));
            assert!(serde_json::from_str::<Start<'_>>(&frame).is_err());
        }

        for field in ["profile_id", "caller", "publish"] {
            let mut body = serde_json::json!({
                "turn_id": "turn:one-2",
                "action": "request",
            });
            body[field] = serde_json::json!("unexpected");
            let frame = start_frame(&format!(r#", "turn_cancellation":{body}"#));
            assert!(
                serde_json::from_str::<Start<'_>>(&frame).is_err(),
                "{field}"
            );
        }

        let too_long_id = "a".repeat(257);
        for turn_id in ["", "-turn", "turn/child", "turn猫", too_long_id.as_str()] {
            let body = serde_json::json!({"turn_id": turn_id, "action": "request"});
            let frame = start_frame(&format!(r#", "turn_cancellation":{body}"#));
            assert!(
                serde_json::from_str::<Start<'_>>(&frame).is_err(),
                "{turn_id}"
            );
        }

        for other in [
            PROVIDER_REQUEST,
            r#", "model_list":{}"#,
            r#", "turn_read":{"caller":"saved-turn","turn_id":"turn:one-2"}"#,
        ] {
            let frame = start_frame(&format!(
                r#", "turn_cancellation":{{"turn_id":"turn:one-2","action":"request"}}{other}"#
            ));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            assert!(start.operation().is_err(), "{other}");
        }
        let repeated = start_frame(&format!(
            r#", "turn_cancellation":{{"turn_id":"turn:one-2","action":"request"}}, "turn_cancellation":{{"turn_id":"turn:one-2","action":"confirm"}}"#
        ));
        assert!(serde_json::from_str::<Start<'_>>(&repeated).is_err());
    }

    #[test]
    fn guidance_stop_frame_requires_exact_root_and_expected_child_binding() {
        for (expected_active_turn_id, expected) in [
            (serde_json::Value::Null, None),
            (serde_json::json!("turn:child"), Some("turn:child")),
        ] {
            let body = serde_json::json!({
                "turn_id": "turn:root",
                "expected_active_turn_id": expected_active_turn_id,
            });
            let frame = guidance_stop_frame(&body.to_string());
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            let NativeRegistryRequest::GuidanceStop {
                turn_id,
                expected_active_turn_id,
            } = start.operation().unwrap()
            else {
                panic!("expected guidance stop");
            };
            assert_eq!(turn_id, "turn:root");
            assert_eq!(expected_active_turn_id.as_deref(), expected);
        }

        let request = RequestStart::Inline(NativeRegistryRequest::GuidanceStop {
            turn_id: "turn:root".to_owned(),
            expected_active_turn_id: None,
        });
        assert!(operation_needs_active_host(&request));
        let identity = ExecutionProfileIdentity {
            profile_id: "profile".into(),
            profile_revision: "revision".into(),
            activation_id: "activation".into(),
            plan_digest: "plan".into(),
        };
        let guidance_proof =
            VerifiedRegistryLaunch::test_guidance_stop_proof(identity.clone(), "catalog");
        let cancellation_proof =
            VerifiedRegistryLaunch::test_turn_cancellation_proof(identity, "catalog");
        assert!(request.has_launch_proof(&guidance_proof));
        assert!(!request.has_launch_proof(&cancellation_proof));
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        request
            .reject_missing_launch_proof(&mut server, deadline)
            .unwrap();
        assert_eq!(read_header(&mut client, deadline).unwrap(), (FAILURE, 6));
        assert_eq!(read_input_bytes(&mut client, 6, deadline).unwrap(), b"denied");

        for body in [
            "null",
            "[]",
            r#"{"turn_id":"turn:root"}"#,
            r#"{"turn_id":"turn:root","expected_active_turn_id":"turn:child","profile_id":"profile"}"#,
            r#"{"turn_id":"turn:root","expected_active_turn_id":7}"#,
            r#"{"turn_id":"turn:root","expected_active_turn_id":"turn:child","expected_active_turn_id":null}"#,
        ] {
            assert!(
                serde_json::from_str::<Start<'_>>(&guidance_stop_frame(body)).is_err(),
                "{body}"
            );
        }

        let too_long_id = "a".repeat(257);
        for turn_id in ["", "-root", "turn/root", "turn猫", too_long_id.as_str()] {
            let body = serde_json::json!({
                "turn_id": turn_id,
                "expected_active_turn_id": null,
            });
            assert!(serde_json::from_str::<Start<'_>>(&guidance_stop_frame(&body.to_string()))
                .is_err());
        }
        for expected_active_turn_id in [
            "",
            "-child",
            "turn/child",
            "turn猫",
            too_long_id.as_str(),
        ] {
            let body = serde_json::json!({
                "turn_id": "turn:root",
                "expected_active_turn_id": expected_active_turn_id,
            });
            assert!(serde_json::from_str::<Start<'_>>(&guidance_stop_frame(&body.to_string()))
                .is_err());
        }

        for other in [
            PROVIDER_REQUEST,
            r#", "turn_cancellation":{"turn_id":"turn:root","action":"request"}"#,
            r#", "turn_read":{"caller":"saved-turn","turn_id":"turn:root"}"#,
        ] {
            let frame = start_frame(&format!(
                r#", "guidance_stop":{{"turn_id":"turn:root","expected_active_turn_id":null}}{other}"#
            ));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            assert!(start.operation().is_err(), "{other}");
        }
        let repeated = start_frame(
            r#", "guidance_stop":{"turn_id":"turn:root","expected_active_turn_id":null}, "guidance_stop":{"turn_id":"turn:root","expected_active_turn_id":"turn:child"}"#,
        );
        assert!(serde_json::from_str::<Start<'_>>(&repeated).is_err());
    }

    #[test]
    fn guidance_stop_reply_requires_live_noop_or_published_exact_summary() {
        use LegacySavedTurnSettlementError as Error;

        let role = ReplyRole::GuidanceStop;
        let live = WireAuthority::Live;
        let publication = WireAuthority::PublicationPermitted;
        assert!(matches!(
            role.effect_check(),
            Some(AuthorityCheck::Publication)
        ));
        assert!(role.permits_publication());
        assert!(role.reports_uncertain_publication());
        assert_eq!(
            role.result_limit(live),
            (GUIDANCE_STOP_RESULT_LIMIT, "limit-exceeded")
        );
        assert_eq!(
            role.result_limit(publication),
            (GUIDANCE_STOP_RESULT_LIMIT, "publication-unconfirmed")
        );

        assert_eq!(role.validate_result(live, b"null"), Ok(()));
        assert_eq!(role.validate_result(live, b" null \n"), Ok(()));
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, b"null"),
            Err("unavailable")
        );
        assert_eq!(
            role.validate_result(publication, b"null"),
            Err("publication-unconfirmed")
        );

        for reply in [
            br#"{"active_turn_id":"turn:child","cancelled_guidance":2}"#.as_slice(),
            br#"{"active_turn_id":null,"cancelled_guidance":0}"#,
            br#"{"active_turn_id":"turn:child","cancelled_guidance":18446744073709551615}"#,
        ] {
            assert_eq!(role.validate_result(publication, reply), Ok(()));
        }
        assert_eq!(
            role.validate_result(
                live,
                br#"{"active_turn_id":"turn:child","cancelled_guidance":2}"#,
            ),
            Err("internal")
        );

        for reply in [
            br#"{"active_turn_id":"turn/child","cancelled_guidance":2}"#.as_slice(),
            br#"{"active_turn_id":"turn:child"}"#,
            br#"{"active_turn_id":"turn:child","cancelled_guidance":2,"extra":true}"#,
            br#"{"active_turn_id":"turn:child","active_turn_id":null,"cancelled_guidance":2}"#,
            br#"{"active_turn_id":null,"cancelled_guidance":2.0}"#,
            br#"{"active_turn_id":null,"cancelled_guidance":-1}"#,
            br#"{"active_turn_id":null,"cancelled_guidance":"2"}"#,
            b"{",
            b"[]",
            b"\xff",
        ] {
            assert_eq!(
                role.validate_result(publication, reply),
                Err("publication-unconfirmed"),
                "{}",
                String::from_utf8_lossy(reply)
            );
        }
        let oversized = format!(
            "{{\"active_turn_id\":null,\"cancelled_guidance\":0,\"x\":\"{}\"}}",
            "x".repeat(GUIDANCE_STOP_RESULT_LIMIT)
        );
        assert_eq!(
            role.validate_result(publication, oversized.as_bytes()),
            Err("publication-unconfirmed")
        );
        assert_eq!(
            role.validate_result(live, oversized.as_bytes()),
            Err("limit-exceeded")
        );

        let codec = Error::RequiresLegacyCodec.into();
        assert_eq!(role.failure_code(live, &codec), "legacy-read-required");
        assert_eq!(
            role.failure_code(WireAuthority::AwaitingLive, &codec),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(publication, &codec),
            "publication-unconfirmed"
        );
        let conflict = Error::Conflict.into();
        assert_eq!(role.failure_code(live, &conflict), "conflict");
        assert_eq!(
            role.failure_code(publication, &conflict),
            "publication-unconfirmed"
        );
        let unconfirmed = Error::CommitUnconfirmed.into();
        assert_eq!(
            role.failure_code(live, &unconfirmed),
            "publication-unconfirmed"
        );
    }

    #[test]
    fn turn_cancellation_reply_is_raw_row_and_publication_fail_closed() {
        use LegacySavedTurnSettlementError as Error;

        let role = ReplyRole::TurnCancellation;
        let live = WireAuthority::Live;
        let publication = WireAuthority::PublicationPermitted;
        assert!(role.permits_publication());
        assert!(role.reports_uncertain_publication());
        let row = br#" {"id":"turn:one-2","revision":9007199254740993} "#;
        assert_eq!(role.validate_result(live, row), Ok(()));
        assert_eq!(role.validate_result(publication, row), Ok(()));
        assert_eq!(
            role.validate_result(WireAuthority::AwaitingLive, row),
            Err("unavailable")
        );
        for malformed in [b"null".as_slice(), b"[]", b"{", b"\xff"] {
            assert_eq!(role.validate_result(live, malformed), Err("internal"));
            assert_eq!(
                role.validate_result(publication, malformed),
                Err("publication-unconfirmed")
            );
        }
        let oversized = format!(r#"{{"id":"{}"}}"#, "x".repeat(TURN_SETTLEMENT_RESULT_LIMIT));
        assert_eq!(
            role.validate_result(live, oversized.as_bytes()),
            Err("limit-exceeded")
        );
        assert_eq!(
            role.validate_result(publication, oversized.as_bytes()),
            Err("publication-unconfirmed")
        );

        let codec = Error::RequiresLegacyCodec.into();
        assert_eq!(role.failure_code(live, &codec), "legacy-read-required");
        assert_eq!(role.failure_code(publication, &codec), "unavailable");
        for (error, code) in [
            (Error::Conflict, "conflict"),
            (Error::InvalidRequest, "invalid"),
            (Error::InvalidRecord, "invalid"),
            (Error::InvalidReference, "invalid"),
            (Error::NotFound, "not-found"),
            (Error::Capacity, "limit-exceeded"),
            (Error::Revoked, "cancelled"),
            (Error::Storage, "internal"),
            (Error::CommitUnconfirmed, "publication-unconfirmed"),
        ] {
            let error = error.into();
            assert_eq!(role.failure_code(live, &error), code);
            assert_eq!(role.failure_code(publication, &error), code);
        }
        assert_eq!(
            role.failure_code(publication, &anyhow!("unknown post-publish failure")),
            "publication-unconfirmed"
        );
    }

    #[test]
    fn turn_settlement_preserves_reference_bytes_and_requires_explicit_revision() {
        let maximal_id = format!("a._:-{}", "0".repeat(251));
        let maximal_reference = format!(
            r#"{{"value":"{}"}}"#,
            "x".repeat(TURN_SETTLEMENT_REFERENCE_LIMIT - r#"{"value":""}"#.len()),
        );
        for (role, expected, revision, id, reference) in [
            (
                "saved-turn",
                SettlementCaller::SavedTurn,
                None,
                "turn:one-2",
                r#"{"conversation_id":"会話 \"1\"","conversation_revision":7}"#,
            ),
            (
                "saved-reconcile",
                SettlementCaller::SavedReconcile,
                Some(u64::MAX),
                maximal_id.as_str(),
                maximal_reference.as_str(),
            ),
            (
                "side-chat-turn",
                SettlementCaller::SideChatTurn,
                None,
                "turn:one-2",
                r#"{"conversation_id":"会話 \"1\"","conversation_revision":7}"#,
            ),
            (
                "side-chat-reconcile",
                SettlementCaller::SideChatReconcile,
                Some(7),
                maximal_id.as_str(),
                maximal_reference.as_str(),
            ),
        ] {
            let mut body = settlement_body();
            body["caller"] = role.into();
            body["expected_revision"] = serde_json::json!(revision);
            body["turn_id"] = id.into();
            body["result_reference"] = reference.into();
            let frame = settlement_frame(&body);
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            let NativeRegistryRequest::TurnSettlement {
                caller,
                turn_id,
                input_digest,
                expected_revision,
                result_reference,
            } = start.operation().unwrap()
            else {
                panic!("expected Turn settlement");
            };
            assert!(caller == expected);
            assert_eq!(turn_id, id);
            assert_eq!(input_digest, body["input_digest"].as_str().unwrap());
            assert_eq!(expected_revision, revision);
            assert_eq!(result_reference, reference);
        }

        for role in ["saved-reconcile", "side-chat-reconcile"] {
            let mut body = settlement_body();
            body["caller"] = role.into();
            let frame = settlement_frame(&body);
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            assert!(start.operation().is_err(), "{role}");
            body["expected_revision"] = 0.into();
            assert!(serde_json::from_str::<Start<'_>>(&settlement_frame(&body)).is_err());
            body.as_object_mut().unwrap().remove("expected_revision");
            assert!(serde_json::from_str::<Start<'_>>(&settlement_frame(&body)).is_err());
        }
    }

    #[test]
    fn turn_read_start_accepts_only_a_saved_caller_and_trim_stable_id() {
        let id = "猫".repeat(TURN_READ_ID_MAX_CHARS);
        let operation = |caller: &str, turn_id: &str| {
            let request = serde_json::json!({"caller": caller, "turn_id": turn_id});
            format!(r#", "turn_read":{request}"#)
        };
        for (caller, expected) in [
            ("saved-turn", OriginalSavedReceiptRole::SavedTurn),
            ("saved-reconcile", OriginalSavedReceiptRole::SavedReconcile),
            ("side-chat-turn", OriginalSavedReceiptRole::SideChatTurn),
            (
                "side-chat-reconcile",
                OriginalSavedReceiptRole::SideChatReconcile,
            ),
        ] {
            let frame = start_frame(&operation(caller, &id));
            let start = parse_start(START, frame.as_bytes()).unwrap();
            let NativeRegistryRequest::TurnRead { caller, turn_id } = start.operation().unwrap()
            else {
                panic!("expected Turn read operation");
            };
            assert_eq!(caller, expected);
            assert_eq!(turn_id, id);
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
        }
        for operation in [
            operation("saved-turn", ""),
            operation("saved-turn", "猫  "),
            operation("saved-turn", "\u{001c}猫"),
            operation("saved-turn", &format!("{id}猫")),
            operation("shell", "猫"),
            operation("side-chat", "猫"),
            operation("side-chat-turn ", "猫"),
            r#", "turn_read":null"#.to_owned(),
            r#", "turn_read":["saved-turn","猫"]"#.to_owned(),
            r#", "turn_read":{"caller":"saved-turn"}"#.to_owned(),
            r#", "turn_read":{"caller":"saved-turn","turn_id":1}"#.to_owned(),
            r#", "turn_read":{"caller":"saved-turn","turn_id":"猫","publish":false}"#.to_owned(),
            r#", "turn_read":{"caller":"saved-turn","turn_id":"猫","turn_id":"turn"}"#.to_owned(),
        ] {
            assert!(parse_start(START, start_frame(&operation).as_bytes()).is_err());
        }
        let read = operation("saved-turn", "turn");
        for other in [PROVIDER_REQUEST, r#", "apply":{}"#, r#", "model_list":{}"#] {
            let frame = start_frame(&format!("{read}{other}"));
            let start = parse_start(START, frame.as_bytes()).unwrap();
            assert!(start.operation().is_err());
        }
    }

    #[test]
    fn owner_read_replies_require_live_and_only_explicit_legacy_errors_can_fallback() {
        use LegacySavedTurnSettlementError as Error;
        let role = ReplyRole::TurnRead;
        assert!(!role.permits_publication());
        let codec = Error::RequiresLegacyCodec.into();
        for authority in [
            WireAuthority::AwaitingLive,
            WireAuthority::PublicationPermitted,
        ] {
            assert_eq!(role.failure_code(authority, &codec), "unavailable");
            assert_eq!(role.validate_result(authority, b"null"), Err("unavailable"));
        }
        let live = WireAuthority::Live;
        assert_eq!(role.failure_code(live, &codec), "legacy-read-required");
        assert_eq!(
            role.failure_code(live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable"
        );
        assert_eq!(role.result_limit(live), (1024 * 1024, "limit-exceeded"));
        for (error, code) in [
            (Error::InvalidRequest, "invalid"),
            (Error::InvalidRecord, "invalid"),
            (Error::Capacity, "limit-exceeded"),
            (Error::Revoked, "cancelled"),
            (Error::Storage, "internal"),
        ] {
            assert_eq!(role.failure_code(live, &error.into()), code);
        }
        assert!(role.validate_result(live, br#"{"id":"turn"}"#).is_ok());
        assert!(role.validate_result(live, b"null").is_ok());
        for output in ["[]", "false", "1", "\"null\"", "{", "{} null"] {
            assert_eq!(
                role.validate_result(live, output.as_bytes()),
                Err("internal")
            );
        }
        assert_eq!(
            role.validate_result(live, b"{\"id\":\"\xff\"}"),
            Err("internal")
        );
        let oversized = format!("{{\"padding\":\"{}\"}}", "a".repeat(TURN_READ_REPLY_LIMIT));
        assert_eq!(
            role.validate_result(live, oversized.as_bytes()),
            Err("limit-exceeded")
        );

        let provider_snapshot = ReplyRole::ProviderSnapshot;
        assert!(provider_snapshot.effect_check().is_none());
        let codec = ProviderSnapshotRequiresLegacyRead.into();
        assert_eq!(
            provider_snapshot.failure_code(WireAuthority::AwaitingLive, &codec),
            "unavailable"
        );
        assert_eq!(
            provider_snapshot.failure_code(WireAuthority::Live, &codec),
            "legacy-read-required"
        );
        assert_eq!(
            provider_snapshot.failure_code(WireAuthority::PublicationPermitted, &codec),
            "unavailable"
        );
        for (error, code) in [
            (NativeArtifactError::Integrity, "unavailable"),
            (NativeArtifactError::Denied, "denied"),
            (NativeDataIoError::Cancelled.into(), "cancelled"),
        ] {
            assert_eq!(
                provider_snapshot.failure_code(WireAuthority::Live, &error.into()),
                code
            );
        }
        let owner_result = br#"{"providers":[{"number": NaN, "precise": 9007199254740993}]}"#;
        assert_eq!(
            provider_snapshot.validate_result(WireAuthority::Live, owner_result),
            Ok(())
        );
        assert_eq!(
            provider_snapshot.validate_result(WireAuthority::AwaitingLive, owner_result),
            Err("unavailable")
        );
        assert_eq!(
            provider_snapshot.validate_result(WireAuthority::Live, b"[]"),
            Err("internal")
        );
        assert_eq!(
            provider_snapshot.result_limit(WireAuthority::Live),
            (PROVIDER_SNAPSHOT_REPLY_LIMIT, "legacy-read-required")
        );
    }

    fn turn_start_body() -> serde_json::Value {
        serde_json::json!({
            "action": "begin",
            "turn_id": "turn:one-2",
            "conversation_id": "conversation.1",
            "conversation_revision": MAX_SAFE_JSON_REVISION,
            "input_digest": format!("sha256:{}", "a".repeat(64)),
            "source_digest": format!("sha256:{}", "b".repeat(64)),
        })
    }

    #[test]
    fn turn_start_requires_one_named_inline_operation() {
        let mut body = turn_start_body();
        let max_id = format!("A._:-{}", "0".repeat(251));
        body["turn_id"] = max_id.as_str().into();
        for (action, expected, revision) in [
            ("begin", SavedTurnStartAction::Begin, 1),
            ("claim", SavedTurnStartAction::Claim, MAX_SAFE_JSON_REVISION),
        ] {
            body["action"] = action.into();
            body["conversation_revision"] = revision.into();
            let operation = format!(r#", "turn_start":{body}"#);
            let frame = start_frame(&operation);
            let start = parse_start(START, frame.as_bytes()).unwrap();
            let NativeRegistryRequest::TurnStart {
                caller,
                action,
                turn_id,
                conversation_id,
                conversation_revision,
                input_digest,
                source_digest,
                calendar_source_key,
            } = start.operation().unwrap()
            else {
                panic!("expected Turn start operation");
            };
            assert_eq!(caller, SavedTurnStartCaller::SavedTurn);
            assert_eq!(action, expected);
            assert_eq!(turn_id, max_id);
            assert_eq!(conversation_id, "conversation.1");
            assert_eq!(conversation_revision, revision);
            assert_eq!(input_digest, body["input_digest"].as_str().unwrap());
            assert_eq!(source_digest, body["source_digest"].as_str().unwrap());
            assert_eq!(calendar_source_key, None);
            assert!(parse_start(START_APPEND, frame.as_bytes()).is_err());
            for other in [PROVIDER_REQUEST, r#", "apply":{}"#, r#", "model_list":{}"#] {
                let frame = start_frame(&format!("{operation}{other}"));
                assert!(parse_start(START, frame.as_bytes())
                    .unwrap()
                    .operation()
                    .is_err());
            }
            let duplicate = start_frame(&format!("{operation}{operation}"));
            assert!(parse_start(START, duplicate.as_bytes()).is_err());
        }
    }

    #[test]
    fn turn_start_accepts_exact_explicit_callers() {
        let body = turn_start_body().to_string();
        let message = |caller_field: &str| {
            start_frame(&format!(
                r#", "turn_start":{{{caller_field},{}"#,
                &body[1..]
            ))
        };
        for (field, expected) in [
            (r#""caller":"saved-turn""#, SavedTurnStartCaller::SavedTurn),
            (r#""caller":"side-chat""#, SavedTurnStartCaller::SideChat),
            (r#""caller":"calendar""#, SavedTurnStartCaller::Calendar),
            (
                r#""caller":"calendar-manual""#,
                SavedTurnStartCaller::CalendarManual,
            ),
            (
                r#""caller":"calendar-status""#,
                SavedTurnStartCaller::CalendarStatus,
            ),
        ] {
            let frame = message(field);
            let start = parse_start(START, frame.as_bytes()).unwrap();
            let NativeRegistryRequest::TurnStart { caller, .. } = start.operation().unwrap() else {
                panic!("expected Turn start operation");
            };
            assert_eq!(caller, expected);
        }
        for caller in ["calendar", "calendar-manual", "calendar-status"] {
            let mut keyed_body = serde_json::json!({
                "caller": caller,
                "action": "begin",
                "turn_id": "turn:one-2",
                "conversation_id": "conversation.1",
                "conversation_revision": 1,
                "input_digest": format!("sha256:{}", "a".repeat(64)),
                "source_digest": format!("sha256:{}", "b".repeat(64)),
                "calendar_source_key": "job/path:part_1-2",
            });
            let frame = start_frame(&format!(r#", "turn_start":{keyed_body}"#));
            let NativeRegistryRequest::TurnStart {
                calendar_source_key,
                ..
            } = parse_start(START, frame.as_bytes())
                .unwrap()
                .operation()
                .unwrap()
            else {
                panic!("expected keyed Calendar Turn start operation");
            };
            assert_eq!(calendar_source_key.as_deref(), Some("job/path:part_1-2"));
            keyed_body["caller"] = "saved-turn".into();
            let frame = start_frame(&format!(r#", "turn_start":{keyed_body}"#));
            assert!(parse_start(START, frame.as_bytes())
                .unwrap()
                .operation()
                .is_err());
        }
        for field in [
            r#""caller":"side_chat""#,
            r#""caller":"saved-reconcile""#,
            r#""caller":"calendar_manual""#,
            r#""caller":"calendar_status""#,
            r#""caller":"calendar-manual-status""#,
            r#""caller":"Calendar""#,
            r#""caller":null"#,
            r#""caller":"side-chat","caller":"saved-turn""#,
            r#""Caller":"side-chat""#,
        ] {
            assert!(
                parse_start(START, message(field).as_bytes()).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn turn_start_rejects_invalid_fields_and_duplicate_names() {
        use serde_json::json;

        for (key, value) in [
            ("action", json!("saved-turn")),
            ("action", json!({"begin": null})),
            ("turn_id", json!("-turn")),
            ("turn_id", json!("turn/path")),
            ("conversation_id", json!("")),
            ("conversation_id", json!("猫")),
            ("conversation_id", json!("x".repeat(257))),
            ("conversation_revision", json!(0)),
            ("conversation_revision", json!(MAX_SAFE_JSON_REVISION + 1)),
            ("conversation_revision", json!(-1)),
            ("conversation_revision", json!(true)),
            ("conversation_revision", json!(1.0)),
            ("conversation_revision", json!("1")),
            ("input_digest", json!(format!("sha256:{}", "A".repeat(64)))),
            ("source_digest", json!("sha256:abcd")),
            ("source_digest", json!(null)),
            ("calendar_source_key", json!(1)),
            ("calendar_source_key", json!(null)),
            ("calendar_source_key", json!("")),
            ("calendar_source_key", json!("/job")),
            ("calendar_source_key", json!("job\\bad")),
            ("calendar_source_key", json!("job key")),
            ("calendar_source_key", json!("x".repeat(257))),
            ("publish", json!(true)),
        ] {
            let mut body = turn_start_body();
            body[key] = value;
            let frame = start_frame(&format!(r#", "turn_start":{body}"#));
            let rejected = match parse_start(START, frame.as_bytes()) {
                Err(_) => true,
                Ok(start) => start.operation().is_err(),
            };
            assert!(rejected, "{key}");
        }

        let mut body = turn_start_body();
        body["caller"] = "calendar".into();
        body["calendar_source_key"] = "job/path".into();
        let frame = start_frame(&format!(r#", "turn_start":{body}"#));
        assert!(parse_start(START, frame.as_bytes())
            .unwrap()
            .operation()
            .is_ok());
        body["calendar_source_key"] = "x".repeat(257).into();
        let frame = start_frame(&format!(r#", "turn_start":{body}"#));
        assert!(parse_start(START, frame.as_bytes())
            .unwrap()
            .operation()
            .is_err());

        let original = turn_start_body();
        for field in original.as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(field);
            let frame = start_frame(&format!(r#", "turn_start":{missing}"#));
            assert!(parse_start(START, frame.as_bytes()).is_err(), "{field}");
        }
        let compact = original.to_string();
        let duplicate = format!(r#"{{"action":"begin",{}"#, &compact[1..]);
        for body in ["null", "[]", &duplicate] {
            let frame = start_frame(&format!(r#", "turn_start":{body}"#));
            assert!(parse_start(START, frame.as_bytes()).is_err());
        }
    }

    #[test]
    fn turn_start_validates_the_raw_reply_and_claim_phase() {
        let begin = ReplyRole::TurnStart(SavedTurnStartAction::Begin);
        let claim = ReplyRole::TurnStart(SavedTurnStartAction::Claim);
        let live = WireAuthority::Live;
        let permitted = WireAuthority::PublicationPermitted;
        let unchanged = br#"{"claimed":false,"turn": { "revision":9007199254740993 }}"#;
        let claimed = br#"{"claimed":true,"turn":{"status":"running"}}"#;
        assert!(begin.permits_publication());
        assert!(claim.permits_publication());
        assert!(begin.validate_result(live, unchanged).is_ok());
        assert!(begin.validate_result(permitted, unchanged).is_ok());
        assert!(claim.validate_result(live, unchanged).is_ok());
        assert!(claim.validate_result(permitted, claimed).is_ok());
        assert_eq!(
            begin.validate_result(WireAuthority::AwaitingLive, unchanged),
            Err("unavailable")
        );
        assert_eq!(claim.validate_result(live, claimed), Err("internal"));
        assert_eq!(begin.validate_result(live, claimed), Err("internal"));
        assert_eq!(
            begin.validate_result(permitted, claimed),
            Err("unavailable")
        );
        assert_eq!(
            claim.validate_result(permitted, unchanged),
            Err("unavailable")
        );
        for malformed in [
            r#"[false,{}]"#,
            r#"{"claimed":false,"turn":null}"#,
            r#"{"claimed":false,"turn":[]}"#,
            r#"{"claimed":0,"turn":{}}"#,
            r#"{"claimed":false}"#,
            r#"{"claimed":false,"claimed":false,"turn":{}}"#,
            r#"{"claimed":false,"turn":{},"turn":{}}"#,
            r#"{"claimed":false,"turn":{},"publish":false}"#,
            r#"{"claimed":false,"turn":{}} null"#,
        ] {
            assert_eq!(
                claim.validate_result(live, malformed.as_bytes()),
                Err("internal")
            );
        }
        let parsed: TurnStartReply<'_> = serde_json::from_slice(unchanged).unwrap();
        assert_eq!(parsed.turn.get(), r#"{ "revision":9007199254740993 }"#);
        let row = format!(r#"{{"id":"{}"}}"#, "a".repeat(TURN_READ_REPLY_LIMIT - 8));
        assert_eq!(row.len(), TURN_READ_REPLY_LIMIT + 1);
        let wrapped = format!(r#"{{"claimed":false,"turn":{row}}}"#);
        assert!(wrapped.len() <= TURN_START_REPLY_LIMIT);
        assert_eq!(
            begin.validate_result(live, wrapped.as_bytes()),
            Err("limit-exceeded")
        );
        assert_eq!(
            begin.validate_result(permitted, wrapped.as_bytes()),
            Err("unavailable")
        );
    }

    #[test]
    fn turn_start_fallback_requires_live_and_the_specific_codec_error() {
        use LegacySavedTurnSettlementError as Error;

        for action in [SavedTurnStartAction::Begin, SavedTurnStartAction::Claim] {
            let role = ReplyRole::TurnStart(action);
            let codec = TurnStartRequiresLegacyCodec.into();
            let live = WireAuthority::Live;
            assert_eq!(role.failure_code(live, &codec), "legacy-read-required");
            for authority in [
                WireAuthority::AwaitingLive,
                WireAuthority::PublicationPermitted,
            ] {
                assert_eq!(role.failure_code(authority, &codec), "unavailable");
            }
            for other_legacy in [
                TurnSettlementRequiresLegacyCodec.into(),
                Error::RequiresLegacyCodec.into(),
            ] {
                assert_eq!(role.failure_code(live, &other_legacy), "unavailable");
            }
            for (error, code) in [
                (Error::InvalidRequest, "invalid"),
                (Error::InvalidRecord, "invalid"),
                (Error::NotFound, "not-found"),
                (Error::Conflict, "conflict"),
                (Error::Capacity, "limit-exceeded"),
                (Error::Revoked, "cancelled"),
                (Error::Storage, "internal"),
            ] {
                let error = error.into();
                assert_eq!(role.failure_code(live, &error), code);
                assert_eq!(
                    role.failure_code(WireAuthority::PublicationPermitted, &error),
                    "unavailable"
                );
            }
        }
    }

    #[test]
    fn turn_settlement_rejects_invalid_envelopes_and_other_operations() {
        let invalid_fields = [
            ("caller", serde_json::json!("shell")),
            ("caller", serde_json::json!("side-chat")),
            ("caller", serde_json::json!("side_chat_turn")),
            ("caller", serde_json::json!("side-chat-reconcile ")),
            ("caller", serde_json::Value::Null),
            ("turn_id", serde_json::json!("")),
            ("turn_id", serde_json::json!("-turn")),
            ("turn_id", serde_json::json!("turn/child")),
            ("turn_id", serde_json::json!("turn猫")),
            ("turn_id", serde_json::json!("a".repeat(257))),
            ("input_digest", serde_json::json!("sha256:abcd")),
            (
                "input_digest",
                serde_json::json!(format!("sha256:{}", "A".repeat(64))),
            ),
            ("expected_revision", serde_json::json!(0)),
            ("expected_revision", serde_json::json!(-1)),
            ("expected_revision", serde_json::json!(1.0)),
            ("expected_revision", serde_json::json!(true)),
            ("expected_revision", serde_json::json!("1")),
            ("result_reference", serde_json::json!({"value": 1})),
            ("result_reference", serde_json::json!("[]")),
            ("result_reference", serde_json::json!(r#"{"value": }"#)),
            ("result_reference", serde_json::json!(r#"{"value": 1}"#)),
            ("result_reference", serde_json::json!("{}\n")),
            (
                "result_reference",
                serde_json::json!(format!(r#"{{"value":"{}"}}"#, "猫".repeat(700))),
            ),
            ("publish", serde_json::json!(true)),
        ];
        for (field, value) in invalid_fields {
            let mut body = settlement_body();
            body[field] = value;
            assert!(
                serde_json::from_str::<Start<'_>>(&settlement_frame(&body)).is_err(),
                "{field}"
            );
        }
        for body in [serde_json::Value::Null, serde_json::json!([])] {
            assert!(serde_json::from_str::<Start<'_>>(&settlement_frame(&body)).is_err());
        }
        let mut body = settlement_body();
        body.as_object_mut().unwrap().remove("caller");
        assert!(serde_json::from_str::<Start<'_>>(&settlement_frame(&body)).is_err());
        let body = settlement_body().to_string();
        let settlement = format!(r#", "turn_settlement":{body}"#);
        for other in [
            PROVIDER_REQUEST,
            r#", "apply": {}"#,
            r#", "model_list": {}"#,
            r#", "model_save": {"request":{},"provider":{}}"#,
            r#", "conversation_get": {"caller":"shell","conversation_id":"stored"}"#,
            r#", "conversation_receipt": {"caller":"saved-turn","turn_id":"turn"}"#,
            r#", "model_resolve": {"role":"generate","identifier":"local"}"#,
        ] {
            let frame = start_frame(&format!("{settlement}{other}"));
            let start: Start<'_> = serde_json::from_str(&frame).unwrap();
            assert!(start.operation().is_err(), "{other}");
        }
        let frame = start_frame(&format!("{settlement}{settlement}"));
        assert!(serde_json::from_str::<Start<'_>>(&frame).is_err());
        let duplicate_caller = format!(r#"{{"caller":"saved-turn",{}"#, &body[1..]);
        let frame = start_frame(&format!(r#", "turn_settlement":{duplicate_caller}"#));
        assert!(serde_json::from_str::<Start<'_>>(&frame).is_err());
    }

    #[test]
    fn settlement_fallback_requires_live_and_cannot_follow_publication() {
        let role = ReplyRole::TurnSettlement;
        assert!(role.permits_publication());
        assert!(ReplyRole::ModelSave.permits_publication());
        for readonly in [
            ReplyRole::Provider,
            ReplyRole::ModelList,
            ReplyRole::ConversationRead,
            ReplyRole::ModelResolve,
        ] {
            assert!(!readonly.permits_publication());
        }
        let codec = TurnSettlementRequiresLegacyCodec.into();
        assert_eq!(
            role.failure_code(WireAuthority::AwaitingLive, &codec),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(WireAuthority::Live, &codec),
            "legacy-read-required"
        );
        assert_eq!(
            role.failure_code(WireAuthority::PublicationPermitted, &codec),
            "unavailable"
        );
        assert_eq!(
            role.failure_code(WireAuthority::Live, &ModelRegistryRequiresLegacyRead.into()),
            "unavailable",
        );
        let conflict = LegacySavedTurnSettlementError::Conflict.into();
        assert_eq!(
            role.failure_code(WireAuthority::Live, &conflict),
            "conflict"
        );
        assert_eq!(
            role.failure_code(WireAuthority::PublicationPermitted, &conflict),
            "unavailable"
        );
        assert_eq!(
            role.result_limit(WireAuthority::Live),
            (1024 * 1024, "limit-exceeded")
        );
        assert_eq!(
            role.result_limit(WireAuthority::PublicationPermitted),
            (1024 * 1024, "unavailable")
        );
    }

    #[test]
    fn publication_requires_live_and_uses_one_permit() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut wire = Wire::new(server);
        assert!(wire
            .exchange_authority(AuthorityCheck::Publication, deadline)
            .is_err());
        let peer = thread::spawn(move || {
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (PUBLISH_CHECK, 0)
            );
            send_frame(&mut client, PUBLISH_PERMIT, &[], deadline).unwrap();
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            client
        });
        wire.exchange_authority(AuthorityCheck::Live, deadline)
            .unwrap();
        wire.exchange_authority(AuthorityCheck::Publication, deadline)
            .unwrap();
        wire.exchange_authority(AuthorityCheck::Live, deadline)
            .unwrap();
        let _peer = peer.join().unwrap();
        assert!(wire
            .exchange_authority(AuthorityCheck::Publication, deadline)
            .is_err());
    }

    #[test]
    fn publication_cannot_be_authorized_by_a_live_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut wire = Wire::new(server);
        let peer = thread::spawn(move || {
            assert_eq!(read_header(&mut client, deadline).unwrap(), (CHECK, 0));
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            assert_eq!(
                read_header(&mut client, deadline).unwrap(),
                (PUBLISH_CHECK, 0),
            );
            send_frame(&mut client, LIVE, &[], deadline).unwrap();
            client
        });
        wire.exchange_authority(AuthorityCheck::Live, deadline)
            .unwrap();
        assert!(wire
            .exchange_authority(AuthorityCheck::Publication, deadline)
            .is_err());
        assert!(wire.authority == WireAuthority::Live);
        peer.join().unwrap();
    }

    #[test]
    fn idle_connection_distinguishes_explicit_cancel_and_disconnect() {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut wire = Wire::new(receiver);
        wire.check_idle(deadline).unwrap();
        send_frame(&mut sender, CANCEL, &[], deadline).unwrap();
        assert!(wire.check_idle(deadline).is_err());
        assert!(matches!(wire.stop, Some(Stop::Cancelled)));
        let (sender, stream) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut wire = Wire::new(stream);
        drop(sender);
        assert!(wire.check_idle(deadline).is_err());
        assert!(matches!(wire.stop, Some(Stop::Broken)));
    }

    #[test]
    fn incomplete_frame_cannot_extend_its_absolute_deadline() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        sender.write_all(&[CHECK, 0, 0]).unwrap();
        let error =
            read_header(&mut receiver, Instant::now() + Duration::from_millis(10)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn host_deadline_must_be_future_and_bounded() {
        let uptime = uptime_ns().unwrap();
        assert!(host_deadline(uptime).is_err());
        assert!(host_deadline(u64::MAX).is_err());
        let anchor = Instant::now();
        let accepted = host_deadline(uptime + 30_000_000_000).unwrap();
        assert!(accepted > anchor);
        assert!(accepted <= Instant::now() + Duration::from_secs(30));
    }
}

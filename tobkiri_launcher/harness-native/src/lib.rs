//! Harness nativeKit DATA adapters. No native Python runtime or effect authority.
//!
//! These inactive adapters do not replace the existing Launcher flow. The
//! complete original Setup, native inspection, approval and conversation paths
//! must pass parity before the product default changes.

mod bootstrap_metadata;
mod bootstrap_review;
mod bootstrap_runtime;
pub use bootstrap_review::{
    BootstrapCatalogSource, BootstrapReviewCleanupFailure, BootstrapReviewFailure,
    BootstrapReviewOptions, BootstrapReviewOwner, BootstrapReviewReachpoint, ExistingSetupState,
};
mod exception_graph;
mod init_diagnostic;
mod init_trace;
mod original_authority;
mod original_registry_layout;
pub use original_registry_layout::OriginalProfileRegistry;
#[cfg(unix)]
mod original_local_chat;
#[cfg(all(test, unix))]
mod original_file_list_oracle_tests;
#[cfg(all(test, unix))]
mod original_file_search_oracle_tests;
#[cfg(unix)]
mod original_file_path_policy;
#[cfg(unix)]
mod original_file_search_pattern;
#[cfg(unix)]
mod original_workspace_file;
#[cfg(unix)]
mod original_media_file_read;
#[cfg(unix)]
pub use original_workspace_file::OriginalFileReadFailure;
#[cfg(unix)]
mod original_file_list;
#[cfg(unix)]
pub use original_file_list::{
    OriginalFileSearchFailure, list_original_workspace_files, search_original_workspace_files,
};
#[cfg(unix)]
pub use original_media_file_read::{OriginalMediaFileRead, OriginalMediaFileStat};
#[cfg(unix)]
mod original_media_workspace;
#[cfg(unix)]
pub use original_media_workspace::{
    OriginalMediaWorkspaceBinding, OriginalSelectedWorkspaceBinding,
    list_original_selected_workspace_files, read_original_media_workspace_file,
    read_original_selected_workspace_file, search_original_selected_workspace_files,
    stat_original_media_workspace_file, verify_original_media_workspace,
};
#[cfg(unix)]
mod original_provider_prepare_selection;
#[cfg(unix)]
mod original_frontend_settings;
#[cfg(unix)]
mod original_ui_model_state;
#[cfg(unix)]
pub use original_ui_model_state::{
    OriginalUiModelStateCaller, OriginalUiModelStateCorrupt, OriginalUiModelStatePreparedWrite,
    OriginalUiModelStateRecoveryRejection, OriginalUiModelStateRejected,
    OriginalUiModelStateRequest, OriginalUiModelStateRequiresLegacy, OriginalUiModelStateWriteLock,
    lock_original_ui_model_state_write, prepare_original_ui_model_state_write,
    read_original_ui_model_state,
};
#[cfg(unix)]
mod original_ui_preferences;
#[cfg(unix)]
pub use original_ui_preferences::{
    OriginalUiPreferencesPreparedWrite, OriginalUiPreferencesRejected, OriginalUiPreferencesRequest,
    prepare_original_ui_preferences_write,
};
#[cfg(unix)]
mod original_ui_settings_view;
#[cfg(unix)]
pub use original_ui_settings_view::{
    OriginalUiSettingsViewError, OriginalUiSettingsViewRole, read_original_ui_settings_view,
};
#[cfg(unix)]
mod original_reviewer_configuration;
#[cfg(unix)]
pub use original_reviewer_configuration::{
    OriginalReviewerConfigurationError, OriginalReviewerConfigurationGuard,
};
#[cfg(unix)]
mod original_saved_orchestration;
#[cfg(unix)]
pub use original_local_chat::{
    LegacyLocalChatSelection, LegacyLocalChatSourceError, OriginalLocalChatCheck,
    OriginalLocalChatError, OriginalLocalChatPolicy, OriginalLocalChatPolicyError,
    OriginalLocalChatRequest, compile_original_local_chat, observe_original_local_chat_policy,
    post_original_local_chat, project_original_local_chat,
};
#[cfg(unix)]
pub use original_saved_orchestration::{
    SavedOrchestrationStepError, invoke_original_media_inspect_port,
    invoke_original_saved_calculator_validation_port, invoke_original_saved_orchestration_port,
};
#[cfg(unix)]
mod original_saved_turn_settlement;
#[cfg(unix)]
pub use original_saved_turn_settlement::{
    LegacySavedTurnSettlementError, LegacySavedTurnSettlementRequest, LegacySavedTurnStartRequest,
    OriginalGuidanceStopPlan, OriginalGuidanceStopReceipt, OriginalGuidanceStopReplacement,
    OriginalSavedInputIdentity, OriginalSavedInputOutcome, OriginalSavedInputProjection,
    OriginalSavedInputRow, OriginalSavedTurnCheck, OriginalSavedTurnDecision, OriginalSavedTurnRow,
    OriginalSavedTurnStartInput, OriginalSavedTurnStartOutcome, OriginalSavedTurnStartStep,
    begin_legacy_saved_turn_from_admitted_port, cancel_legacy_saved_turn_from_admitted_port,
    capture_legacy_saved_input_from_admitted_port,
    claim_legacy_saved_turn_from_admitted_port, invoke_original_guidance_stop_port,
    invoke_original_saved_input_identify_port,
    invoke_original_saved_input_prepare_port, invoke_original_saved_input_recover_port,
    invoke_original_saved_turn_begin_port, invoke_original_saved_turn_cancellation_port,
    invoke_original_saved_turn_claim_port,
    invoke_original_saved_turn_port, invoke_original_saved_turn_read_port,
    prepare_legacy_guidance_stop_from_admitted_port, read_legacy_saved_input_from_admitted_port,
    read_legacy_saved_turn, settle_legacy_saved_turn,
    settle_legacy_saved_turn_from_admitted_port,
};
#[cfg(unix)]
mod original_job_dispatch_ledger;
#[cfg(unix)]
pub use original_job_dispatch_ledger::{
    OriginalJobDispatchLedgerError, OriginalJobDispatchStatusRead,
    read_original_job_dispatch_entry, settle_original_job_dispatch_status,
};
#[cfg(unix)]
mod original_scheduled_source_ledger;
#[cfg(unix)]
pub use original_scheduled_source_ledger::{
    OriginalScheduledLedgerError, OriginalScheduledLedgerOperation,
    assert_original_scheduled_source_digest, execute_original_scheduled_source_ledger,
};
#[cfg(unix)]
mod original_saved_calculator_authority;
#[cfg(unix)]
pub use original_saved_calculator_authority::OriginalSavedCalculatorAuthority;
mod preparation;
#[cfg(unix)]
pub use original_authority::{
    CoreSetupSave, MAX_SETUP_CANDIDATE_BYTES, ObservedSetupCoreSave, OriginalActivationInspection,
    OriginalActiveProfile, OriginalExecutionIdentity, OriginalSavedCalculatorRequest,
    OriginalSavedCalculatorSettlement, OriginalSetupCorePair,
    PreparedOriginalPolicyDerivedGrant, SetupCoreReconciliation, StoredSetupCorePair,
};
pub use original_authority::{
    OriginalAuthorityAdmission, OriginalAuthorityCause, OriginalAuthorityCleanup,
    OriginalAuthorityCloseReceipt, OriginalAuthorityEpoch, OriginalAuthorityError,
    OriginalAuthorityIoError, OriginalAuthorityMaterial, OriginalAuthorityOwner,
    OriginalAuthorityRead, OriginalAuthoritySnapshot, OriginalAuthorityStage,
    read_original_authority,
};
#[cfg(unix)]
pub use original_provider_prepare_selection::{
    ApplicationPresentationRole, CONVERSATION_COMPLETE_APPLICATION_ID, ConversationAppendCaller,
    JOB_DISPATCH_STATUS_BROKER_ARTIFACT, OriginalAiRoutingSelection,
    OriginalApplicationPresentationChoice, OriginalCalendarSavedDispatchChoice,
    OriginalCalendarSavedOrchestrationChoice, OriginalConversationAppendChoice,
    OriginalConversationCompleteChoice, OriginalConversationCompleteHealthChoice,
    OriginalConversationConfirmationChoice, OriginalConversationReadSelection,
    OriginalConversationTitleUpdateSelection,
    OriginalFailoverChoice, OriginalGatewayProviderHealthChoice,
    OriginalGatewayProviderSnapshotChoice, OriginalJobDispatchStatusChoice,
    OriginalFileListChoice, OriginalMcpGatewayChoice, OriginalMediaInspectChoice,
    OriginalModelAccessPublicationSelection,
    OriginalRemoteProviderPublicationSelection, OriginalModelAccessEffectSelection, OriginalModelAccessProviderSnapshotSelection,
    OriginalModelResolveRole, OriginalModelResolveSelection, OriginalModelSaveSelection,
    OriginalModelSettingsSelection, OriginalProviderPrepareSelection, OriginalProviderSnapshotRole,
    OriginalSavedToolPolicyChoice,
    OriginalUiModelStateSelection, OriginalUiPreferencesSelection, OriginalUiSettingsViewChoice,
    OriginalQueryProviderSnapshotSelection, OriginalRequestPrepareChoice,
    OriginalReviewerHealthChoice, OriginalReviewerHealthRole, OriginalRoutePin,
    OriginalRoutePin as OriginalProviderPreparePin, OriginalRouteSelectionError,
    OriginalRouteSelectionError as OriginalModelResolveSelectionError,
    OriginalRouteSelectionError as OriginalModelSaveSelectionError,
    OriginalRouteSelectionError as OriginalModelSettingsSelectionError,
    OriginalRouteSelectionError as OriginalProviderPrepareSelectionError,
    OriginalSavedGatewayChoice, OriginalSavedLocalChatChoice, OriginalSavedLocalChatRole,
    OriginalSavedOrchestrationChoice, OriginalSavedReceiptRole, OriginalSavedReceiptSelection,
    OriginalSavedTurnCancellationChoice, OriginalSavedTurnSettlementChoice,
    OriginalSavedTurnSettlementRole, OriginalSavedTurnStartChoice, OriginalShellPolicyChoice,
    OriginalShellProviderSnapshotSelection, OriginalSideChatSavedReceiptChoice,
    OriginalStreamResultSelection, OriginalToolIntentsChoice, OriginalUsageCostChoice,
    OriginalWorkflowHealthCaller, OriginalWorkflowMessagesChoice,
    OriginalWorkflowProviderSnapshotSelection, OriginalWorkflowSnapshotCaller,
    OriginalWorkflowSnapshotEntry, SavedInputCaller, SavedTurnStartCaller,
    select_original_saved_turn_settlement,
};
mod source_metadata;
#[cfg(target_os = "macos")]
mod source_resolve;
#[cfg(all(
    test,
    feature = "thread-capabilities-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
mod thread_capabilities_actual_ci;
pub use bootstrap_metadata::{
    BootstrapCatalogDelivery, BootstrapInputOwner, BootstrapModule, BootstrapModuleIndex,
    BootstrapProfileSchemas, BootstrapRoots,
};
pub use bootstrap_runtime::{
    BootstrapActivationCandidate, BootstrapActivationDecision, BootstrapBuiltinKind,
    BootstrapCleanupFailure, BootstrapDenied, BootstrapDeniedFailure, BootstrapDeniedRaise,
    BootstrapDeniedStage, BootstrapDomainCleanupFailure, BootstrapGetterError,
    BootstrapIdentityFailure, BootstrapIdentityOutcome, BootstrapIdentityStage,
    BootstrapIdentityValue, BootstrapRecoveryCatch, NativeBootstrap, PairedSetupListing,
};
pub use init_diagnostic::OriginalInitializationFailure;
pub use init_trace::{InitializationRejection, InitializationTrace};
pub use preparation::{
    NativeComponentOwner, NativeComponentPreparation, NativePreparationObservation,
    PreparedNativeComponent, PreparedNativeDataProgram,
};
pub use source_metadata::{ModuleMetadataPolicy, ORIGINAL_PROFILE_SOURCE_METADATA};
pub use tobkiri_canon::ControlHandle as OriginalSourceHandle;
pub use wasmtime::component::Component as NativeHarnessComponent;
#[cfg(unix)]
mod fd_protocol;
#[cfg(unix)]
mod fd_read;
#[cfg(unix)]
mod fd_stat;
pub use exception_graph::{
    NativeErrorGraph, NativeErrorGraphError, NativeErrorKind, NativeErrorNode,
};
#[cfg(unix)]
pub use fd_protocol::{NativeFdOutcome, NativeFdProtocol};
#[cfg(unix)]
pub use fd_read::write_fd_read;
#[cfg(unix)]
pub use fd_stat::write_fd_stat;

// Generic Unicode and the separate migration App policy share one implementation.
// This alone does not adopt a product Setup/GUI route.
mod unicode15_1;
mod unicode15_1_data;
// Original App policy stays separate from generic Unicode/Core mechanisms.
mod app_bootstrap_identity;

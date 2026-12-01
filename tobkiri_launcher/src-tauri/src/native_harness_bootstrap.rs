//! Original-composition input adapter; no replacement window or startup probe.
//!
//! This opt-in constructor is not yet routed from the original production
//! operation. Keep that route unchanged until actual component/flow parity.
use crate::kernel_manager::NativeSetupLaunch;
use crate::native_harness_host_inputs::{with_original_host_inputs, NativeHostSourceRole};
use crate::native_runtime_jobs::{
    Finalization, JobJoin, JobTicket, Jobs, LifecycleError, SourceCustody, WorkerExit,
};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
use crate::native_setup_commands::NativeSetupListing;
use crate::native_worker_failure::{Condition, DetachedFailure, Detachment, Outcome, Stage};
use anyhow::{bail, Result};
use std::{
    fs::File,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::AtomicBool, Arc, Mutex},
    task::Poll,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
use tobkiri_core::ProfileStartBinding;
use tobkiri_core::{Core, Digest, HostIo, NativeSetupInvocation, RuntimeOwner};
use tobkiri_harness_native::{
    BootstrapCatalogDelivery, BootstrapInputOwner, BootstrapModuleIndex, BootstrapProfileSchemas,
    BootstrapRoots, ModuleMetadataPolicy, NativeBootstrap, NativeComponentPreparation,
    OriginalAuthorityError, OriginalAuthorityMaterial, OriginalAuthorityOwner,
    ORIGINAL_PROFILE_SOURCE_METADATA,
};
use tobkiri_wasm::NativeDataIoError;

/// Exact saved Core start inputs observed from the signed Setup pair on this
/// Launcher's current RuntimeOwner. The operation allows a final current-head
/// check after Shell readiness; it carries no Profile save or execution power.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedSetupCoreBinding {
    profile_start: ProfileStartBinding,
    operation: tobkiri_gate::GrantId,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl VerifiedSetupCoreBinding {
    fn from_save(expected: &tobkiri_harness_native::CoreSetupSave) -> Self {
        Self {
            profile_start: ProfileStartBinding {
                profile_id: expected.profile_id.clone(),
                head: expected.revision.clone(),
                plan_digest: expected.plan_digest.clone(),
                security_epoch: expected.security_epoch,
            },
            operation: expected.operation.clone(),
        }
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl VerifiedSetupCoreBinding {
    pub(crate) fn permits_prompt(&self, prompt: &tobkiri_core::ApprovalPrompt) -> bool {
        self.profile_start.profile_id == prompt.profile
            && self.profile_start.security_epoch == prompt.security_epoch
    }
}

/// A physical Shell and the two exact startup bindings it was admitted with.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct AdmittedCorePresentation {
    process: crate::native_shell_process::AdmittedShellProcess,
    setup: VerifiedSetupCoreBinding,
    identity: crate::host_contract::ExecutionProfileIdentity,
    catalog: String,
    registry_source: Option<Arc<VerifiedRegistryLaunch>>,
    mounted_ui: std::sync::OnceLock<core_session::MountedCoreUi>,
    activation: tobkiri_launcher_core_host::CancellationToken,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl AdmittedCorePresentation {
    fn mounted_ui(&self) -> Option<&core_session::MountedCoreUi> {
        self.mounted_ui.get()
    }

    pub(crate) fn permits_prompt(&self, prompt: &tobkiri_core::ApprovalPrompt) -> bool {
        self.setup.permits_prompt(prompt)
    }

    pub(crate) fn matches_frontend(
        &self,
        identity: &crate::host_contract::ExecutionProfileIdentity,
        catalog: &str,
    ) -> bool {
        self.identity.matches(identity) && self.catalog == catalog
    }
}

#[path = "native_harness_dispatch.rs"]
mod dispatch;
pub(crate) use crate::native_worker_failure::UnboundOperation;
pub(crate) use dispatch::{OriginalGetter, OriginalOperation};
#[path = "native_authority_job.rs"]
mod authority;
pub(crate) use authority::{
    read_original_authority_snapshot, OriginalAuthorityData, OriginalAuthorityJob,
    OriginalAuthorityJobFailure,
};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_core_session.rs"]
mod core_session;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_launch_metadata.rs"]
mod launch_metadata;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_panel_assets.rs"]
mod panel_assets;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use panel_assets::{BundledApprovalAssets, BundledProfileHost};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_panel_capture.rs"]
mod panel_capture;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use launch_metadata::{
    read_launch_metadata, registry_pack_receipt_bound, ApplicationPresentationRole,
    ConversationAppendCaller, ConversationReadCaller, SavedInputCaller, SavedOrchestrationCaller,
    SavedTurnStartCaller, SettlementCaller, VerifiedRegistryLaunch,
};
#[cfg(all(
    test,
    target_os = "macos",
    target_arch = "aarch64",
    feature = "native-first-setup"
))]
pub(crate) use launch_metadata::{
    check_saved_calculator_fixture, inspect_saved_tool_policy_fixture,
};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use panel_capture::read_panel_capture;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use tobkiri_harness_native::{OriginalModelResolveRole, OriginalSavedReceiptRole};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_paired_setup.rs"]
mod paired_setup;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_provider_prepare_job.rs"]
mod provider_prepare;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use provider_prepare::saved_calculator;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) use provider_prepare::{
    check_shell_policy_input_size, check_workflow_messages_input_size, job_dispatch_base64_length,
    start_provider_prepare, AiGatewayDataOperation, AiGatewayDataRequiresLegacyCodec,
    ConversationCompletePhase, ConversationRegistryRequiresLegacyRead,
    ConversationWriteRequiresLegacyRead, JobDispatchStatusOperation, LinkedConversationReadMode,
    McpGatewayPhase, MediaInspectPhase, ModelAccessProjectionPhase,
    ModelRegistryRequiresLegacyRead, NativeRegistryRequest, PendingProviderPrepare,
    ProviderPrepareDeadline, ProviderSnapshotRequiresLegacyRead, RegistryResponse, SavedInputMode,
    SavedLocalChatRequiresLegacyRequest, SavedOrchestrationStepError, SavedTurnStartAction,
    ScheduledSourceLedgerCaller, TurnSettlementRequiresLegacyCodec, TurnStartRequiresLegacyCodec,
    AI_GATEWAY_DATA_LIMIT, APPLICATION_PRESENTATION_INPUT_LIMIT,
    APPLICATION_PRESENTATION_RESULT_LIMIT, CONVERSATION_APPEND_LIMIT,
    CONVERSATION_COMPLETE_RESULT_LIMIT, CONVERSATION_CONFIRMATION_LIMIT,
    CONVERSATION_READ_REPLY_LIMIT, FILE_LIST_INPUT_LIMIT, FILE_LIST_MAX_ROWS,
    FILE_LIST_REPLY_LIMIT, FILE_READ_CONTENT_LIMIT, FILE_READ_INPUT_LIMIT, FILE_READ_REPLY_LIMIT,
    FILE_SEARCH_INPUT_LIMIT, FILE_SEARCH_REPLY_LIMIT, JOB_DISPATCH_STATUS_REPLY_LIMIT,
    MCP_GATEWAY_RESULT_LIMIT, MODEL_RESOLVE_REPLY_LIMIT, PROVIDER_SNAPSHOT_REPLY_LIMIT,
    SAVED_INPUT_FRAME_LIMIT, SAVED_ORCHESTRATION_FRAME_LIMIT, SCHEDULED_SOURCE_LEDGER_INPUT_LIMIT,
    SCHEDULED_SOURCE_LEDGER_REPLY_LIMIT, SHELL_POLICY_FRAME_LIMIT, TURN_READ_REPLY_LIMIT,
    TURN_START_REPLY_LIMIT, UI_PREFERENCES_INPUT_LIMIT, UI_SETTINGS_VIEW_INPUT_LIMIT,
    UI_SETTINGS_VIEW_RESULT_LIMIT, WORKFLOW_MESSAGES_FRAME_LIMIT,
};
#[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
pub(crate) use provider_prepare::{
    MEDIA_INSPECT_PREPARE_INPUT_LIMIT, MEDIA_INSPECT_PROJECT_INPUT_LIMIT,
    MEDIA_INSPECT_RESULT_LIMIT,
};

enum OwnedRuntime {
    Unopened,
    Native(RuntimeOwner),
    Core(Arc<Core>),
    Closed,
}
impl Default for OwnedRuntime {
    fn default() -> Self {
        Self::Unopened
    }
}

/// Cold registration only. Root IO first occurs at the native operation's
/// reachpoint, using the original selected user_data_dir and one fixed child.
#[derive(Clone)]
pub(crate) struct NativeRuntimeState(Arc<RuntimeState>);
struct RuntimeState {
    owner: Mutex<OwnedRuntime>,
    jobs: Jobs,
    finalization: Finalization,
    retained_authority: Mutex<Vec<authority::Retained>>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    setup_core_host: Arc<paired_setup::SetupCoreHost>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    core_presentation: Mutex<Option<Arc<AdmittedCorePresentation>>>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    core_session_lifecycle: tokio::sync::Mutex<()>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    provider_socket: Option<crate::native_provider_prepare_service::ProviderPrepareService>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    linked_conversation_read: Mutex<Option<provider_prepare::PendingLinkedConversationRead>>,
}

impl NativeRuntimeState {
    pub(crate) fn new(shutdown: Arc<AtomicBool>) -> Self {
        Self(Arc::new(RuntimeState {
            owner: Mutex::new(OwnedRuntime::Unopened),
            jobs: Jobs::new(shutdown),
            finalization: Finalization::default(),
            retained_authority: Mutex::new(Vec::new()),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            setup_core_host: Arc::new(paired_setup::SetupCoreHost::default()),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            core_presentation: Mutex::new(None),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            core_session_lifecycle: tokio::sync::Mutex::new(()),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            provider_socket: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            linked_conversation_read: Mutex::new(None),
        }))
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn attach_provider_socket(
        &mut self,
        service: crate::native_provider_prepare_service::ProviderPrepareService,
    ) -> Result<()> {
        let state = Arc::get_mut(&mut self.0)
            .ok_or_else(|| anyhow::anyhow!("native runtime owner was already shared"))?;
        anyhow::ensure!(
            state.provider_socket.is_none(),
            "Provider socket was already attached"
        );
        state.provider_socket = Some(service);
        Ok(())
    }

    fn begin(&self, app: &AppHandle, job: &JobTicket) -> Result<NativeSetupInvocation> {
        job.ensure_accepting(&self.0.jobs)?;
        let mut state =
            self.0.owner.lock().map_err(|_| {
                anyhow::Error::new(LifecycleError("native runtime owner is poisoned"))
            })?;
        // Existing owners do not bypass the original flag or admission seal.
        job.ensure_accepting(&self.0.jobs)?;
        if matches!(*state, OwnedRuntime::Unopened) {
            let owner = with_original_host_inputs(app, |inputs| {
                RuntimeOwner::open(inputs.internal_runtime_storage_parent().join("core"))
            })
            .map_err(|_| {
                anyhow::Error::new(LifecycleError(
                    "original native configuration is unavailable",
                ))
            })??;
            *state = OwnedRuntime::Native(owner);
        }
        match &*state {
            OwnedRuntime::Native(owner) => Ok(owner.begin_native_setup()?),
            OwnedRuntime::Core(core) => Ok(core.begin_native_setup()?),
            _ => bail!(LifecycleError("native runtime owner is unavailable")),
        }
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn verify_paired_save(
        &self,
        job: &JobTicket,
        expected: &tobkiri_harness_native::CoreSetupSave,
    ) -> Result<VerifiedSetupCoreBinding> {
        let verified = VerifiedSetupCoreBinding::from_save(expected);
        self.verify_core_setup_binding(job, &verified)?;
        Ok(verified)
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn verify_core_setup_binding(
        &self,
        job: &JobTicket,
        expected: &VerifiedSetupCoreBinding,
    ) -> Result<()> {
        job.ensure_accepting(&self.0.jobs)?;
        self.require_core_setup_binding(expected, || Ok(job.ensure_accepting(&self.0.jobs)?))?;
        job.ensure_accepting(&self.0.jobs)?;
        Ok(())
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn require_core_setup_binding(
        &self,
        expected: &VerifiedSetupCoreBinding,
        check_source: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let owner = self
            .0
            .owner
            .lock()
            .map_err(|_| LifecycleError("native runtime owner is poisoned"))?;
        check_source()?;
        let binding = match &*owner {
            OwnedRuntime::Native(owner) => owner
                .settled_profile_start(&expected.profile_start.profile_id, &expected.operation)?,
            OwnedRuntime::Core(core) => {
                core.settled_profile_start(&expected.profile_start.profile_id, &expected.operation)?
            }
            _ => bail!(LifecycleError("native runtime owner is unavailable")),
        };
        anyhow::ensure!(
            binding.as_ref() == Some(&expected.profile_start),
            "Setup Core save is absent or differs from the current Profile"
        );
        Ok(())
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn core_registry_presentation(
        &self,
        launch: &VerifiedRegistryLaunch,
        read: core_session::ShellRegistryRead<'_>,
    ) -> Result<Option<Arc<AdmittedCorePresentation>>> {
        let current = self
            .0
            .core_presentation
            .lock()
            .map_err(|_| LifecycleError("native Shell ownership is poisoned"))?
            .clone();
        let Some(current) = current else {
            return Ok(None);
        };
        anyhow::ensure!(
            current.matches_frontend(&launch.identity, &launch.catalog_revision)
                && self.core_presentation_is_current(&current),
            "the admitted Core Shell no longer matches the Registry caller"
        );
        let Some(mounted) = current.mounted_ui() else {
            return Ok(None);
        };
        Ok(mounted.declares_registry_read(read)?.then_some(current))
    }

    /// Reborrow the current admitted Shell. A previously retained Arc cannot
    /// authorize work after re-launch, rotation, exit, or Launcher shutdown.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn core_presentation_is_current(
        &self,
        candidate: &Arc<AdmittedCorePresentation>,
    ) -> bool {
        self.0.core_presentation.lock().is_ok_and(|slot| {
            slot.as_ref().is_some_and(|active| {
                Arc::ptr_eq(active, candidate)
                    && !active.activation.is_cancelled()
                    && active.process.is_current()
            })
        })
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn publish_core_presentation(&self, presentation: Arc<AdmittedCorePresentation>) -> Result<()> {
        let mut slot = self
            .0
            .core_presentation
            .lock()
            .map_err(|_| LifecycleError("native Shell ownership is poisoned"))?;
        self.0.jobs.ensure_accepting()?;
        anyhow::ensure!(
            presentation.process.is_current(),
            "admitted Shell closed before Core startup"
        );
        let retired = slot.replace(presentation);
        drop(slot);
        if let Some(retired) = retired {
            retired.activation.cancel();
        }
        Ok(())
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn clear_core_presentation(&self, candidate: &Arc<AdmittedCorePresentation>) {
        let mut slot = self
            .0
            .core_presentation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, candidate))
        {
            slot.take();
        }
        drop(slot);
        candidate.activation.cancel();
    }

    /// Keep the original Setup storage owner and accounting when composing Core.
    pub(crate) fn adopt_core(&self, job: &JobTicket, host: Arc<dyn HostIo>) -> Result<Arc<Core>> {
        job.ensure_accepting(&self.0.jobs)?;
        let mut state =
            self.0.owner.lock().map_err(|_| {
                anyhow::Error::new(LifecycleError("native runtime owner is poisoned"))
            })?;
        job.ensure_accepting(&self.0.jobs)?;
        if let OwnedRuntime::Core(core) = &*state {
            return Ok(core.clone());
        }
        let OwnedRuntime::Native(owner) = std::mem::replace(&mut *state, OwnedRuntime::Closed)
        else {
            bail!(LifecycleError(
                "native runtime ownership cannot be transferred"
            ));
        };
        let core = Arc::new(Core::from_runtime_owner(owner, host)?);
        *state = OwnedRuntime::Core(core.clone());
        Ok(core)
    }

    /// Retire the admitted Shell. Drain its real Session and all other native
    /// workers before releasing this Core owner.
    pub(crate) fn stop_until(&self, deadline: Instant) -> Result<()> {
        #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
        {
            let active = self
                .0
                .core_presentation
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(active) = active {
                active.activation.cancel();
            }
        }
        #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
        if let Some(service) = self.0.provider_socket.as_ref() {
            service.request_stop();
        }
        self.0.jobs.drain_until(deadline)?;
        #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
        if let Some(service) = self.0.provider_socket.as_ref() {
            service.join_until(deadline)?;
        }
        #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
        self.discard_linked_conversation_read();
        self.0.finalization.run_until(deadline, || {
            let owner = {
                let mut owner = self.0.owner.lock().map_err(|_| {
                    anyhow::Error::new(LifecycleError("native runtime owner is poisoned"))
                })?;
                std::mem::replace(&mut *owner, OwnedRuntime::Closed)
            };
            drop(owner);
            self.0.jobs.mark_closed()
        })
    }
}

/// Re-read the exact paired Profile start binding on the already-open native
/// RuntimeOwner immediately before a Shell handoff.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn revalidate_core_setup_binding(
    app: &AppHandle,
    expected: &VerifiedSetupCoreBinding,
    deadline: Instant,
) -> Result<()> {
    use crate::ShutdownState;
    use anyhow::{anyhow, Context};
    use std::sync::{atomic::Ordering, mpsc};

    crate::preparation_budget::check(deadline)?;
    let runtime = app
        .try_state::<NativeRuntimeState>()
        .context("native Launch runtime owner is unavailable")?
        .inner()
        .clone();
    let shutdown = app
        .try_state::<ShutdownState>()
        .context("native Launch shutdown state is unavailable")?;
    let jobs = runtime.0.jobs.clone();
    let expected = expected.clone();
    let (send, receive) = mpsc::sync_channel(1);
    jobs.spawn(move |job| {
        let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
            job.ensure_accepting(&runtime.0.jobs)?;
            // This check must use the RuntimeOwner opened by the original
            // launch observer; it must never initialize or reopen a root.
            runtime.verify_core_setup_binding(&job, &expected)
        }));
        let (result, cleanup_verified) = match outcome {
            Ok(result) => (result, true),
            Err(_) => (
                Err(anyhow!("Core Setup save recheck worker panicked")),
                false,
            ),
        };
        if !cleanup_verified {
            runtime.0.jobs.cleanup_failed();
        }
        let _ = send.send(result);
        WorkerExit { cleanup_verified }
    })?;
    loop {
        if shutdown.inner().0.load(Ordering::Acquire) {
            bail!(LifecycleError(
                "Core Setup save recheck stopped during shutdown"
            ));
        }
        let timeout =
            crate::preparation_budget::remaining(deadline)?.min(Duration::from_millis(100));
        match receive.recv_timeout(timeout) {
            Ok(result) => {
                crate::preparation_budget::check(deadline)?;
                return result;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => {
                return Err(error).context("Core Setup save recheck worker is unavailable")
            }
        }
    }
}

/// Publish the Core presentation only from the physical Shell admission.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn admit_core_shell(
    app: &AppHandle,
    config: &crate::AppConfig,
    runtime: &crate::dock_registration::PreparedShellRuntime,
    artifact: &std::path::Path,
    process: crate::shell_handoff::ShellProcessIdentity,
    receipt_deadline: Instant,
    launch_deadline: Instant,
) -> Result<()> {
    use anyhow::Context;

    crate::preparation_budget::check(receipt_deadline)?;
    let Some(binding) = runtime.native_setup_core_binding.as_ref() else {
        bail!("current Setup Core save binding is unavailable");
    };
    let shell = crate::native_shell_process::AdmittedShellProcess::adopt(process, artifact)?;
    crate::defaultspack_authority::require_current_launch_identity(config, &runtime.identity)?;
    revalidate_core_setup_binding(app, binding, receipt_deadline)?;
    let state = app
        .try_state::<NativeRuntimeState>()
        .context("native runtime unavailable")?;
    crate::preparation_budget::check(receipt_deadline)?;
    crate::preparation_budget::check(launch_deadline)?;
    let presentation = Arc::new(AdmittedCorePresentation {
        process: shell,
        setup: binding.clone(),
        identity: runtime.identity.clone(),
        catalog: runtime.catalog_revision.clone(),
        registry_source: runtime.native_registry_source.clone().filter(|source| {
            source.identity.matches(&runtime.identity)
                && source.catalog_revision == runtime.catalog_revision
        }),
        mounted_ui: std::sync::OnceLock::new(),
        activation: tobkiri_launcher_core_host::CancellationToken::new(),
    });
    state.publish_core_presentation(presentation.clone())?;
    core_session::start(app, state.inner(), presentation, launch_deadline)
}

/// Actual AppHandle owns the original managed config and shutdown state through
/// worker completion. No serialized roots or cloned configuration replace it.
pub(crate) struct OriginalBootstrapInputs {
    owner: tobkiri_harness_native::OriginalSourceHandle<OriginalBootstrapOwner>,
}
struct OriginalBootstrapOwner {
    app: AppHandle,
    launch: Option<SetupWorkerLaunch>,
    // Field order releases the actual AppHandle before publishing its receipt.
    _custody: SourceCustody,
}

#[derive(Clone)]
enum SetupWorkerLaunch {
    FirstSetup(NativeSetupLaunch),
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    RegisteredListing(crate::kernel_manager::RegisteredSetupListingLaunch),
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    RegisteredReview(crate::kernel_manager::RegisteredSetupListingLaunch),
}

impl SetupWorkerLaunch {
    fn is_live(&self) -> bool {
        match self {
            Self::FirstSetup(launch) => launch.is_live(),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            Self::RegisteredListing(launch) | Self::RegisteredReview(launch) => launch.is_live(),
        }
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn registered_capture(&self) -> Option<&crate::kernel_manager::RegisteredSetupListingLaunch> {
        match self {
            Self::RegisteredListing(launch) | Self::RegisteredReview(launch) => Some(launch),
            Self::FirstSetup(_) => None,
        }
    }
}

/// Single-use input from the completed review and its actual UI gesture.
#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
pub(crate) struct ConfirmedSetup {
    listing: crate::native_setup_review::SetupReviewListing,
    candidate: String,
    gesture: crate::native_setup_review::SetupReviewConfirmation,
    options: tobkiri_harness_native::BootstrapReviewOptions,
    #[cfg(feature = "native-first-setup")]
    core_save: Option<tobkiri_harness_native::CoreSetupSave>,
    #[cfg(feature = "native-first-setup")]
    registered_capture: Option<crate::kernel_manager::RegisteredSetupListingLaunch>,
}
impl Clone for OriginalBootstrapInputs {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
        }
    }
}
impl OriginalBootstrapInputs {
    fn new(
        app: AppHandle,
        custody: SourceCustody,
        invocation: &NativeSetupInvocation,
        launch: Option<SetupWorkerLaunch>,
    ) -> Result<Self> {
        let bytes =
            tobkiri_harness_native::OriginalSourceHandle::<OriginalBootstrapOwner>::storage_bytes::<
                tobkiri_gate::ControlReservation,
            >();
        let funding = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Frame, bytes as u64)?;
        Ok(Self {
            owner: tobkiri_harness_native::OriginalSourceHandle::try_new_precharged(
                OriginalBootstrapOwner {
                    app,
                    launch,
                    _custody: custody,
                },
                funding,
            )?,
        })
    }

    fn check_kernel_launch(&self) -> std::result::Result<(), NativeDataIoError> {
        if self
            .owner
            .get()
            .launch
            .as_ref()
            .is_some_and(|launch| !launch.is_live())
        {
            return Err(NativeDataIoError::Retired);
        }
        Ok(())
    }
}
impl BootstrapInputOwner for OriginalBootstrapInputs {
    fn original_module_metadata_policy(&self) -> Option<&'static ModuleMetadataPolicy> {
        // Explicit original-operation policy from the domain nativeKit. The
        // borrowed config roots alone do not grant any filesystem operation.
        Some(&ORIGINAL_PROFILE_SOURCE_METADATA)
    }
    fn with_roots<R>(
        &self,
        use_roots: impl for<'a> FnOnce(BootstrapRoots<'a>) -> R,
    ) -> std::result::Result<R, NativeDataIoError> {
        self.check_kernel_launch()?;
        with_original_host_inputs(&self.owner.get().app, |inputs| {
            use_roots(BootstrapRoots {
                runtime: inputs
                    .root(NativeHostSourceRole::Runtime)
                    .expect("selected runtime"),
                working_directory: inputs
                    .root(NativeHostSourceRole::WorkingDirectory)
                    .expect("selected working directory"),
                development_workspace: inputs.root(NativeHostSourceRole::DevelopmentWorkspace),
            })
        })
        .map_err(|_| NativeDataIoError::Retired)
    }

    fn check_live(&self) -> std::result::Result<(), NativeDataIoError> {
        self.check_kernel_launch()?;
        with_original_host_inputs(&self.owner.get().app, |_| ())
            .map_err(|_| NativeDataIoError::Retired)
    }
}

// The source capability is the SAME retained original App owner used above.
// Metadata inspection policy does not authorize this fixed persistence action.
impl OriginalAuthorityOwner for OriginalBootstrapInputs {
    fn with_original_user_data<R>(
        &self,
        operation: impl FnOnce(&std::path::Path) -> R,
    ) -> std::result::Result<R, OriginalAuthorityError> {
        self.check_kernel_launch()
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        crate::native_harness_host_inputs::with_original_authority_source(
            &self.owner.get().app,
            |inputs| operation(inputs.internal_runtime_storage_parent()),
        )
        .map_err(|_| OriginalAuthorityError::unavailable())
    }
    fn check_original_owner(&self) -> std::result::Result<(), OriginalAuthorityError> {
        self.check_kernel_launch()
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        with_original_host_inputs(&self.owner.get().app, |_| ())
            .map_err(|_| OriginalAuthorityError::unavailable())
    }
}
impl tobkiri_harness_native::BootstrapReviewOwner for OriginalBootstrapInputs {
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn verify_setup_core_save(
        &self,
        expected: &tobkiri_harness_native::CoreSetupSave,
    ) -> std::result::Result<(), OriginalAuthorityError> {
        self.check_original_owner()?;
        let runtime = self
            .owner
            .get()
            .app
            .try_state::<NativeRuntimeState>()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        runtime
            .require_core_setup_binding(&VerifiedSetupCoreBinding::from_save(expected), || {
                self.check_original_owner()
                    .map_err(|_| anyhow::anyhow!("Setup source has retired"))
            })
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        self.check_original_owner()
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn existing_setup_capture(&self) -> Option<(&str, tobkiri_harness_native::ExistingSetupState)> {
        let launch = self.owner.get().launch.as_ref()?.registered_capture()?;
        Some((&launch.identity().profile_id, launch.state()))
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn verify_existing_setup_capture(
        &self,
        active: tobkiri_harness_native::OriginalExecutionIdentity<'_>,
    ) -> std::result::Result<(), OriginalAuthorityError> {
        let launch = self
            .owner
            .get()
            .launch
            .as_ref()
            .and_then(SetupWorkerLaunch::registered_capture)
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let expected = launch.identity();
        if !launch.is_live()
            || !active.matches(
                &expected.profile_id,
                &expected.profile_revision,
                &expected.activation_id,
                &expected.plan_digest,
            )
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        Ok(())
    }

    // with_roots above and this catalog borrow use the SAME immutable
    // AppConfig managed by Launcher setup (legacy.rs). Both reach app_dir via
    // NativeHostSourceInputs. Work retains this actual AppHandle owner through
    // IO cleanup; a module's resolved DATA does not establish that custody.
    fn with_original_catalog_source<R>(
        &self,
        operation: impl for<'host> FnOnce(tobkiri_harness_native::BootstrapCatalogSource<'host>) -> R,
    ) -> std::result::Result<R, OriginalAuthorityError> {
        self.check_kernel_launch()
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        crate::native_harness_host_inputs::with_original_review_source(
            &self.owner.get().app,
            |inputs| operation(inputs.catalog_source()),
        )
        .map_err(|_| OriginalAuthorityError::unavailable())
    }
    fn with_original_review_user_data<R>(
        &self,
        use_root: impl FnOnce(&std::path::Path) -> R,
    ) -> std::result::Result<R, OriginalAuthorityError> {
        self.check_kernel_launch()
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        crate::native_harness_host_inputs::with_original_review_source(
            &self.owner.get().app,
            |inputs| use_root(inputs.internal_runtime_storage_parent()),
        )
        .map_err(|_| OriginalAuthorityError::unavailable())
    }
}

/// Only detached DATA leaves the owning worker. Dropping this waiter never
/// unregisters the worker, cancels its Join, or transfers its Bootstrap/Store.
pub(crate) struct OriginalComponentJob {
    join: JobJoin,
    result: tokio::sync::oneshot::Receiver<Outcome>,
}
impl OriginalComponentJob {
    pub(crate) async fn result(self) -> Outcome {
        let result = self.result.await.unwrap_or_else(|_| {
            Err(DetachedFailure::condition(
                Stage::Admission,
                Condition::WorkerDisconnected,
            ))
        });
        // A review or publication result can reach the channel just before
        // the worker returns. Wait for the same worker and its source before
        // showing the confirmation or restarting the supervised Kernel.
        loop {
            match self.join.try_join() {
                Ok(true) => return result,
                Ok(false) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => {
                    if matches!(&result, Err(DetachedFailure::Cleanup { .. })) {
                        return result;
                    }
                    return Err(Detachment::new(None).native(&error, Stage::Finish));
                }
            }
        }
    }
}

/// A review result can be consumed as display data only after the existing
/// worker completes its authority/Store cleanup and admits publication.
#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
pub(crate) struct SetupReviewJob {
    job: OriginalComponentJob,
    #[cfg(feature = "native-first-setup")]
    registered_capture: Option<crate::kernel_manager::RegisteredSetupListingLaunch>,
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
impl SetupReviewJob {
    async fn confirm(
        self,
        owner: crate::native_setup_review::owner::SetupReviewOwner,
        options: tobkiri_harness_native::BootstrapReviewOptions,
        expected_confirmation: Option<&str>,
    ) -> Result<ConfirmedSetup, SetupReviewDisplayError> {
        let (listing, candidate) =
            setup_review_data(self.job.result().await, expected_confirmation)
                .map_err(SetupReviewDisplayError::Worker)?;
        let listing = crate::native_setup_review::SetupReviewListing::new(listing);
        let gesture = owner
            .confirm(listing.clone())
            .await
            .map_err(SetupReviewDisplayError::Window)?;
        Ok(ConfirmedSetup {
            listing,
            candidate,
            gesture,
            options,
            #[cfg(feature = "native-first-setup")]
            core_save: None,
            #[cfg(feature = "native-first-setup")]
            registered_capture: self.registered_capture,
        })
    }
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
pub(crate) enum SetupReviewDisplayError {
    Worker(DetachedFailure),
    Window(crate::native_setup_review::owner::SetupReviewOwnerError),
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
fn setup_review_data(
    outcome: Outcome,
    expected_confirmation: Option<&str>,
) -> Result<(String, String), DetachedFailure> {
    use crate::native_setup_review::listing_confirmation;
    use tobkiri_harness_native::MAX_SETUP_CANDIDATE_BYTES;

    if let serde_json::Value::Object(mut fields) = outcome? {
        match (
            fields.len(),
            fields.remove("listing"),
            fields.remove("candidate"),
        ) {
            (
                2,
                Some(serde_json::Value::String(listing)),
                Some(serde_json::Value::String(candidate)),
            ) if !candidate.is_empty()
                && candidate.len() <= MAX_SETUP_CANDIDATE_BYTES
                && expected_confirmation
                    .is_none_or(|expected| listing_confirmation(&listing) == Some(expected)) =>
            {
                return Ok((listing, candidate));
            }
            _ => {}
        }
    }
    Err(DetachedFailure::integration(
        crate::native_worker_failure::IntegrationFailure::InvalidValueResult,
    ))
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SetupReviewCompletion {
    Published,
    Rejected(String),
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
fn setup_activation_result(outcome: Outcome) -> Result<SetupReviewCompletion, DetachedFailure> {
    use serde_json::Value;
    if let Value::Object(mut fields) = outcome? {
        if fields.len() == 2 {
            if let (Some(Value::String(decision)), Some(data)) =
                (fields.remove("setup_decision"), fields.remove("data"))
            {
                match (decision.as_str(), data) {
                    ("published" | "recovered", Value::Null) => {
                        return Ok(SetupReviewCompletion::Published);
                    }
                    ("rejected", Value::String(response)) => {
                        return Ok(SetupReviewCompletion::Rejected(response));
                    }
                    _ => {}
                }
            }
        }
    }
    Err(DetachedFailure::integration(
        crate::native_worker_failure::IntegrationFailure::InvalidValueResult,
    ))
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn setup_read_recovered(outcome: &Outcome) -> Option<bool> {
    use serde_json::Value;
    match outcome {
        Ok(Value::Object(fields)) if fields.len() == 1 => fields
            .get("recovered_registered_source_additions")
            .and_then(Value::as_bool),
        _ => None,
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn additions_after_setup_recovery(requested: bool, recovered: Option<bool>) -> bool {
    requested && recovered != Some(true)
}

#[cfg(all(test, target_os = "macos", feature = "native-setup-review"))]
#[test]
fn setup_activation_requires_a_completed_publication_result() {
    use serde_json::json;
    for decision in ["published", "recovered"] {
        let result = json!({"setup_decision": decision, "data": null});
        assert_eq!(
            setup_activation_result(Ok(result.clone())).unwrap(),
            SetupReviewCompletion::Published,
        );
        let cleanup_failure = crate::native_worker_failure::complete(
            Ok(result),
            Some(DetachedFailure::condition(
                Stage::Finish,
                Condition::NativePanic,
            )),
            true,
        );
        assert!(matches!(
            setup_activation_result(cleanup_failure),
            Err(DetachedFailure::Cleanup { .. }),
        ));
    }
    let rejection = r#"{"error":"candidate changed"}"#;
    assert_eq!(
        setup_activation_result(Ok(json!({"setup_decision": "rejected", "data": rejection})))
            .unwrap(),
        SetupReviewCompletion::Rejected(rejection.into()),
    );
    for invalid in [
        json!({"setup_decision": "matched", "data": null}),
        json!({"setup_decision": "published", "data": {}}),
        json!({"setup_decision": "recovered"}),
        json!({"setup_decision": "published", "data": null, "unexpected": true}),
        json!({"setup_decision": "rejected", "data": null}),
    ] {
        assert!(setup_activation_result(Ok(invalid)).is_err());
    }
}

#[cfg(all(test, target_os = "macos", feature = "native-setup-review"))]
#[test]
fn setup_display_requires_a_completed_listing_and_candidate() {
    use serde_json::json;
    use tobkiri_harness_native::MAX_SETUP_CANDIDATE_BYTES;

    let listing = "{ \"exact\": \"入力\" }";
    let candidate = "{\"profile_id\":\"defaults\"}";
    let data = json!({"listing": listing, "candidate": candidate});
    assert_eq!(
        setup_review_data(Ok(data.clone()), None).unwrap(),
        (listing.to_owned(), candidate.to_owned()),
    );
    for other in [
        json!({"observations": []}),
        json!({"listing": listing}),
        json!({"listing": listing, "candidate": candidate, "unexpected": true}),
        json!({"listing": {}, "candidate": candidate}),
        json!({"listing": listing, "candidate": null}),
        json!({"listing": listing, "candidate": ""}),
        json!({"listing": listing, "candidate": "x".repeat(MAX_SETUP_CANDIDATE_BYTES + 1)}),
    ] {
        assert!(setup_review_data(Ok(other), None).is_err());
    }
    let cleanup_failure = crate::native_worker_failure::complete(
        Ok(data.clone()),
        Some(DetachedFailure::condition(
            Stage::Finish,
            Condition::NativePanic,
        )),
        true,
    );
    assert!(matches!(
        setup_review_data(cleanup_failure, None),
        Err(DetachedFailure::Cleanup { .. })
    ));
    let retired = crate::native_worker_failure::complete(Ok(data), None, false);
    assert!(matches!(
        setup_review_data(retired, None),
        Err(DetachedFailure::Publication { .. })
    ));
}

#[cfg(all(test, target_os = "macos", feature = "native-setup-review"))]
#[test]
fn setup_display_requires_the_requested_registered_confirmation() {
    let exact = format!("sha256:{}", "a".repeat(64));
    let stale = format!("sha256:{}", "b".repeat(64));
    let outcome = |state| {
        let listing = serde_json::json!({
            "state": state,
            "recommended_default_profile": {"confirmation": {"confirmation_digest": exact}},
        })
        .to_string();
        Ok(serde_json::json!({"listing": listing, "candidate": "{}"}))
    };
    assert!(setup_review_data(outcome("review_required"), Some(&exact)).is_ok());
    assert!(setup_review_data(outcome("review_required"), Some(&stale)).is_err());
    assert!(setup_review_data(outcome("active"), Some(&exact)).is_err());
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
#[path = "core_setup_profile.rs"]
mod core_setup_profile;
#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
#[path = "setup_component_path.rs"]
mod setup_component_path;

struct SelectedOriginalComponent {
    artifact: File,
    expected: Digest,
    index: &'static BootstrapModuleIndex,
    profile_schemas: Option<&'static BootstrapProfileSchemas>,
    catalog_delivery: BootstrapCatalogDelivery,
    #[cfg(all(target_os = "macos", feature = "native-setup-review"))]
    core_profile: Option<(
        &'static core_setup_profile::CoreSetupProfile<'static>,
        std::path::PathBuf,
    )>,
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
mod selected_setup_component {
    use super::{
        core_setup_profile, setup_component_path, AppHandle, BootstrapCatalogDelivery,
        BootstrapModuleIndex, BootstrapProfileSchemas, Digest, Manager, Result,
        SelectedOriginalComponent,
    };
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use tobkiri_harness_native::BootstrapModule;

    struct SetupComponent {
        sha256: &'static str,
        index: &'static BootstrapModuleIndex,
        profile_schemas: Option<&'static BootstrapProfileSchemas>,
        catalog_delivery: BootstrapCatalogDelivery,
        core_profile: Option<core_setup_profile::CoreSetupProfile<'static>>,
    }
    include!(concat!(env!("OUT_DIR"), "/setup_component.rs"));

    #[cfg(feature = "native-first-setup")]
    pub(super) fn supports_first_setup() -> bool {
        COMPONENT
            .as_ref()
            .and_then(|component| component.profile_schemas)
            .is_some_and(|schemas| schemas.references.is_some() && schemas.recovery.is_some())
    }

    #[cfg(feature = "native-first-setup")]
    pub(super) fn core_profile_bound() -> bool {
        COMPONENT
            .as_ref()
            .is_some_and(|component| component.core_profile.is_some())
    }

    #[cfg(feature = "native-first-setup")]
    pub(super) fn activation_schemas() -> Result<(&'static BootstrapProfileSchemas, Digest)> {
        let component = COMPONENT
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("native Setup component binding is missing"))?;
        let schemas = component
            .profile_schemas
            .filter(|schemas| schemas.references.is_some() && schemas.recovery.is_some())
            .ok_or_else(|| anyhow::anyhow!("native Setup Profile schema binding is incomplete"))?;
        Ok((schemas, Digest::parse(component.sha256)?))
    }

    #[cfg(all(test, feature = "native-first-setup"))]
    #[test]
    #[ignore = "requires the verified App component and v3 Setup receipt at build time"]
    fn staged_snapshot_receipt_selects_native_setup() {
        let component = COMPONENT.as_ref().expect("staged Setup component");
        assert_eq!(
            component.catalog_delivery,
            BootstrapCatalogDelivery::OwnedSnapshotV1
        );
        let schemas = component.profile_schemas.expect("pinned Profile schemas");
        assert_eq!(schemas.component_sha256, component.sha256);
        assert!(!schemas.v4.is_empty());
        assert!(!schemas.v5.is_empty());
        assert!(schemas.references.is_some());
        assert!(schemas.recovery.is_some());
        assert!(supports_first_setup());
    }

    pub(super) fn open(app: &AppHandle) -> Result<Option<SelectedOriginalComponent>> {
        let Some(component) = &COMPONENT else {
            return Ok(None);
        };
        let root = if env!("TOBKIRI_LOCAL_DEV_WORKSPACE") == "1" {
            std::path::PathBuf::from(
                option_env!("TOBKIRI_LOCAL_DEV_AUTHORITY_STAGE").ok_or_else(|| {
                    anyhow::anyhow!("Setup component development stage unavailable")
                })?,
            )
        } else {
            app.path().resource_dir()?.join("app")
        };
        let path = root.join(setup_component_path::RESOURCE);
        anyhow::ensure!(
            path.canonicalize()? == path,
            "Setup component resource is not physical"
        );
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.is_file()
                && (1..=setup_component_path::MAX_COMPONENT_BYTES).contains(&metadata.len()),
            "Setup component resource is not a bounded regular file"
        );
        Ok(Some(SelectedOriginalComponent {
            artifact: file,
            expected: Digest::parse(component.sha256)?,
            index: component.index,
            profile_schemas: component.profile_schemas,
            catalog_delivery: component.catalog_delivery,
            core_profile: component
                .core_profile
                .as_ref()
                .map(|profile| (profile, root)),
        }))
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn native_first_setup_component_bound() -> bool {
    selected_setup_component::supports_first_setup()
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn native_setup_core_profile_bound() -> bool {
    selected_setup_component::core_profile_bound()
}

/// Return the existing Setup listing using the live native Setup worker.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) async fn read_setup_listing(
    app: &AppHandle,
) -> Result<NativeSetupListing, SetupReviewStartError> {
    let live = live_setup_listener(app).await?;
    let outcome = run_setup_listing(
        app,
        SetupWorkerLaunch::FirstSetup(live.launch.clone()),
        false,
    )
    .await?;
    live.verify().await?;
    setup_listing_for_panel(outcome, false).map_err(SetupReviewStartError::Worker)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) async fn read_registered_setup_listing(
    app: &AppHandle,
    config: &crate::AppConfig,
    kernel: &Arc<Mutex<crate::kernel_manager::KernelManager>>,
    active_only: bool,
    include_source_additions: bool,
) -> Result<NativeSetupListing, SetupReviewStartError> {
    let Some(mut launch) = capture_registered_listing_launch(config, kernel, active_only).await?
    else {
        return Ok(NativeSetupListing::Http);
    };
    let mut outcome = run_setup_listing(
        app,
        SetupWorkerLaunch::RegisteredListing(launch.clone()),
        include_source_additions,
    )
    .await?;
    let recovered = setup_read_recovered(&outcome);
    let include_source_additions =
        additions_after_setup_recovery(include_source_additions, recovered);
    if recovered.is_some() {
        let current = restart_recovered_registered_setup(config, kernel, &launch).await?;
        launch = if let Some(current) = current {
            current
        } else {
            tokio::time::timeout(Duration::from_secs(240), async {
                loop {
                    if let Ok(Some(current)) =
                        capture_registered_listing_launch(config, kernel, !include_source_additions)
                            .await
                    {
                        return Ok(current);
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .map_err(|_| SetupReviewStartError::Kernel)??
        };
        outcome = run_setup_listing(
            app,
            SetupWorkerLaunch::RegisteredListing(launch.clone()),
            include_source_additions,
        )
        .await?;
    }
    let unpaired = outcome
        .as_ref()
        .is_ok_and(|value| value.get("unpaired_registered_listing").is_some());
    let listing = setup_listing_for_panel(outcome, include_source_additions)
        .map_err(SetupReviewStartError::Worker)?;
    let listing = if recovered.is_some() && !include_source_additions {
        match listing {
            NativeSetupListing::Native { listing } => {
                NativeSetupListing::RegisteredRecovered { listing }
            }
            _ => return Err(SetupReviewStartError::Kernel),
        }
    } else {
        listing
    };
    if listing == NativeSetupListing::Http {
        return Ok(listing);
    }
    if !capture_registered_listing_launch(
        config,
        kernel,
        active_only || (recovered.is_some() && !include_source_additions),
    )
    .await?
    .is_some_and(|current| launch.same_capture(&current))
    {
        return Err(SetupReviewStartError::Kernel);
    }
    Ok(registered_review_listing(
        listing,
        include_source_additions && !unpaired,
    ))
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
async fn restart_recovered_registered_setup(
    config: &crate::AppConfig,
    kernel: &Arc<Mutex<crate::kernel_manager::KernelManager>>,
    previous: &crate::kernel_manager::RegisteredSetupListingLaunch,
) -> Result<Option<crate::kernel_manager::RegisteredSetupListingLaunch>, SetupReviewStartError> {
    if let Ok(Some(current)) = capture_registered_listing_launch(config, kernel, true).await {
        return Ok(Some(current));
    }
    let kernel = Arc::clone(kernel);
    let previous = previous.clone();
    tauri::async_runtime::spawn_blocking(move || {
        kernel
            .lock()
            .map_err(|_| anyhow::anyhow!("Kernel manager lock failed"))?
            .request_registered_setup_restart(&previous)
    })
    .await
    .map_err(|error| SetupReviewStartError::Restart(error.into()))?
    .map_err(SetupReviewStartError::Restart)?;
    Ok(None)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn registered_review_listing(
    listing: NativeSetupListing,
    include_source_additions: bool,
) -> NativeSetupListing {
    match listing {
        NativeSetupListing::Native { listing }
            if include_source_additions
                && crate::native_setup_review::listing_confirmation(&listing).is_some() =>
        {
            NativeSetupListing::RegisteredReview { listing }
        }
        listing => listing,
    }
}

#[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
#[test]
fn only_supported_native_additions_select_registered_review() {
    let listing = serde_json::json!({
        "state": "review_required",
        "recommended_default_profile": {
            "confirmation": {"confirmation_digest": format!("sha256:{}", "a".repeat(64))}
        }
    })
    .to_string();
    let native = || NativeSetupListing::Native {
        listing: listing.clone(),
    };
    assert_eq!(registered_review_listing(native(), false), native());
    let denied = || NativeSetupListing::Native {
        listing: r#"{"state":"activation_denied"}"#.into(),
    };
    assert_eq!(registered_review_listing(denied(), true), denied());
    assert_eq!(
        registered_review_listing(NativeSetupListing::Http, true),
        NativeSetupListing::Http,
    );
    assert_eq!(
        registered_review_listing(native(), true),
        NativeSetupListing::RegisteredReview { listing },
    );
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
async fn capture_registered_listing_launch(
    config: &crate::AppConfig,
    kernel: &Arc<Mutex<crate::kernel_manager::KernelManager>>,
    active_only: bool,
) -> Result<Option<crate::kernel_manager::RegisteredSetupListingLaunch>, SetupReviewStartError> {
    let config = config.clone();
    let kernel = Arc::clone(kernel);
    tauri::async_runtime::spawn_blocking(move || {
        crate::kernel_manager::KernelManager::capture_registered_setup_runtime(
            &kernel,
            &config,
            active_only,
        )
    })
    .await
    .map_err(|_| SetupReviewStartError::Kernel)?
    .map_err(|_| SetupReviewStartError::Kernel)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
async fn run_setup_listing(
    app: &AppHandle,
    launch: SetupWorkerLaunch,
    include_source_additions: bool,
) -> Result<Outcome, SetupReviewStartError> {
    let selected = selected_setup_component::open(app)
        .map_err(SetupReviewStartError::Component)?
        .ok_or(SetupReviewStartError::Unbound)?;
    let operation = OriginalOperation::SetupListing {
        paired: selected.core_profile.is_some(),
        active: matches!(&launch, SetupWorkerLaunch::RegisteredListing(lease)
            if lease.state().presents_active(include_source_additions)),
        include_source_additions,
    };
    let outcome = prepare_original_component(app.clone(), selected, operation, launch)
        .map_err(SetupReviewStartError::Worker)?
        .result()
        .await;
    Ok(outcome)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn setup_listing_for_panel(
    outcome: Outcome,
    include_source_additions: bool,
) -> Result<NativeSetupListing, DetachedFailure> {
    use crate::native_worker_failure::{IntegrationFailure, SourceRecord};
    use serde_json::Value;

    let value = match outcome {
        // The HTTP read still renders unported branches. A denial or an
        // uncertain native cleanup cannot select another owner.
        Err(DetachedFailure::Execution {
            stage: Stage::Review,
            source: SourceRecord::Integration(IntegrationFailure::ReviewNotBound(_)),
        }) => return Ok(NativeSetupListing::Http),
        Err(failure) if include_source_additions => {
            let Some(message) = source_additions_rejection(&failure) else {
                return Err(failure);
            };
            return Ok(NativeSetupListing::Rejected { message });
        }
        outcome => outcome?,
    };
    if let Value::Object(mut fields) = value {
        let count = fields.len();
        let listing = fields.remove("listing").or_else(|| {
            include_source_additions
                .then(|| fields.remove("unpaired_registered_listing"))
                .flatten()
        });
        if let (1, Some(Value::String(listing))) = (count, listing) {
            if !listing.is_empty() && listing.len() <= crate::native_setup_review::MAX_LISTING_BYTES
            {
                return Ok(NativeSetupListing::Native { listing });
            }
        }
    }
    Err(DetachedFailure::integration(
        IntegrationFailure::InvalidValueResult,
    ))
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn source_additions_rejection(failure: &DetachedFailure) -> Option<&'static str> {
    use crate::native_worker_failure::{ReviewSourceRecord, SourceRecord};

    let DetachedFailure::Execution {
        stage: Stage::Review,
        source: SourceRecord::Review(reason),
    } = failure
    else {
        return None;
    };
    match reason {
        ReviewSourceRecord::Original(error)
            if error.class == "core_runtime.profile_definition_store_v4.ProfileDefinitionStoreConflict" =>
        {
            Some("The saved Profile has changed since its active version. Review the saved Profile before activating it.")
        }
        ReviewSourceRecord::ActualDenied { message, .. }
        | ReviewSourceRecord::ResolutionDenied { message, .. } => [
            "source update requires an active Profile",
            "source update requires the active Profile",
            "source update requires a registered Profile",
            "source update requires reconfirmation",
            "source update conflicts with the registered Profile",
            "Profile publication recovery failed closed",
        ]
        .into_iter()
        .find(|known| *known == message),
        _ => None,
    }
}

#[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
#[test]
fn setup_panel_read_accepts_listing_only_and_explicit_compatibility() {
    use crate::native_worker_failure::{IntegrationFailure, SourceRecord};
    use serde_json::json;
    use tobkiri_harness_native::BootstrapReviewReachpoint;

    let listing = "{ \"state\": \"review_required\" }";
    for source_additions in [false, true] {
        let outcome = Ok(json!({"recovered_registered_source_additions": source_additions}));
        let recovered = setup_read_recovered(&outcome);
        assert_eq!(recovered, Some(source_additions));
        assert_eq!(
            additions_after_setup_recovery(true, recovered),
            !source_additions
        );
        assert!(!additions_after_setup_recovery(false, recovered));
    }
    for unsolicited in [
        json!({"setup_decision": "published", "data": null}),
        json!({"setup_decision": "recovered", "data": null}),
        json!({"recovered_registered_source_additions": "true"}),
        json!({"recovered_registered_source_additions": true, "listing": listing}),
    ] {
        assert_eq!(setup_read_recovered(&Ok(unsolicited)), None);
    }
    let compatibility = || Ok(json!({"unpaired_registered_listing": listing}));
    assert!(setup_listing_for_panel(compatibility(), false).is_err());
    assert_eq!(
        setup_listing_for_panel(compatibility(), true).unwrap(),
        NativeSetupListing::Native {
            listing: listing.into()
        }
    );
    let result = json!({"listing": listing});
    assert_eq!(
        setup_listing_for_panel(Ok(result.clone()), false).unwrap(),
        NativeSetupListing::Native {
            listing: listing.into()
        }
    );
    for invalid in [
        json!({"listing": ""}),
        json!({"listing": {"state": "review_required"}}),
        json!({"listing": listing, "candidate": "private"}),
        json!({"listing": "x".repeat(crate::native_setup_review::MAX_LISTING_BYTES + 1)}),
    ] {
        assert!(setup_listing_for_panel(Ok(invalid), false).is_err());
    }
    let unsupported = DetachedFailure::Execution {
        stage: Stage::Review,
        source: SourceRecord::Integration(IntegrationFailure::ReviewNotBound(
            BootstrapReviewReachpoint::ActiveCandidateOptionalReceiptsNotBound,
        )),
    };
    assert_eq!(
        setup_listing_for_panel(Err(unsupported), true).unwrap(),
        NativeSetupListing::Http
    );
    let cleanup_failure = crate::native_worker_failure::complete(
        Ok(result),
        Some(DetachedFailure::condition(
            Stage::Finish,
            Condition::NativePanic,
        )),
        true,
    );
    assert!(setup_listing_for_panel(cleanup_failure, false).is_err());
}

#[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
#[test]
fn source_additions_listing_projects_only_known_review_denials() {
    use crate::native_worker_failure::{ReviewHostCause, ReviewSourceRecord, SourceRecord};
    use serde_json::json;

    let denied = |stage, message: &str| DetachedFailure::Execution {
        stage,
        source: SourceRecord::Review(ReviewSourceRecord::ActualDenied {
            view: "internal view".into(),
            message: message.into(),
            host_cause: Some(ReviewHostCause::NativeGraph {
                code: "conflict".into(),
                message: "internal cause".into(),
                details: "internal details".into(),
            }),
            suppress_context: true,
        }),
    };
    let conflict = "source update conflicts with the registered Profile";
    let response = setup_listing_for_panel(Err(denied(Stage::Review, conflict)), true).unwrap();
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({"source": "rejected", "message": conflict})
    );
    assert!(setup_listing_for_panel(Err(denied(Stage::Review, conflict)), false).is_err());
    assert!(setup_listing_for_panel(Err(denied(Stage::Operation, conflict)), true).is_err());
    assert!(setup_listing_for_panel(Err(denied(Stage::Review, "internal message")), true).is_err());
    let mut conflict_error = OriginalAuthorityError::unavailable();
    conflict_error.class =
        "core_runtime.profile_definition_store_v4.ProfileDefinitionStoreConflict";
    let changed = setup_listing_for_panel(
        Err(DetachedFailure::Execution {
            stage: Stage::Review,
            source: SourceRecord::Review(ReviewSourceRecord::Original(conflict_error)),
        }),
        true,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(changed).unwrap(),
        json!({
            "source": "rejected",
            "message": "The saved Profile has changed since its active version. Review the saved Profile before activating it."
        })
    );
    let cleanup_failure = crate::native_worker_failure::complete(
        Err(denied(Stage::Review, conflict)),
        Some(DetachedFailure::condition(
            Stage::Finish,
            Condition::NativePanic,
        )),
        true,
    );
    assert!(setup_listing_for_panel(cleanup_failure, true).is_err());
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
struct LiveSetupListener {
    kernel: Arc<Mutex<crate::kernel_manager::KernelManager>>,
    launch: NativeSetupLaunch,
    port: u16,
    pid: u32,
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
impl LiveSetupListener {
    async fn verify(&self) -> Result<(), SetupReviewStartError> {
        let launch = self.launch.clone();
        let (pid, port) = (self.pid, self.port);
        tauri::async_runtime::spawn_blocking(move || {
            crate::kernel_manager::verify_native_setup_listener(&launch, pid, port)
        })
        .await
        .map_err(|_| SetupReviewStartError::Kernel)?
        .map_err(|_| SetupReviewStartError::Kernel)
    }
}

/// Review the existing Profile, publish the approval, and request a supervised
/// restart of the same managed Kernel after publication and worker cleanup.
/// A `Published` completion includes acceptance by the restart supervisor.
#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
pub(crate) async fn prepare_setup_review(
    app: &AppHandle,
) -> Result<SetupReviewCompletion, SetupReviewStartError> {
    let live = live_setup_listener(app).await?;
    let launch = SetupWorkerLaunch::FirstSetup(live.launch.clone());
    let confirmed = confirm_setup_candidate(
        app,
        live.port,
        &launch,
        tobkiri_harness_native::BootstrapReviewOptions::default(),
        None,
    )
    .await?;
    live.verify().await?;
    publish_setup_confirmation(app, &live.kernel, launch, confirmed).await
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) async fn prepare_registered_setup_review(
    app: &AppHandle,
    config: &crate::AppConfig,
    kernel: &Arc<Mutex<crate::kernel_manager::KernelManager>>,
    expected_confirmation: &str,
) -> Result<SetupReviewCompletion, SetupReviewStartError> {
    let Some(capture) = capture_registered_listing_launch(config, kernel, false).await? else {
        return Err(SetupReviewStartError::Kernel);
    };
    let launch = SetupWorkerLaunch::RegisteredReview(capture.clone());
    let confirmed = match confirm_setup_candidate(
        app,
        config.kernel_port,
        &launch,
        registered_review_options(),
        Some(expected_confirmation),
    )
    .await
    {
        Ok(confirmed) => confirmed,
        Err(SetupReviewStartError::RecoveredRegistered { source_additions }) => {
            restart_recovered_registered_setup(config, kernel, &capture).await?;
            return if source_additions {
                Ok(SetupReviewCompletion::Published)
            } else {
                Err(SetupReviewStartError::Kernel)
            };
        }
        Err(error) => return Err(error),
    };
    if !capture_registered_listing_launch(config, kernel, false)
        .await?
        .is_some_and(|current| capture.same_capture(&current))
    {
        return Err(SetupReviewStartError::Kernel);
    }
    publish_setup_confirmation(app, kernel, launch, confirmed).await
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn registered_review_options() -> tobkiri_harness_native::BootstrapReviewOptions {
    tobkiri_harness_native::BootstrapReviewOptions {
        include_source_additions: true,
        ..Default::default()
    }
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
async fn confirm_setup_candidate(
    app: &AppHandle,
    port: u16,
    launch: &SetupWorkerLaunch,
    options: tobkiri_harness_native::BootstrapReviewOptions,
    expected_confirmation: Option<&str>,
) -> Result<ConfirmedSetup, SetupReviewStartError> {
    use crate::native_setup_review::owner::SetupReviewWindowState;
    let window = app
        .get_webview_window("main")
        .ok_or(SetupReviewStartError::Window)?;
    let state = app
        .try_state::<SetupReviewWindowState>()
        .ok_or(SetupReviewStartError::Window)?;
    let selected = selected_setup_component::open(app)
        .map_err(SetupReviewStartError::Component)?
        .ok_or(SetupReviewStartError::Unbound)?;
    #[cfg(not(feature = "native-first-setup"))]
    if selected.core_profile.is_some() {
        return Err(SetupReviewStartError::Unbound);
    }
    #[cfg(feature = "native-first-setup")]
    let core_bundle = selected.core_profile.clone();
    let owner = state
        .begin(window, port)
        .await
        .map_err(|_| SetupReviewStartError::Window)?;
    #[cfg(feature = "native-first-setup")]
    let listing_operation = if core_bundle.is_some() {
        OriginalOperation::PairedReviewListing(options.clone())
    } else {
        OriginalOperation::ReviewListing(options.clone())
    };
    #[cfg(not(feature = "native-first-setup"))]
    let listing_operation = OriginalOperation::ReviewListing(options.clone());
    let job = SetupReviewJob {
        job: prepare_original_component(app.clone(), selected, listing_operation, launch.clone())
            .map_err(SetupReviewStartError::Worker)?,
        #[cfg(feature = "native-first-setup")]
        registered_capture: launch.registered_capture().cloned(),
    };
    #[cfg(feature = "native-first-setup")]
    let confirmed = if let Some(bundle) = core_bundle {
        let outcome = job.job.result().await;
        if let Some(source_additions) =
            setup_read_recovered(&outcome).filter(|_| job.registered_capture.is_some())
        {
            return Err(SetupReviewStartError::RecoveredRegistered { source_additions });
        }
        let (listing, candidate) = setup_review_data(outcome, expected_confirmation)
            .map_err(SetupReviewStartError::Worker)?;
        paired_setup::prepare(
            app.clone(),
            launch.clone(),
            bundle,
            owner,
            paired_setup::SetupCandidate {
                listing: crate::native_setup_review::SetupReviewListing::new(listing),
                candidate,
                options,
                registered_capture: job.registered_capture,
            },
        )
        .await
        .map_err(SetupReviewStartError::Paired)?
    } else {
        job.confirm(owner, options, expected_confirmation)
            .await
            .map_err(SetupReviewStartError::Review)?
    };
    #[cfg(not(feature = "native-first-setup"))]
    let confirmed = job
        .confirm(owner, options, expected_confirmation)
        .await
        .map_err(SetupReviewStartError::Review)?;
    Ok(confirmed)
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
async fn publish_setup_confirmation(
    app: &AppHandle,
    kernel: &Arc<Mutex<crate::kernel_manager::KernelManager>>,
    launch: SetupWorkerLaunch,
    confirmed: ConfirmedSetup,
) -> Result<SetupReviewCompletion, SetupReviewStartError> {
    let selected = selected_setup_component::open(app)
        .map_err(SetupReviewStartError::Component)?
        .ok_or(SetupReviewStartError::Unbound)?;
    let current = {
        let mut manager = kernel.lock().map_err(|_| SetupReviewStartError::Kernel)?;
        match &launch {
            SetupWorkerLaunch::FirstSetup(launch) => {
                launch.is_live() && manager.is_current_launch_generation(launch.generation())
            }
            #[cfg(feature = "native-first-setup")]
            SetupWorkerLaunch::RegisteredReview(launch) => {
                manager.is_current_registered_setup_capture(launch)
            }
            #[cfg(feature = "native-first-setup")]
            SetupWorkerLaunch::RegisteredListing(_) => false,
        }
    };
    if !current {
        return Err(SetupReviewStartError::Kernel);
    }
    let outcome = prepare_original_component(
        app.clone(),
        selected,
        OriginalOperation::ConfirmSetup(confirmed),
        launch.clone(),
    )
    .map_err(SetupReviewStartError::Worker)?
    .result()
    .await;
    let result = setup_activation_result(outcome).map_err(SetupReviewStartError::Activation)?;
    if matches!(result, SetupReviewCompletion::Published) {
        let kernel = kernel.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut kernel = kernel
                .lock()
                .map_err(|_| anyhow::anyhow!("Kernel manager lock failed"))?;
            match launch {
                SetupWorkerLaunch::FirstSetup(launch) => {
                    kernel.request_native_setup_restart(launch.generation())
                }
                #[cfg(feature = "native-first-setup")]
                SetupWorkerLaunch::RegisteredReview(launch) => {
                    kernel.request_registered_setup_restart(&launch)
                }
                #[cfg(feature = "native-first-setup")]
                SetupWorkerLaunch::RegisteredListing(_) => {
                    anyhow::bail!("The Setup listing cannot request a restart")
                }
            }
        })
        .await
        .map_err(|error| SetupReviewStartError::Restart(error.into()))?
        .map_err(SetupReviewStartError::Restart)?;
    }
    Ok(result)
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
async fn live_setup_listener(app: &AppHandle) -> Result<LiveSetupListener, SetupReviewStartError> {
    use crate::kernel_manager::KernelManager;
    let kernel = app
        .try_state::<Arc<Mutex<KernelManager>>>()
        .ok_or(SetupReviewStartError::Kernel)?
        .inner()
        .clone();
    let (launch, pid) = {
        let mut manager = kernel.lock().map_err(|_| SetupReviewStartError::Kernel)?;
        let launch = manager
            .native_setup_launch()
            .ok_or(SetupReviewStartError::Kernel)?;
        let pid = manager.current_pid().ok_or(SetupReviewStartError::Kernel)?;
        (launch, pid)
    };
    let port = app
        .try_state::<crate::AppConfig>()
        .ok_or(SetupReviewStartError::Window)?
        .kernel_port;
    let listener = LiveSetupListener {
        kernel,
        launch,
        port,
        pid,
    };
    listener.verify().await?;
    Ok(listener)
}

#[cfg(all(target_os = "macos", feature = "native-setup-review"))]
pub(crate) enum SetupReviewStartError {
    Kernel,
    Window,
    Unbound,
    Component(anyhow::Error),
    Worker(DetachedFailure),
    Review(SetupReviewDisplayError),
    #[cfg(feature = "native-first-setup")]
    Paired(DetachedFailure),
    #[cfg(feature = "native-first-setup")]
    RecoveredRegistered {
        source_additions: bool,
    },
    // After dispatch, a failure can occur following a durable write.
    Activation(DetachedFailure),
    // Publication succeeded. The client can only recover by reading state.
    Restart(anyhow::Error),
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn setup_worker_accepts(
    launch: &SetupWorkerLaunch,
    operation: &dispatch::AdmittedOperation,
    paired_core: bool,
) -> bool {
    match (launch, operation) {
        (
            SetupWorkerLaunch::RegisteredListing(lease),
            dispatch::AdmittedOperation::SetupListing {
                active,
                include_source_additions,
                ..
            },
        ) => *active == lease.state().presents_active(*include_source_additions),
        (
            SetupWorkerLaunch::RegisteredReview(_),
            dispatch::AdmittedOperation::ReviewListing(options, paired),
        ) => *paired == paired_core && *options == registered_review_options(),
        (
            SetupWorkerLaunch::RegisteredReview(lease),
            dispatch::AdmittedOperation::ConfirmSetup(input),
        ) => {
            input.core_save.is_some() == paired_core
                && input.options == registered_review_options()
                && input
                    .registered_capture
                    .as_ref()
                    .is_some_and(|original| lease.same_capture(original))
        }
        (SetupWorkerLaunch::RegisteredListing(_) | SetupWorkerLaunch::RegisteredReview(_), _)
        | (_, dispatch::AdmittedOperation::SetupListing { active: true, .. })
        | (
            _,
            dispatch::AdmittedOperation::SetupListing {
                include_source_additions: true,
                ..
            },
        ) => false,
        (SetupWorkerLaunch::FirstSetup(_), dispatch::AdmittedOperation::ConfirmSetup(input)) => {
            input.registered_capture.is_none() && !input.options.include_source_additions
        }
        _ => true,
    }
}

#[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
#[test]
fn registered_confirmation_requires_the_review_capture_and_matching_pair() {
    use crate::kernel_manager::RegisteredSetupListingLaunch;
    use crate::native_setup_review::{SetupReviewConfirmation, SetupReviewListing};
    use dispatch::AdmittedOperation;

    let capture = RegisteredSetupListingLaunch::fixture();
    let reader = SetupWorkerLaunch::RegisteredListing(capture.clone());
    let review = SetupWorkerLaunch::RegisteredReview(capture.clone());
    let listing = AdmittedOperation::SetupListing {
        paired: false,
        active: false,
        include_source_additions: true,
    };
    let display = AdmittedOperation::ReviewListing(registered_review_options(), false);
    assert!(setup_worker_accepts(&reader, &listing, false));
    assert!(!setup_worker_accepts(&reader, &display, false));
    assert!(setup_worker_accepts(&review, &display, false));
    assert!(!setup_worker_accepts(&review, &display, true));
    let paired = AdmittedOperation::ReviewListing(registered_review_options(), true);
    assert!(!setup_worker_accepts(&review, &paired, false));
    assert!(setup_worker_accepts(&review, &paired, true));
    let plain = AdmittedOperation::ReviewListing(Default::default(), false);
    assert!(!setup_worker_accepts(&review, &plain, false));

    let confirm = |registered_capture, core_save| {
        AdmittedOperation::ConfirmSetup(ConfirmedSetup {
            listing: SetupReviewListing::new(String::new()),
            candidate: String::new(),
            gesture: SetupReviewConfirmation::fixture(),
            options: registered_review_options(),
            core_save,
            registered_capture,
        })
    };
    let exact = confirm(Some(capture.clone()), None);
    assert!(setup_worker_accepts(&review, &exact, false));
    assert!(!setup_worker_accepts(&review, &exact, true));
    assert!(!setup_worker_accepts(&reader, &exact, false));
    assert!(!setup_worker_accepts(&review, &confirm(None, None), false));
    let other = confirm(Some(RegisteredSetupListingLaunch::fixture()), None);
    assert!(!setup_worker_accepts(&review, &other, false));
    let target = tobkiri_harness_native::CoreSetupSave {
        profile_id: tobkiri_core::ids::ProfileId::parse("profile-fixture").unwrap(),
        operation: tobkiri_gate::GrantId::parse(&format!("grant_{}", "a".repeat(64))).unwrap(),
        revision: Digest::hash(b"paired Setup Profile revision"),
        plan_digest: Digest::hash(b"paired Setup Profile plan"),
        security_epoch: 2,
    };
    let exact_paired = confirm(Some(capture), Some(target));
    assert!(setup_worker_accepts(&review, &exact_paired, true));
    assert!(!setup_worker_accepts(&review, &exact_paired, false));
    assert!(!setup_worker_accepts(&reader, &exact_paired, true));
}

/// Execute only the current closed bound subset. No caller receives Bootstrap,
/// its DATA budget, a funded buffer, or a function argument borrowing them.
fn prepare_original_component(
    app: AppHandle,
    selected: SelectedOriginalComponent,
    operation: OriginalOperation,
    launch: SetupWorkerLaunch,
) -> std::result::Result<OriginalComponentJob, DetachedFailure> {
    // An unbound operation is an integration failure before owner/Engine/IO,
    // not a fabricated domain denial or a partial successful execution.
    let operation = operation.admit()?;
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    if !setup_worker_accepts(&launch, &operation, selected.core_profile.is_some()) {
        return Err(DetachedFailure::integration(
            crate::native_worker_failure::IntegrationFailure::InvalidValueResult,
        ));
    }
    let state = app
        .try_state::<NativeRuntimeState>()
        .ok_or_else(|| {
            DetachedFailure::condition(Stage::Admission, Condition::RuntimeStateMissing)
        })?
        .inner()
        .clone();
    let (send, result) = tokio::sync::oneshot::channel();
    let runtime = state.clone();
    let lifecycle = state.0.jobs.clone();
    let join = state
        .0
        .jobs
        .spawn_joinable(move |job| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                tauri::async_runtime::block_on(run_original_job(
                    runtime, app, job, selected, operation, launch,
                ))
            }));
            let (result, cleanup_verified) = match outcome {
                Ok(outcome) => outcome,
                Err(_) => (
                    Err(DetachedFailure::condition(
                        Stage::Operation,
                        Condition::NativePanic,
                    )),
                    false,
                ),
            };
            if !cleanup_verified {
                lifecycle.cleanup_failed();
            }
            if result.is_err() {
                log::error!("Native preparation failed; detached structured failure returned");
            }
            let _ = send.send(result);
            WorkerExit { cleanup_verified }
        })
        .map_err(|error| Detachment::new(None).native(&error, Stage::Admission))?;
    Ok(OriginalComponentJob { join, result })
}

pub(super) async fn caught<F: Future>(future: F) -> std::result::Result<F::Output, &'static str> {
    let mut future = std::pin::pin!(future);
    poll_fn(
        |context| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(context))) {
            Ok(value) => value.map(Ok),
            Err(_) => Poll::Ready(Err("native operation panicked")),
        },
    )
    .await
}

async fn run_original_job(
    runtime: NativeRuntimeState,
    app: AppHandle,
    job: JobTicket,
    selected: SelectedOriginalComponent,
    operation: dispatch::AdmittedOperation,
    launch: SetupWorkerLaunch,
) -> (Outcome, bool) {
    let SelectedOriginalComponent {
        artifact,
        expected,
        index,
        profile_schemas,
        catalog_delivery,
        #[cfg(all(target_os = "macos", feature = "native-setup-review"))]
        core_profile,
    } = selected;
    // No Store/IO exists during these synchronous stages. Owner creation is
    // already represented by the registered worker before reaching this code.
    let mut stage = Stage::Owner;
    let review = operation.uses_review();
    let prepared = catch_unwind(AssertUnwindSafe(|| -> Result<_> {
        let invocation = runtime.begin(&app, &job)?;
        let parent = job.attach_invocation(&invocation)?;
        let source =
            OriginalBootstrapInputs::new(app, job.source_custody()?, &invocation, Some(launch))?;
        source.check_live()?;
        #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
        if let dispatch::AdmittedOperation::ConfirmSetup(input) = &operation {
            anyhow::ensure!(
                core_profile.is_some() == input.core_save.is_some(),
                "Core Setup save does not match the bound component"
            );
            if let Some(save) = &input.core_save {
                stage = Stage::Review;
                runtime.verify_paired_save(&job, save)?;
            }
        }
        #[cfg(all(target_os = "macos", feature = "native-setup-review"))]
        if review {
            if let Some((profile, root)) = core_profile {
                stage = Stage::Review;
                profile.verify(&root, &invocation, &parent)?;
                source.check_live()?;
            }
        }
        // Pre-admit the existing uncertain-IO ledger record before old-state
        // IO. Only actual source/unfinished IO can move into that ledger.
        let retention = if review {
            Some(invocation.control().reserve(
                tobkiri_gate::ControlKind::Registration,
                (2 * std::mem::size_of::<authority::Retained>() + 1024) as u64,
            )?)
        } else {
            None
        };
        stage = Stage::EngineCompile;
        let prepared = NativeComponentPreparation::new_with_cancellation_parent(
            invocation.clone(),
            source.clone(),
            &parent,
        )?
        .compile(artifact, &expected)?;
        Ok((prepared, source, invocation, parent, retention))
    }));
    let mut detachment = Detachment::new(job.invocation());
    let prepared = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            let detached = detachment.native(&error, stage);
            drop(error);
            return (Err(detached), true);
        }
        Err(_) => {
            return (
                Err(DetachedFailure::condition(stage, Condition::NativePanic)),
                true,
            );
        }
    };
    let (prepared, source, invocation, cancellation, retention) = prepared;
    let initialize =
        prepared.initialize_with_setup_catalog(index, profile_schemas, catalog_delivery);
    let runner = match caught(initialize).await {
        Ok(Ok(Ok(runner))) => runner,
        Ok(Ok(Err(domain))) => {
            let detached = detachment.domain_data(&domain);
            drop(domain);
            return (Err(detached), true);
        }
        Ok(Err(error)) => {
            let clean = crate::native_worker_failure::initialization_cleanup_verified(&error);
            let detached = detachment.native(&error, Stage::Initialize);
            drop(error);
            return (Err(detached), clean);
        }
        Err(_) => {
            return (
                Err(DetachedFailure::condition(
                    Stage::Initialize,
                    Condition::NativePanic,
                )),
                false,
            );
        }
    };
    let (outcome, clean, uncertain) = finish_bound_job(
        runner,
        operation,
        &job,
        &runtime.0.jobs,
        &mut detachment,
        #[cfg(test)]
        None,
    )
    .await;
    if let Some(cleanup) = uncertain {
        runtime
            .0
            .retained_authority
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(authority::Retained::new(
                cleanup,
                source,
                invocation,
                cancellation,
                retention.expect("review IO retention was pre-admitted"),
            ));
    }
    drop(detachment);
    (outcome, clean)
}

// The result and its optional test signal have a single destruction order.
struct DispatchResult {
    result: std::result::Result<dispatch::DispatchOutput, dispatch::Failed>,
    // Field order makes this signal follow destruction of the actual result,
    // including every owned cause/context, rather than merely marking a branch.
    #[cfg(test)]
    _drop_probe: Option<DispatchResultDropProbe>,
}
#[cfg(test)]
struct DispatchResultDropProbe(Arc<AtomicBool>);
#[cfg(test)]
impl Drop for DispatchResultDropProbe {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Same owning worker in production and component tests. This function takes
/// a finite admitted operation, never arbitrary callback code.
async fn finish_bound_job<S: BootstrapInputOwner + tobkiri_harness_native::BootstrapReviewOwner>(
    mut runner: NativeBootstrap<S>,
    operation: dispatch::AdmittedOperation,
    job: &JobTicket,
    jobs: &Jobs,
    detachment: &mut Detachment,
    #[cfg(test)] result_dropped: Option<Arc<AtomicBool>>,
) -> (
    Outcome,
    bool,
    Option<tobkiri_harness_native::OriginalAuthorityCleanup>,
) {
    // Bootstrap stays outside the caught future and is always consumed by
    // actual finish, even when dispatch polling panics or returns an error.
    let mut result = Some(DispatchResult {
        result: caught(dispatch::execute(&mut runner, operation))
            .await
            .unwrap_or_else(|_| Err(dispatch::Failed::panic())),
        #[cfg(test)]
        _drop_probe: result_dropped.map(DispatchResultDropProbe),
    });
    let actual = &result.as_ref().expect("live dispatch result").result;
    let release_review = matches!(actual, Err(error) if error.owns_review_diagnostics());
    // Detachment owns every projected byte; it leaves no borrowed message,
    // cause or context, including when projection itself fails partway.
    let original = match actual {
        Ok(observations) => observations.detach(detachment),
        Err(error) => Err(error.detach(detachment)),
    };
    if release_review {
        // Review's diagnostic reservation belongs to runner.review. Destroy
        // its owned diagnostics BEFORE finish consumes that reservation. FD,
        // source, close receipt and uncertain cleanup remain solely in runner.
        drop(result.take());
    }
    let uncertain = runner.original_review_uncertain_cleanup();
    let cleanup = caught(runner.finish()).await;
    let cleanup_error = match &cleanup {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(detachment.native(error, Stage::Finish)),
        Err(_) => Some(DetachedFailure::condition(
            Stage::Finish,
            Condition::NativePanic,
        )),
    };
    // Getter/CoreBuffer results keep their own funding through physical finish.
    // The owned Review diagnostics have already died under their live Read.
    drop(result);
    drop(cleanup);
    // A whole recovery scope may have been OPEN when this handle was sampled
    // before finish. Retain source/invocation only for the actual remaining
    // uncertain IO after Store/Join/journal close, never for detached DATA.
    let uncertain = uncertain.filter(|cleanup| !cleanup.is_verified());
    let permitted = original.is_err() || job.ensure_accepting(jobs).is_ok();
    let clean = cleanup_error.is_none();
    let output = crate::native_worker_failure::complete(original, cleanup_error, permitted);
    (output, clean, uncertain)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{sync::atomic::Ordering, time::Duration};

    #[tokio::test]
    async fn setup_result_waits_for_the_original_worker_after_output() {
        for expected in [
            Ok(serde_json::json!({"setup_decision": "published", "data": null})),
            Err(DetachedFailure::condition(
                Stage::Review,
                Condition::NativePanic,
            )),
        ] {
            let published = expected.is_ok();
            let jobs = Jobs::new(Arc::new(AtomicBool::new(false)));
            let (send, result) = tokio::sync::oneshot::channel();
            let (sent, wait_for_send) = tokio::sync::oneshot::channel();
            let (release, wait_for_release) = std::sync::mpsc::channel();
            let join = jobs
                .spawn_joinable(move |_| {
                    send.send(expected).unwrap();
                    sent.send(()).unwrap();
                    wait_for_release.recv().unwrap();
                    WorkerExit {
                        cleanup_verified: true,
                    }
                })
                .unwrap();
            wait_for_send.await.unwrap();
            let mut outcome = Box::pin(OriginalComponentJob { join, result }.result());
            let premature = tokio::time::timeout(Duration::from_millis(25), &mut outcome).await;
            release.send(()).unwrap();
            assert!(premature.is_err());
            let result = outcome.await;
            if published {
                assert_eq!(result.unwrap()["setup_decision"], "published");
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn original_shutdown_flag_refuses_new_jobs_with_an_already_open_owner() {
        let root = std::env::temp_dir().join(format!(
            "tobkiri-existing-native-owner-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = NativeRuntimeState::new(shutdown.clone());
        *state.0.owner.lock().unwrap() =
            OwnedRuntime::Native(RuntimeOwner::open(root.join("core")).unwrap());
        shutdown.store(true, Ordering::SeqCst);
        assert!(state
            .0
            .jobs
            .spawn(|_| panic!("existing owner bypassed original shutdown"))
            .is_err());
        state
            .stop_until(Instant::now() + Duration::from_secs(20))
            .unwrap();
        assert!(matches!(
            *state.0.owner.lock().unwrap(),
            OwnedRuntime::Closed
        ));
        state.stop_until(Instant::now()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

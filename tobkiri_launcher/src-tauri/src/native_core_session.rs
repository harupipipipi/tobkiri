//! Own the Core Session of the admitted ordinary Shell.

use anyhow::{anyhow, ensure, Context, Result};
use std::{
    collections::BTreeMap,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{mpsc, Arc, Weak},
    time::{Duration, Instant},
};
use tauri::AppHandle;
use tobkiri_core::{
    ids::{PackHash, ProfileId, ShapeRef, UiSessionId},
    ApprovalAnswer, ApprovalPrompt, CanonValue, CoreBuffer, CoreError, HostError, HostIo,
    NativeArtifactError, NativeSetupInvocation, TrustedPrompt, UiEmbed, VerifiedSourceBytes,
};
use tobkiri_gate::{CapacityKind, ControlKind, CoreCancellation};
use tobkiri_launcher_core_host::{CancellationToken, LauncherCore, TransportTickets, UiFrame};

use super::{
    panel_assets::capture_core_startup_frontend, AdmittedCorePresentation, JobTicket,
    NativeRuntimeState, WorkerExit,
};
use crate::{native_core_approval::CoreApprovalPresenter, preparation_budget};

const HARNESS_UI_PACK: &str = "local.tobkiri-harness-ui";
const HARNESS_UI_ENTRY: &str = "ui/shell.html";
const RETIREMENT_POLL: Duration = Duration::from_millis(200);
#[derive(Clone, Copy)]
pub(super) enum ShellRegistryRead<'a> {
    ProviderSettings,
    ModelSettings,
    ConversationList,
    Conversation { id: &'a str },
}

impl<'a> ShellRegistryRead<'a> {
    fn port(self) -> (&'static str, &'static str) {
        match self {
            Self::ProviderSettings => (
                "local.provider-registry.legacy-source-settings@1.0",
                "connections",
            ),
            Self::ModelSettings => (
                "local.model-registry.legacy-source-settings@1.0",
                "list-models",
            ),
            Self::ConversationList => (
                "local.saved-conversation.legacy-source-list-presentation@1.0",
                "list",
            ),
            Self::Conversation { .. } => ("local.saved-conversation.legacy-source-read@1.0", "get"),
        }
    }

    fn conversation_id(self) -> Option<&'a str> {
        match self {
            Self::Conversation { id } => Some(id),
            _ => None,
        }
    }

    fn rejected(self, error: tobkiri_wasm::LegacyRegistryError) -> anyhow::Error {
        if matches!(error.code(), "unavailable" | "limit-exceeded")
            || matches!(self, Self::ProviderSettings) && error.code() == "invalid"
        {
            return self.legacy_read();
        }
        match self {
            Self::ProviderSettings => NativeArtifactError::ProviderRejected(error).into(),
            Self::ModelSettings => NativeArtifactError::ModelRegistryRejected(error).into(),
            Self::ConversationList | Self::Conversation { .. } => {
                NativeArtifactError::ConversationRegistryRejected(error).into()
            }
        }
    }

    fn legacy_read(self) -> anyhow::Error {
        match self {
            Self::ProviderSettings => super::ProviderSnapshotRequiresLegacyRead.into(),
            Self::ModelSettings => super::ModelRegistryRequiresLegacyRead.into(),
            Self::ConversationList | Self::Conversation { .. } => {
                super::ConversationRegistryRequiresLegacyRead.into()
            }
        }
    }
}

/// Only the tracked worker owns the Session strongly. An approval response
/// cannot keep the Session alive after the physical Shell retires.
pub(super) struct MountedCoreUi {
    launcher: Weak<LauncherCore>,
    frame: UiFrame,
}

impl MountedCoreUi {
    pub(super) fn declares_registry_read(&self, read: ShellRegistryRead<'_>) -> Result<bool> {
        let launcher = self
            .launcher
            .upgrade()
            .context("Core presentation retired")?;
        let (shape, _) = read.port();
        Ok(launcher.declares_shell_ui_port(&self.frame, &shape.parse::<ShapeRef>()?)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_registry(
        &self,
        read: ShellRegistryRead<'_>,
        invocation: &NativeSetupInvocation,
        pack: &PackHash,
        source_profile: &str,
        document: Option<&str>,
        deadline: Instant,
        cancellation: &CoreCancellation,
    ) -> Result<CoreBuffer> {
        let launcher = self
            .launcher
            .upgrade()
            .context("Core presentation retired")?;
        let conversation_id = read.conversation_id();
        // Include the strings, map nodes, and fixed argument metadata.
        let _arguments_funding = invocation.reserve(
            CapacityKind::VfsBuffer,
            (source_profile.len()
                + document.map_or(0, str::len)
                + conversation_id.map_or(0, str::len)
                + 1024) as u64,
        )?;
        let mut arguments = BTreeMap::from([
            (
                "source-profile".into(),
                CanonValue::Str(source_profile.into()),
            ),
            (
                "document".into(),
                document.map_or(CanonValue::Null, |text| CanonValue::Str(text.into())),
            ),
        ]);
        if let Some(id) = conversation_id {
            arguments.insert("conversation-id".into(), CanonValue::Str(id.into()));
        }
        let arguments = CanonValue::Obj(arguments);
        let (shape, operation) = read.port();
        let external = CancellationToken::new();
        let call = launcher.call_shell_ui_value_for_pack(
            &self.frame,
            shape.parse()?,
            operation.parse()?,
            &arguments,
            pack,
            deadline,
            external.clone(),
        );
        tokio::pin!(call);
        let result = tokio::select! {
            biased;
            notification = cancellation.cancelled() => {
                external.cancel();
                // Keep the original Session invocation until physical completion.
                let result = call.await;
                if result.is_ok() {
                    notification?;
                    anyhow::bail!("native Registry caller cancelled before response");
                }
                result
            }
            result = &mut call => result,
        };
        match result {
            Ok(output) => Ok(output),
            Err(CoreError::Step(error)) => {
                if let Some(rejection) =
                    tobkiri_wasm::LegacyRegistryError::from_session_reply(&error)
                {
                    return Err(read.rejected(rejection));
                }
                if error.code == "limit-exceeded"
                    && error.message == "UI arguments exceed the native control bound"
                {
                    return Err(read.legacy_read());
                }
                Err(CoreError::Step(error).into())
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn read_asset(&self, path: &str) -> Result<Option<VerifiedSourceBytes>> {
        let launcher = self
            .launcher
            .upgrade()
            .context("Core presentation retired")?;
        Ok(launcher.frontend_asset(&self.frame, path)?)
    }
}

struct ShellHost {
    approval: CoreApprovalPresenter,
    owner: NativeRuntimeState,
    presentation: Arc<AdmittedCorePresentation>,
    profile: ProfileId,
}

#[async_trait::async_trait]
impl TrustedPrompt for ShellHost {
    async fn prompt_approval(&self, prompt: ApprovalPrompt) -> ApprovalAnswer {
        self.approval.prompt_approval(prompt).await
    }
}

#[async_trait::async_trait]
impl HostIo for ShellHost {
    fn display(&self, _: &str, _: &CanonValue) {}

    async fn terminal_read_line(&self, _: &str) -> Result<String, HostError> {
        Err(HostError("the Harness Shell has no terminal input".into()))
    }

    fn terminal_write(&self, _: &str) {}

    fn embed_ui(&self, request: UiEmbed) -> Result<UiSessionId, HostError> {
        if request.profile != self.profile
            || request.pack.as_str() != HARNESS_UI_PACK
            || !self.owner.core_presentation_is_current(&self.presentation)
        {
            return Err(HostError("the admitted Shell does not own this UI".into()));
        }
        tobkiri_launcher_core_host::startup_ui_embedding(&request.slot, || {
            let nonce = hex::encode(rand::random::<[u8; 16]>());
            UiSessionId::new(format!("frame_{nonce}")).map_err(|error| HostError(error.to_string()))
        })?
    }

    async fn pick_directory(&self, _: &str) -> Option<PathBuf> {
        None
    }
}

pub(super) fn start(
    app: &AppHandle,
    owner: &NativeRuntimeState,
    presentation: Arc<AdmittedCorePresentation>,
    deadline: Instant,
) -> Result<()> {
    let (ready, result) = mpsc::sync_channel(1);
    let handle = app.clone();
    let runtime = owner.clone();
    let generation = presentation.clone();
    let registration = owner.0.jobs.spawn_joinable(move |job| {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            tauri::async_runtime::block_on(supervise(
                &handle,
                &runtime,
                &job,
                &generation,
                deadline,
                &ready,
            ))
        }));
        runtime.clear_core_presentation(&generation);
        match outcome {
            Ok((result, cleanup_verified)) => {
                if let Err(error) = result {
                    let _ = ready.try_send(Err(error));
                }
                WorkerExit { cleanup_verified }
            }
            Err(_) => {
                let _ = ready.try_send(Err(anyhow!("native Core Session worker panicked")));
                WorkerExit {
                    cleanup_verified: false,
                }
            }
        }
    });
    let join = match registration {
        Ok(join) => join,
        Err(error) => {
            owner.clear_core_presentation(&presentation);
            return Err(error);
        }
    };
    let outcome = (|| loop {
        owner.0.jobs.ensure_accepting()?;
        ensure!(
            owner.core_presentation_is_current(&presentation),
            "Shell retired during Core Session startup"
        );
        let timeout = preparation_budget::remaining(deadline)?.min(RETIREMENT_POLL);
        match result.recv_timeout(timeout) {
            Ok(status) => {
                status?;
                preparation_budget::check(deadline)?;
                owner.0.jobs.ensure_accepting()?;
                ensure!(
                    owner.core_presentation_is_current(&presentation),
                    "Shell retired during Core Session publication"
                );
                return Ok(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => return Err(error).context("native Core Session worker is unavailable"),
        }
    })();
    if outcome.is_err() {
        owner.clear_core_presentation(&presentation);
        let _ = join.cancel();
    }
    outcome
}

async fn supervise(
    app: &AppHandle,
    owner: &NativeRuntimeState,
    job: &JobTicket,
    presentation: &Arc<AdmittedCorePresentation>,
    deadline: Instant,
    ready: &mpsc::SyncSender<Result<()>>,
) -> (Result<()>, bool) {
    let prepared = async {
        let invocation = owner.begin(app, job)?;
        let cancellation = job.attach_invocation(&invocation)?;
        let _funding = invocation
            .control()
            .reserve(ControlKind::Registration, 64 * 1024)?;
        // A successor waits for the preceding worker's physical Core close.
        let lifecycle =
            tokio::time::timeout_at(deadline.into(), owner.0.core_session_lifecycle.lock())
                .await
                .context("previous Core Session has not closed")?;
        job.ensure_accepting(&owner.0.jobs)?;
        ensure!(
            owner.core_presentation_is_current(presentation),
            "Shell retired before Core startup"
        );
        owner.verify_core_setup_binding(job, &presentation.setup)?;
        let frontend = capture_core_startup_frontend(
            app,
            &presentation.identity,
            &presentation.catalog,
            deadline,
            invocation.control().clone(),
            presentation,
        )
        .await?;
        let approval = CoreApprovalPresenter::new(
            app.clone(),
            frontend.host.clone(),
            frontend.binding.clone(),
            invocation.control().clone(),
            presentation.clone(),
        )?;
        let core = owner.adopt_core(job, owner.0.setup_core_host.clone())?;
        let launcher = Arc::new(LauncherCore::from_shared_core_with_tickets(
            core,
            TransportTickets::new()?,
        ));
        let host = Arc::new(ShellHost {
            approval,
            owner: owner.clone(),
            presentation: presentation.clone(),
            profile: presentation.setup.profile_start.profile_id.clone(),
        });
        Ok::<_, anyhow::Error>((launcher, host, frontend, cancellation, _funding, lifecycle))
    }
    .await;

    let (launcher, host, frontend, cancellation, _funding, _lifecycle) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return (Err(error), true),
    };
    let result = async {
        let starting = launcher.start_bound_presentation(
            &presentation.setup.profile_start,
            &presentation.activation,
            host,
        );
        tokio::pin!(starting);
        let mut frames = tokio::select! {
            biased;
            _ = wait_for_retirement(owner, presentation, &cancellation) => {
                owner.clear_core_presentation(presentation);
                let _ = starting.await;
                return Err(anyhow!("Shell retired during Core Session startup"));
            }
            () = tokio::time::sleep_until(deadline.into()) => {
                owner.clear_core_presentation(presentation);
                let _ = starting.await;
                return Err(anyhow!("Core Session startup deadline expired"));
            }
            result = &mut starting => result?,
        };
        ensure!(
            frames.len() == 1,
            "Core must expose exactly one Harness startup UI"
        );
        let frame = frames.pop().expect("one verified UI frame");
        launcher.verify_frontend_inventory(&frame, HARNESS_UI_ENTRY, &frontend.assets)?;
        drop(frontend);
        preparation_budget::check(deadline)?;
        job.ensure_accepting(&owner.0.jobs)?;
        ensure!(
            owner.core_presentation_is_current(presentation),
            "Shell retired before Core UI publication"
        );
        presentation
            .mounted_ui
            .set(MountedCoreUi {
                launcher: Arc::downgrade(&launcher),
                frame,
            })
            .map_err(|_| anyhow!("Core UI was already published"))?;
        ready
            .try_send(Ok(()))
            .map_err(|_| anyhow!("Core Session startup waiter retired"))?;
        wait_for_retirement(owner, presentation, &cancellation).await;
        Ok(())
    }
    .await;

    owner.clear_core_presentation(presentation);
    match launcher.shutdown_from_native_owner().await {
        Ok(()) => (result, true),
        Err(error) => {
            log::error!("Harness Core Session physical cleanup failed: {error}");
            (result.and(Err(error.into())), false)
        }
    }
}

async fn wait_for_retirement(
    owner: &NativeRuntimeState,
    presentation: &Arc<AdmittedCorePresentation>,
    cancellation: &CoreCancellation,
) {
    while owner.core_presentation_is_current(presentation) && !cancellation.is_cancelled() {
        tokio::time::sleep(RETIREMENT_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host_contract::ExecutionProfileIdentity, native_shell_process::AdmittedShellProcess,
    };
    use std::{process::Command, sync::atomic::AtomicBool};
    use tobkiri_core::{Digest, ProfileStartBinding};
    use tobkiri_gate::GrantId;

    fn presentation(process: AdmittedShellProcess) -> Arc<AdmittedCorePresentation> {
        let revision = Digest::hash(b"revision");
        let plan = Digest::hash(b"plan");
        Arc::new(AdmittedCorePresentation {
            process,
            setup: super::super::VerifiedSetupCoreBinding {
                profile_start: ProfileStartBinding {
                    profile_id: ProfileId::parse("prof_shell_fixture").unwrap(),
                    head: revision.clone(),
                    plan_digest: plan.clone(),
                    security_epoch: 4,
                },
                operation: GrantId::parse(&format!("grant_{}", "a".repeat(64))).unwrap(),
            },
            identity: ExecutionProfileIdentity::new(
                "defaults",
                revision.to_string(),
                "activation:exact-shell-2026",
                plan.to_string(),
            )
            .unwrap(),
            catalog: Digest::hash(b"catalog").to_string(),
            registry_source: None,
            mounted_ui: std::sync::OnceLock::new(),
            activation: tobkiri_launcher_core_host::CancellationToken::new(),
        })
    }

    #[test]
    fn replacement_retires_only_the_displaced_shell_lease() {
        let owner = NativeRuntimeState::new(Arc::new(AtomicBool::new(false)));
        let process = std::process::id();
        let old = presentation(AdmittedShellProcess::watch_test_process(process).unwrap());
        let new = presentation(AdmittedShellProcess::watch_test_process(process).unwrap());
        owner.publish_core_presentation(old.clone()).unwrap();
        assert!(owner.core_presentation_is_current(&old));
        owner.publish_core_presentation(new.clone()).unwrap();
        assert!(old.activation.is_cancelled());
        assert!(!owner.core_presentation_is_current(&old));
        owner.clear_core_presentation(&old);
        assert!(owner.core_presentation_is_current(&new));
        owner
            .stop_until(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(new.activation.is_cancelled());
        assert!(!owner.core_presentation_is_current(&new));
    }

    #[tokio::test]
    async fn retired_process_wakes_the_idle_session_supervisor() {
        let owner = NativeRuntimeState::new(Arc::new(AtomicBool::new(false)));
        let mut child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let presentation =
            presentation(AdmittedShellProcess::watch_test_process(child.id()).unwrap());
        owner
            .publish_core_presentation(presentation.clone())
            .unwrap();
        let control = tobkiri_gate::CoreControl::default();
        let cancellation = CoreCancellation::new_with_control(&control).unwrap();
        assert!(tokio::time::timeout(
            Duration::from_millis(25),
            wait_for_retirement(&owner, &presentation, &cancellation)
        )
        .await
        .is_err());
        child.kill().unwrap();
        child.wait().unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_retirement(&owner, &presentation, &cancellation),
        )
        .await
        .unwrap();
        assert!(!owner.core_presentation_is_current(&presentation));
    }
}

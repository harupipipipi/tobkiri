//! Capture the current Authority binding for the original Launcher's panel.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Context, Result};
use tauri::{AppHandle, Manager};
use tobkiri_core::{NativeArtifactInspection, NativeSetupInvocation};
use tobkiri_gate::CoreCancellation;
use tobkiri_harness_native::OriginalActiveProfile;
use tobkiri_launcher_panel_auth::PanelAuthBinding;

use crate::{
    defaultspack_authority::{
        require_current_launch_identity, NativeApplicationSources, SignedApplicationResolver,
    },
    host_contract::ExecutionProfileIdentity,
    native_declared_artifacts::collect_for_native_launch,
    native_runtime_jobs::{JobJoin, JobTicket, WorkerExit},
    preparation_budget, AppConfig,
};

use super::{
    launch_metadata::{observe_current_activation, SetupPairCheck},
    NativeRuntimeState,
};

/// Borrow only the already admitted capture worker's resources and lifetime.
pub(super) struct PanelReadContext<'a> {
    pub(super) invocation: &'a NativeSetupInvocation,
    pub(super) cancellation: &'a CoreCancellation,
    runtime: &'a NativeRuntimeState,
    job: &'a JobTicket,
    deadline: Instant,
}

impl PanelReadContext<'_> {
    pub(super) fn check(&self) -> Result<()> {
        preparation_budget::check(self.deadline)?;
        ensure!(
            !self.cancellation.is_cancelled(),
            "native panel read cancelled"
        );
        self.job.ensure_accepting(&self.runtime.0.jobs)?;
        Ok(())
    }
}

/// The waiter can disappear without taking the worker's source or Join.
struct PendingPanelCapture<T> {
    join: Option<JobJoin>,
    receive: mpsc::Receiver<Result<T>>,
}

impl<T> PendingPanelCapture<T> {
    async fn finish(mut self, deadline: Instant) -> Result<T> {
        let join = self
            .join
            .as_ref()
            .expect("pending panel capture owns its Join");
        loop {
            let remaining = preparation_budget::remaining(deadline)?;
            if join.try_join()? {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
        }
        self.join.take();
        preparation_budget::check(deadline)?;
        // The worker may send this before its thread drops the final source.
        // Read only after the Join has proved that cleanup is complete.
        self.receive
            .try_recv()
            .context("native panel capture worker produced no terminal result")?
    }
}

impl<T> Drop for PendingPanelCapture<T> {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.cancel();
        }
    }
}

/// Read the current panel binding from Authority for the admitted Host scope.
///
/// `expected` is supplied by the caller that admitted the Host instance. It is
/// never derived from an HTTP request or browser payload.
pub(crate) async fn read_panel_capture(
    app: &AppHandle,
    expected: &ExecutionProfileIdentity,
    expected_catalog: &str,
    deadline: Instant,
) -> Result<PanelAuthBinding> {
    run_panel_capture(
        app,
        expected,
        expected_catalog,
        deadline,
        async |_, _, binding, _| Ok(binding),
    )
    .await
}

/// Run a read under the current signed activation and its original IO custody.
pub(super) async fn run_panel_capture<T: Send + 'static>(
    app: &AppHandle,
    expected: &ExecutionProfileIdentity,
    expected_catalog: &str,
    deadline: Instant,
    read: impl AsyncFnOnce(
            &mut NativeArtifactInspection<NativeApplicationSources>,
            OriginalActiveProfile,
            PanelAuthBinding,
            PanelReadContext<'_>,
        ) -> Result<T>
        + Send
        + 'static,
) -> Result<T> {
    preparation_budget::check(deadline)?;
    expected.validate()?;
    ensure!(
        expected.activation_id != "activation:bootstrap-template",
        "bootstrap-template identity cannot authorize the native panel"
    );
    ensure!(
        !expected_catalog.is_empty(),
        "native panel catalog revision is unavailable"
    );

    let runtime = app
        .try_state::<NativeRuntimeState>()
        .context("native panel runtime owner is unavailable")?
        .inner()
        .clone();
    let jobs = runtime.0.jobs.clone();
    let app = app.clone();
    let expected = expected.clone();
    let expected_catalog = expected_catalog.to_owned();
    let (send, receive) = mpsc::sync_channel(1);

    let join = jobs.spawn_joinable(move |job| {
        let (result, cleanup_verified) = catch_unwind(AssertUnwindSafe(|| {
            tauri::async_runtime::block_on(collect_panel_capture(
                &app,
                &runtime,
                &job,
                &expected,
                &expected_catalog,
                deadline,
                read,
            ))
        }))
        .unwrap_or_else(|_| (Err(anyhow!("native panel capture worker failed")), false));
        if !cleanup_verified {
            runtime.0.jobs.cleanup_failed();
        }
        let _ = send.send(result);
        WorkerExit { cleanup_verified }
    })?;
    let value = PendingPanelCapture {
        join: Some(join),
        receive,
    }
    .finish(deadline)
    .await?;
    jobs.ensure_accepting()?;
    Ok(value)
}

async fn collect_panel_capture<T>(
    app: &AppHandle,
    runtime: &NativeRuntimeState,
    job: &JobTicket,
    expected: &ExecutionProfileIdentity,
    expected_catalog: &str,
    deadline: Instant,
    read: impl AsyncFnOnce(
        &mut NativeArtifactInspection<NativeApplicationSources>,
        OriginalActiveProfile,
        PanelAuthBinding,
        PanelReadContext<'_>,
    ) -> Result<T>,
) -> (Result<T>, bool) {
    let admitted = (|| {
        preparation_budget::check(deadline)?;
        job.ensure_accepting(&runtime.0.jobs)?;
        let config = app
            .try_state::<AppConfig>()
            .context("native panel configuration is unavailable")?;
        let sources = SignedApplicationResolver::resolve_sources(&config)?;
        let identity = sources.authority().execution_identity()?;
        ensure!(
            identity.matches(expected),
            "current signed application scope differs from the admitted Host"
        );
        ensure!(
            sources.authority().catalog_revision == expected_catalog,
            "current signed application catalog differs from the admitted Host"
        );
        preparation_budget::check(deadline)?;
        let invocation = runtime.begin(app, job)?;
        let cancellation = job.attach_invocation(&invocation)?;
        Ok::<_, anyhow::Error>((config, sources, invocation, cancellation))
    })();

    let (config, sources, invocation, cancellation) = match admitted {
        Ok(admitted) => admitted,
        Err(error) => return (Err(error), true),
    };

    let collection = collect_for_native_launch(
        sources,
        invocation.clone(),
        &cancellation,
        true,
        async |inspection| {
            let (active, cleanup_verified) = observe_current_activation(
                app,
                runtime,
                job,
                &invocation,
                &cancellation,
                inspection,
                deadline,
                SetupPairCheck::Ignore,
            )
            .await;
            let observed = active.and_then(|(active, _)| {
                let active = active.context("current Authority activation is unavailable")?;
                let binding = active.panel_auth_binding(
                    &expected.profile_id,
                    &expected.profile_revision,
                    &expected.activation_id,
                    &expected.plan_digest,
                    expected_catalog,
                )?;
                Ok((active, binding))
            });
            let value = match observed {
                Ok((active, binding)) if cleanup_verified => {
                    let context = PanelReadContext {
                        invocation: &invocation,
                        cancellation: &cancellation,
                        runtime,
                        job,
                        deadline,
                    };
                    read(inspection, active, binding, context).await.map(Some)
                }
                Ok(_) => Err(anyhow!("native panel Authority cleanup is uncertain")),
                Err(error) => Err(error),
            };
            (value, cleanup_verified)
        },
    );
    tokio::pin!(collection);
    let (collected, cleanup_verified) = tokio::select! {
        result = &mut collection => result,
        () = tokio::time::sleep_until(deadline.into()) => {
            cancellation.cancel();
            // Finish inspection and retain its physical resources until cleanup.
            collection.await
        }
    };

    let result = collected.and_then(|(_, _, value)| {
        ensure!(
            cleanup_verified,
            "native panel Authority cleanup is uncertain"
        );
        preparation_budget::check(deadline)?;
        job.ensure_accepting(&runtime.0.jobs)?;
        require_current_launch_identity(&config, expected)?;
        value.context("native panel read did not complete")
    });
    (result, cleanup_verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_runtime_jobs::Jobs;
    use std::sync::{atomic::AtomicBool, Arc};
    use tokio::sync::oneshot;

    fn binding() -> PanelAuthBinding {
        PanelAuthBinding::new(
            "defaults".into(),
            "profile-a".into(),
            "activation:a".into(),
            "plan-a".into(),
            4,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn panel_waiter_delivers_after_worker_join() {
        let jobs = Jobs::new(Arc::new(AtomicBool::new(false)));
        let (send, receive) = mpsc::sync_channel::<Result<PanelAuthBinding>>(1);
        let (started, output_ready) = oneshot::channel();
        let (release, worker) = mpsc::channel();
        let join = jobs
            .spawn_joinable(move |_| {
                send.send(Ok(binding())).unwrap();
                started.send(()).unwrap();
                worker.recv().unwrap();
                WorkerExit {
                    cleanup_verified: true,
                }
            })
            .unwrap();

        output_ready.await.unwrap();
        let pending = PendingPanelCapture {
            join: Some(join),
            receive,
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let waiting = pending.finish(deadline);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        assert_eq!(waiting.await.unwrap(), binding());
        assert!(jobs.ensure_accepting().is_ok());
    }

    #[tokio::test]
    async fn expired_panel_waiter_cancels_without_claiming_worker_cleanup() {
        let jobs = Jobs::new(Arc::new(AtomicBool::new(false)));
        let (send, receive) = mpsc::sync_channel::<Result<PanelAuthBinding>>(1);
        let (started, output_ready) = oneshot::channel();
        let (release, worker) = mpsc::channel();
        let (cancelled, cancellation_seen) = oneshot::channel();
        let owner = jobs.clone();
        let join = jobs
            .spawn_joinable(move |job| {
                let _keep_sender = send;
                started.send(()).unwrap();
                worker.recv().unwrap();
                cancelled
                    .send(job.ensure_accepting(&owner).is_err())
                    .unwrap();
                WorkerExit {
                    cleanup_verified: true,
                }
            })
            .unwrap();

        output_ready.await.unwrap();
        let pending = PendingPanelCapture {
            join: Some(join),
            receive,
        };
        assert!(pending.finish(Instant::now()).await.is_err());
        release.send(()).unwrap();
        assert!(cancellation_seen.await.unwrap());
        assert!(jobs.ensure_accepting().is_ok());
        jobs.drain_until(Instant::now() + Duration::from_secs(3))
            .unwrap();
    }
}

//! The v4 Setup worker owns the Core save until its exact outcome is recorded.

use super::{
    authority, caught, core_setup_profile::CoreSetupProfile, ConfirmedSetup, DetachedFailure,
    Detachment, JobTicket, NativeRuntimeState, OriginalBootstrapInputs, SetupWorkerLaunch, Stage,
    WorkerExit,
};
use crate::kernel_manager::RegisteredSetupListingLaunch;
use crate::native_setup_review::{
    owner::SetupReviewOwner, SetupReviewConfirmation, SetupReviewListing, MAX_LISTING_BYTES,
};
use anyhow::{anyhow, ensure, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tauri::{AppHandle, Manager};
use tobkiri_core::{
    ids::{ProfileId, UiSessionId},
    Core, CoreError, HostError, HostIo, UiEmbed,
};
use tobkiri_gate::{
    ApprovalAnswer, ApprovalPrompt, ApprovalReviewBatch, CapacityKind, ControlKind,
    CoreCancellation, GateError, GrantId, NativeSetupInvocation, TrustedPrompt,
};
use tobkiri_harness_native::{
    BootstrapInputOwner, BootstrapReviewOptions, CoreSetupSave, OriginalSetupCorePair,
    SetupCoreReconciliation,
};
use tobkiri_store::ProfileSaveReceipt;

pub(super) type Bundle = (&'static CoreSetupProfile<'static>, PathBuf);

pub(super) struct SetupCandidate {
    pub(super) listing: SetupReviewListing,
    pub(super) candidate: String,
    pub(super) options: BootstrapReviewOptions,
    pub(super) registered_capture: Option<RegisteredSetupListingLaunch>,
}

impl SetupCandidate {
    pub(super) fn confirmed(
        self,
        gesture: SetupReviewConfirmation,
        core_save: CoreSetupSave,
    ) -> ConfirmedSetup {
        ConfirmedSetup {
            listing: self.listing,
            candidate: self.candidate,
            options: self.options,
            gesture,
            core_save: Some(core_save),
            registered_capture: self.registered_capture,
        }
    }
}

/// The stable Core host, with at most one native Setup review registered by
/// its worker. A stale or unrelated Core request cannot consume its slot.
#[derive(Default)]
pub(super) struct SetupCoreHost(Mutex<Option<Arc<LiveReview>>>);

struct LiveReview {
    owner: SetupReviewOwner,
    listing: SetupReviewListing,
    source: OriginalBootstrapInputs,
    invocation: NativeSetupInvocation,
    cancellation: CoreCancellation,
    state: Mutex<ReviewState>,
}

#[derive(Default)]
enum ReviewState {
    #[default]
    Unbound,
    Ready(GrantId),
    Displaying,
    Confirmed(SetupReviewConfirmation),
}

impl ReviewState {
    fn claim_display(&mut self, operation: &str) -> Result<(), GateError> {
        if !matches!(self, Self::Ready(expected) if expected.as_str() == operation) {
            return Err(GateError::Unavailable);
        }
        *self = Self::Displaying;
        Ok(())
    }
}

struct ReviewRegistration<'a> {
    host: &'a SetupCoreHost,
    request: Arc<LiveReview>,
}

impl Drop for ReviewRegistration<'_> {
    fn drop(&mut self) {
        let mut slot = self
            .host
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, &self.request))
        {
            *slot = None;
        }
    }
}

impl SetupCoreHost {
    fn register(&self, request: LiveReview) -> Result<ReviewRegistration<'_>> {
        let mut slot = self.0.lock().map_err(|_| GateError::Unavailable)?;
        ensure!(slot.is_none(), "A Core Setup review is already pending");
        let request = Arc::new(request);
        *slot = Some(request.clone());
        Ok(ReviewRegistration {
            host: self,
            request,
        })
    }
}

impl LiveReview {
    fn bind(&self, operation: &GrantId) -> Result<(), GateError> {
        let mut state = self.state.lock().map_err(|_| GateError::Unavailable)?;
        if !matches!(*state, ReviewState::Unbound) {
            return Err(GateError::Unavailable);
        }
        *state = ReviewState::Ready(operation.clone());
        Ok(())
    }

    fn begin_display(&self, operation: &str) -> Result<(), GateError> {
        self.state
            .lock()
            .map_err(|_| GateError::Unavailable)?
            .claim_display(operation)
    }

    fn take_confirmation(&self) -> Result<SetupReviewConfirmation> {
        let mut state = self.state.lock().map_err(|_| GateError::Unavailable)?;
        match std::mem::take(&mut *state) {
            ReviewState::Confirmed(gesture) => Ok(gesture),
            _ => Err(GateError::Unavailable.into()),
        }
    }

    async fn confirm(
        &self,
        content: &impl Serialize,
    ) -> Result<SetupReviewConfirmation, GateError> {
        self.source
            .check_live()
            .map_err(|_| GateError::Unavailable)?;
        let deadline = self.invocation.deadline()?;
        if self.cancellation.is_cancelled() || std::time::Instant::now() >= deadline {
            return Err(GateError::Cancelled);
        }
        let remaining = MAX_LISTING_BYTES
            .checked_sub(self.listing.text().len())
            .filter(|bytes| *bytes > 0)
            .ok_or(GateError::Unavailable)?;
        // Raw detail, base64 encoding and the owned native document retain
        // custody until the exact presented view is retired.
        let funding = self.invocation.reserve(
            CapacityKind::VfsBuffer,
            (remaining as u64) * 4 + 1024 * 1024,
        )?;
        let detail = encode_detail(content, remaining)?;
        let combined = self
            .listing
            .with_core_review(detail, Arc::new(funding))
            .map_err(|_| GateError::Unavailable)?;
        let expected = combined
            .core_review_digest()
            .cloned()
            .ok_or(GateError::Unavailable)?;
        let gesture = tokio::select! {
            _ = self.cancellation.cancelled() => return Err(GateError::Cancelled),
            _ = tokio::time::sleep_until(deadline.into()) => return Err(GateError::Deadline),
            result = self.owner.confirm(combined) => result.map_err(|_| GateError::Unavailable)?,
        };
        if gesture.core_review_digest() != Some(&expected) || self.cancellation.is_cancelled() {
            return Err(GateError::Unavailable);
        }
        self.source
            .check_live()
            .map_err(|_| GateError::Unavailable)?;
        Ok(gesture)
    }
}

#[derive(Deserialize)]
struct LiveOperation<'a> {
    format: &'a str,
    save_operation: &'a str,
}

#[derive(Serialize)]
struct ReviewDetails<'a> {
    profile_review: &'a RawValue,
    pending_permissions: Vec<&'a ApprovalPrompt>,
}

struct BoundedDetail {
    data: Vec<u8>,
    limit: usize,
}

impl Write for BoundedDetail {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.data.len() {
            return Err(io::Error::other(
                "Core Setup review exceeds its display limit",
            ));
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_detail(content: &impl Serialize, limit: usize) -> Result<String, GateError> {
    let mut data = Vec::new();
    data.try_reserve_exact(limit)
        .map_err(|_| GateError::Unavailable)?;
    let mut output = BoundedDetail { data, limit };
    serde_json::to_writer_pretty(&mut output, content).map_err(|_| GateError::Unavailable)?;
    String::from_utf8(output.data).map_err(|_| GateError::Unavailable)
}

#[async_trait]
impl TrustedPrompt for SetupCoreHost {
    async fn prompt_approval(&self, _prompt: ApprovalPrompt) -> ApprovalAnswer {
        ApprovalAnswer::Unavailable
    }

    async fn prompt_approval_review(
        &self,
        review: &mut ApprovalReviewBatch<'_>,
    ) -> Result<(), GateError> {
        let context: LiveOperation<'_> =
            serde_json::from_slice(review.content()).map_err(|_| GateError::Unavailable)?;
        if context.format != "tobkiri.native-profile-review/1" {
            return Err(GateError::Unavailable);
        }
        let request = self
            .0
            .lock()
            .map_err(|_| GateError::Unavailable)?
            .clone()
            .ok_or(GateError::Unavailable)?;
        request.begin_display(context.save_operation)?;
        let _prompts = request.invocation.reserve(
            CapacityKind::VfsBuffer,
            (review.items().len() * std::mem::size_of::<&ApprovalPrompt>()) as u64 + 1024,
        )?;
        let details = ReviewDetails {
            profile_review: serde_json::from_slice(review.content())
                .map_err(|_| GateError::Unavailable)?,
            pending_permissions: review.items().map(|item| item.prompt()).collect(),
        };
        let gesture = request.confirm(&details).await?;
        drop(details);
        let count = review.items().len();
        for index in 0..count {
            let id = review
                .item(index)
                .ok_or(GateError::Unavailable)?
                .id()
                .clone();
            review.answer(&id, ApprovalAnswer::Approve)?;
        }
        *request.state.lock().map_err(|_| GateError::Unavailable)? =
            ReviewState::Confirmed(gesture);
        Ok(())
    }
}

// This host is composed for the v4 Setup operation. It handles only the
// one registered grouped review and the corresponding Setup gesture.
#[async_trait]
impl HostIo for SetupCoreHost {
    fn display(&self, _surface: &str, _content: &tobkiri_core::CanonValue) {}
    async fn terminal_read_line(&self, _prompt: &str) -> Result<String, HostError> {
        Err(HostError("Setup does not read terminal input".into()))
    }
    fn terminal_write(&self, _text: &str) {}
    fn embed_ui(&self, _request: UiEmbed) -> Result<UiSessionId, HostError> {
        Err(HostError("Session UI is unavailable during Setup".into()))
    }
    async fn pick_directory(&self, _purpose: &str) -> Option<PathBuf> {
        None
    }
}

pub(super) async fn prepare(
    app: AppHandle,
    launch: SetupWorkerLaunch,
    bundle: Bundle,
    owner: SetupReviewOwner,
    candidate: SetupCandidate,
) -> std::result::Result<ConfirmedSetup, DetachedFailure> {
    let detach = |error: &anyhow::Error| Detachment::new(None).native(error, Stage::Review);
    let runtime = app
        .try_state::<NativeRuntimeState>()
        .ok_or_else(|| detach(&anyhow!("Native Runtime is unavailable")))?
        .inner()
        .clone();
    let jobs = runtime.0.jobs.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    let join = jobs
        .spawn_joinable(move |job| {
            let runtime_jobs = runtime.0.jobs.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tauri::async_runtime::block_on(run_worker(
                    runtime, &job, app, launch, bundle, owner, candidate,
                ))
            }));
            let (result, cleanup_verified) =
                result.unwrap_or_else(|_| (Err(anyhow!("Paired Setup worker panicked")), false));
            if !cleanup_verified {
                runtime_jobs.cleanup_failed();
            }
            let result = result
                .map_err(|error| Detachment::new(job.invocation()).native(&error, Stage::Review));
            let _ = send.send(result);
            WorkerExit { cleanup_verified }
        })
        .map_err(|error| detach(&error.into()))?;
    let confirmed = receive.await.map_err(|error| detach(&error.into()));
    while !join.try_join().map_err(|error| detach(&error.into()))? {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    confirmed?
}

async fn run_worker(
    runtime: NativeRuntimeState,
    job: &JobTicket,
    app: AppHandle,
    launch: SetupWorkerLaunch,
    (bundle, root): Bundle,
    owner: SetupReviewOwner,
    candidate: SetupCandidate,
) -> (Result<ConfirmedSetup>, bool) {
    let admitted = (|| {
        let invocation = runtime.begin(&app, job)?;
        let parent = job.attach_invocation(&invocation)?;
        let source =
            OriginalBootstrapInputs::new(app, job.source_custody()?, &invocation, Some(launch))?;
        source.check_live()?;
        let pair = OriginalSetupCorePair::new(&invocation)?;
        let retention = invocation.control().reserve(
            ControlKind::Registration,
            (2 * std::mem::size_of::<authority::Retained>() + 1024) as u64,
        )?;
        let engine = tobkiri_wasm::WasmEngine::new_with_control(invocation.control())?;
        let store =
            engine.native_setup_store_with_cancellation_parent(invocation.clone(), (), &parent)?;
        let core = runtime.adopt_core(job, runtime.0.setup_core_host.clone())?;
        Ok::<_, anyhow::Error>((invocation, parent, source, pair, retention, store, core))
    })();
    let (invocation, parent, source, pair, retention, store, core) = match admitted {
        Ok(value) => value,
        Err(error) => return (Err(error), true),
    };
    let review = LiveReview {
        owner,
        listing: candidate.listing.clone(),
        source: source.clone(),
        invocation: invocation.clone(),
        cancellation: store.cancellation().clone(),
        state: Mutex::new(ReviewState::Unbound),
    };
    let result = caught(save_and_confirm(
        &core,
        &runtime.0.setup_core_host,
        &source,
        &pair,
        store.allocation_owners().graph(),
        bundle,
        &root,
        review,
        candidate,
    ))
    .await
    .unwrap_or_else(|_| Err(anyhow!("Paired Setup save panicked")));
    let clean = pair.close_receipt().verified();
    if let Some(cleanup) = pair.uncertain_cleanup() {
        runtime
            .0
            .retained_authority
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(authority::Retained::new(
                cleanup, source, invocation, parent, retention,
            ));
    }
    drop(store);
    if !clean {
        return (
            Err(anyhow!("Paired Setup record cleanup is uncertain")),
            false,
        );
    }
    (
        result.and_then(|confirmed| {
            job.ensure_accepting(&runtime.0.jobs)?;
            Ok(confirmed)
        }),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
async fn save_and_confirm(
    core: &Core,
    host: &SetupCoreHost,
    source: &OriginalBootstrapInputs,
    pair: &OriginalSetupCorePair,
    budget: &Arc<dyn tobkiri_core::AllocationBudget>,
    bundle: &CoreSetupProfile<'_>,
    root: &Path,
    review: LiveReview,
    candidate: SetupCandidate,
) -> Result<ConfirmedSetup> {
    let original = candidate.candidate.as_bytes();
    let cancellation = &review.cancellation;
    let registered = candidate.registered_capture.is_some();
    let mut previous_id = None;
    let recover = |target: &CoreSetupSave| {
        previous_id = Some(target.profile_id.clone());
        let receipt = core
            .recover_profile_save_receipt_for_operation(&target.profile_id, &target.operation)
            .map_err(|_| tobkiri_harness_native::OriginalAuthorityError::unavailable())?;
        if let Some(receipt) = &receipt {
            require_current(core, &save_target(receipt))
                .map_err(|_| tobkiri_harness_native::OriginalAuthorityError::unavailable())?;
        }
        Ok(receipt)
    };
    let saved = if registered {
        pair.reconcile_registered_candidate(source, cancellation, original, budget, recover)?
    } else {
        pair.reconcile_review_candidate(source, cancellation, original, budget, recover)?
    };
    if let SetupCoreReconciliation::Saved(receipt) = saved {
        let target = save_target(&receipt);
        require_current(core, &target)?;
        let (profile, _) = core.profile(receipt.profile())?;
        #[derive(Serialize)]
        struct RecoveredReview<'a> {
            definition: &'a tobkiri_core::profile::Profile,
            structural: tobkiri_core::ProfileReview,
            saved_revision: &'a tobkiri_core::Digest,
            saved_plan: &'a tobkiri_core::Digest,
            security_epoch: u64,
        }
        let details = RecoveredReview {
            definition: &profile,
            structural: core.review_profile(&profile)?,
            saved_revision: &target.revision,
            saved_plan: &target.plan_digest,
            security_epoch: target.security_epoch,
        };
        let gesture = review.confirm(&details).await?;
        require_current(core, &target)?;
        source.check_live()?;
        return Ok(candidate.confirmed(gesture, target));
    }
    let retry = |target: &CoreSetupSave| {
        core.profile_save_retry_proof(
            &target.profile_id,
            &target.operation,
            &target.revision,
            &target.plan_digest,
            target.security_epoch,
        )
        .map_err(|_| tobkiri_harness_native::OriginalAuthorityError::unavailable())
    };
    let abandoned = if registered {
        pair.registered_retry_proof(source, cancellation, original, budget, retry)?
    } else {
        pair.review_retry_proof(source, cancellation, original, budget, retry)?
    };
    ensure!(
        matches!(saved, SetupCoreReconciliation::Absent) || abandoned.is_some(),
        "The previous Core Setup save remains unsettled"
    );
    let predecessor = registered
        .then(|| pair.registered_predecessor(source, cancellation, budget))
        .transpose()?;
    let (profile, precondition, funding) = if let Some(predecessor) = &predecessor {
        let predecessor = predecessor.target();
        require_current(core, predecessor)?;
        let (profile, revision) = core.profile(&predecessor.profile_id)?;
        let precondition = core.profile_save_precondition(&predecessor.profile_id)?;
        ensure!(
            revision == predecessor.revision
                && precondition.head.as_ref() == Some(&predecessor.revision)
                && precondition.security_epoch == predecessor.security_epoch,
            "The paired Core Profile has changed"
        );
        // Source additions resolve the original Profile. Reuse the complete
        // current Core definition so that its settings reach this same review.
        (profile, precondition, None)
    } else {
        let id = previous_id.map(Ok).unwrap_or_else(|| {
            ProfileId::parse(&format!("prof_setup_{:032x}", rand::random::<u128>()))
        })?;
        let archives = core.native_setup_archives(&review.invocation)?;
        let (profile, funding) = bundle
            .prepare(root, &review.invocation, cancellation, &archives, id)?
            .into_parts();
        let precondition = core.profile_save_precondition(&profile.id)?;
        ensure!(
            precondition.head.is_none() && precondition.security_epoch == 0,
            "Core Setup Profile already exists"
        );
        (profile, precondition, Some(funding))
    };
    source.check_live()?;
    let registration = host.register(review)?;
    let request = &registration.request;
    let cancellation = &request.cancellation;
    let saved = core
        .save_profile_with_native_review_and_checkpoint(profile, precondition, |checkpoint| {
            let target = CoreSetupSave {
                profile_id: checkpoint.profile_id.clone(),
                operation: checkpoint.operation.clone(),
                revision: checkpoint.revision.clone(),
                plan_digest: checkpoint.plan_digest.clone(),
                security_epoch: checkpoint.security_epoch,
            };
            source.check_live().map_err(|_| GateError::Unavailable)?;
            match (&predecessor, &abandoned) {
                (Some(predecessor), abandoned) => pair.stage_registered_candidate(
                    source,
                    cancellation,
                    original,
                    predecessor.target(),
                    &target,
                    abandoned.as_ref(),
                    budget,
                ),
                (None, Some(proof)) => pair.retry_review_candidate(
                    source,
                    cancellation,
                    original,
                    &target,
                    proof,
                    budget,
                ),
                (None, None) => {
                    pair.stage_review_candidate(source, cancellation, original, &target, budget)
                }
            }
            .map_err(|_| CoreError::Gate(GateError::Unavailable))?;
            request.bind(checkpoint.operation)?;
            Ok(())
        })
        .await;
    drop(funding);
    let saved = saved?;
    let target = save_target(&saved);
    require_current(core, &target)?;
    pair.record_commit(source, cancellation, &saved, budget)?;
    let gesture = request.take_confirmation()?;
    source.check_live()?;
    Ok(candidate.confirmed(gesture, target))
}

fn save_target(receipt: &ProfileSaveReceipt) -> CoreSetupSave {
    CoreSetupSave {
        profile_id: receipt.profile().clone(),
        operation: receipt.operation().clone(),
        revision: receipt.revision().clone(),
        plan_digest: receipt.plan().clone(),
        security_epoch: receipt.epoch(),
    }
}

fn require_current(core: &Core, target: &CoreSetupSave) -> Result<()> {
    let current = core.settled_profile_start(&target.profile_id, &target.operation)?;
    ensure!(
        current.is_some_and(|binding| binding.head == target.revision
            && binding.plan_digest == target.plan_digest
            && binding.security_epoch == target.security_epoch),
        "The paired Core Profile has changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_core_review_detail_is_bounded_and_never_truncated() {
        let content = serde_json::json!({"definition": {"name": "Tobkiri Harness"}, "permissions": ["files"]});
        assert!(encode_detail(&content, 10).is_err());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&encode_detail(&content, 1024).unwrap())
                .unwrap(),
            content
        );
    }

    #[test]
    fn a_core_setup_slot_accepts_its_checkpointed_operation_once() {
        let operation = format!("grant_{}", "1".repeat(64));
        let unrelated = format!("grant_{}", "2".repeat(64));
        let mut slot = ReviewState::Unbound;
        assert!(slot.claim_display(&operation).is_err());
        let mut slot = ReviewState::Ready(GrantId::parse(&operation).unwrap());
        assert!(slot.claim_display(&unrelated).is_err());
        slot.claim_display(&operation).unwrap();
        assert!(slot.claim_display(&operation).is_err());
    }
}

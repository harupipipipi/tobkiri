//! Ordinary native Flow task custody. A retained owner holds the interpreter's
//! Join; a terminal event or business completion is never a physical receipt.
//! The interpreter retains its funded metadata owner until exit; no monitor task
//! or observer-owned detached transfer is involved.
//! This owner makes no VM-generation or child-census completion claim.
use crate::{RunEvent, StepError, StreamCloseControl, StreamCloseReason};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};
use tobkiri_gate::{CancellationToken, ControlKind, ControlReservation, CoreControl};
use tokio::sync::{Mutex, mpsc};
const RUN_TASK_CONTROL_BYTES: u64 = 4096;
const RUN_WAITER_CONTROL_BYTES: u64 = 512;
const MAX_RUN_TASK_FUTURE_BYTES: usize = 256 * 1024;

/// The one actual interpreter future, created only after native control
/// admission. A spawner must own and await this task itself; a RunResult,
/// terminal event or wrapper awaiting parent terminal delivery is no substitute.
pub struct RunTask {
    future: BoxFuture<'static, RunTaskPhysicalResult>,
    // Keep native task capacity until the actual future is destroyed.
    _reservation: ControlReservation,
    _capture: ControlReservation,
}
impl RunTask {
    pub(crate) fn new<F>(future: F, control: &CoreControl) -> Result<Self, StepError>
    where
        F: Future<Output = RunTaskPhysicalResult> + Send + 'static,
    {
        let task = control
            .reserve(ControlKind::Task, RUN_TASK_CONTROL_BYTES)
            .map_err(|_| StepError::new("limit-exceeded", "native Flow task capacity exhausted"))?;
        Self::from_prepared(future, task, control)
    }

    /// Transfer the engine's actual preadmitted task slot to its one body.
    /// Only this crate can supply that original reservation. Capture storage
    /// is measured and funded separately, without creating another Task role.
    pub(crate) fn from_prepared<F>(
        future: F,
        task: ControlReservation,
        control: &CoreControl,
    ) -> Result<Self, StepError>
    where
        F: Future<Output = RunTaskPhysicalResult> + Send + 'static,
    {
        if std::mem::size_of::<F>() > MAX_RUN_TASK_FUTURE_BYTES {
            return Err(StepError::new(
                "limit-exceeded",
                "Flow task capture bound exceeded",
            ));
        }
        let capture = control
            .reserve(ControlKind::Frame, std::mem::size_of::<F>() as u64)
            .map_err(|_| {
                StepError::new("limit-exceeded", "Flow task capture capacity exhausted")
            })?;
        Ok(Self {
            future: Box::pin(future),
            _reservation: task,
            _capture: capture,
        })
    }

    /// Admit the actual trusted native cleanup future before boxing it. The
    /// future must own/await its real work and return physical completion only
    /// after releasing it; business results and terminal delivery are separate.
    /// This constructor grants no authority to start guest work.
    pub fn cleanup<F>(future: F, control: &CoreControl) -> Result<Self, StepError>
    where
        F: Future<Output = RunTaskPhysicalResult> + Send + 'static,
    {
        Self::new(future, control)
    }
}
impl Future for RunTask {
    type Output = RunTaskPhysicalResult;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().future.as_mut().poll(cx)
    }
}

/// Physical custody is independent from the interpreter's business/audit result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunTaskPhysicalError {
    CompletionUnknown,
}
pub type RunTaskPhysicalResult = Result<(), RunTaskPhysicalError>;

/// Independent physical completion of the same task admitted by the spawner.
/// Wait cancellation must retain the original Join/receiver and cached error.
#[async_trait::async_trait]
pub trait RunTaskCompletion: Send + Sync {
    /// Confirm the original task was published and its actual Join is owned.
    /// A pre-admitted but unpublished slot is not enough to start its sibling.
    async fn wait_started(&self) -> Result<(), StepError> {
        Err(StepError::new(
            "unavailable",
            "Flow task launch receipt is unavailable",
        ))
    }

    async fn wait(&self) -> Result<(), StepError>;
}

struct TaskReceipt {
    join: Option<tokio::task::JoinHandle<RunTaskPhysicalResult>>,
    result: Option<Result<(), StepError>>,
}
pub(crate) struct TokioRunCompletion {
    receipt: Mutex<TaskReceipt>,
    published: AtomicBool,
    close: std::sync::Mutex<Option<Arc<dyn StreamCloseControl>>>,
    control: CoreControl,
    _reservation: ControlReservation,
}
impl TokioRunCompletion {
    pub(crate) fn close_control(&self) -> Option<Arc<dyn StreamCloseControl>> {
        self.close.lock().ok()?.clone()
    }
    fn retire_close(&self) {
        let close = self
            .close
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        // Native token/waker destruction runs outside the metadata guard.
        drop(close);
    }
}
#[async_trait::async_trait]
impl RunTaskCompletion for TokioRunCompletion {
    async fn wait_started(&self) -> Result<(), StepError> {
        // This exact original Join was attached before publishing its owner.
        // Never wait behind an observer that is already joining the body: a
        // cleanup sibling may need publication before that body can finish.
        if self.published.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(task_unknown())
        }
    }
    async fn wait(&self) -> Result<(), StepError> {
        let _waiter = self
            .control
            .reserve(ControlKind::Waiter, RUN_WAITER_CONTROL_BYTES)
            .map_err(|_| {
                StepError::new(
                    "limit-exceeded",
                    "Flow completion waiter capacity exhausted",
                )
            })?;
        let mut receipt = self.receipt.lock().await;
        if let Some(result) = &receipt.result {
            return result.clone();
        }
        // Borrow the SAME Join before await. Cancellation releases this guard
        // but leaves the original handle and task in their retained owner.
        let result = match receipt.join.as_mut() {
            Some(join) => join
                .await
                .map_err(|_| task_unknown())
                .and_then(|physical| physical.map_err(|_| task_unknown())),
            None => Err(task_unknown()),
        };
        receipt.join.take();
        receipt.result = Some(result.clone());
        result
    }
}
fn task_unknown() -> StepError {
    StepError::new("component", "Flow task physical completion is unknown")
}
/// Kept inside the actual task even when every external observer disappears.
/// Completion/abort/panic breaks this temporary self-retention by dropping the
/// original body guard. It never waits on its own Join or starts a sibling.
struct TaskRetainer(Arc<TokioRunCompletion>);
impl Drop for TaskRetainer {
    fn drop(&mut self) {
        self.0.retire_close();
    }
}
pub(crate) struct TokioRunTaskSpawner {
    pub(crate) control: CoreControl,
    pub(crate) runtime: tokio::runtime::Handle,
}
impl TokioRunTaskSpawner {
    pub(crate) fn spawn(
        &self,
        mut task: RunTask,
        close: Arc<dyn StreamCloseControl>,
    ) -> Result<Arc<TokioRunCompletion>, StepError> {
        let reservation = self
            .control
            .reserve(ControlKind::Queue, 4096)
            .map_err(|_| StepError::new("limit-exceeded", "Flow completion capacity exhausted"))?;
        let completion = Arc::new(TokioRunCompletion {
            receipt: Mutex::new(TaskReceipt {
                join: None,
                result: None,
            }),
            published: AtomicBool::new(false),
            close: std::sync::Mutex::new(Some(close)),
            control: self.control.clone(),
            _reservation: reservation,
        });
        // The private owner is not yet published. Its body retainer never
        // touches the Join slot, so attach while holding this original guard.
        let mut slot = completion
            .receipt
            .try_lock()
            .map_err(|_| StepError::new("internal", "unpublished Flow receipt is busy"))?;
        let retainer = TaskRetainer(completion.clone());
        let join = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.runtime.spawn(async move {
                let physical = (&mut task).await;
                drop(task);
                drop(retainer);
                physical
            })
        }))
        .map_err(|_| StepError::new("unavailable", "Flow runtime is unavailable"))?;
        slot.join = Some(join);
        completion.published.store(true, Ordering::Release);
        drop(slot);
        Ok(completion)
    }
}

/// Acyclic cancellation companion: it owns only bounded native control and
/// tokens, never the interpreter, its parent terminal or its Join receipt.
pub(crate) struct RunCloseControl {
    pub(crate) cancel: CancellationToken,
    pub(crate) delivery_stop: CancellationToken,
    pub(crate) execution_finished: std::sync::atomic::AtomicBool,
    pub(crate) _reservation: ControlReservation,
}
impl RunCloseControl {
    pub(crate) async fn deliver(
        &self,
        sender: &mpsc::Sender<RunEvent>,
        event: RunEvent,
        cancel: &CancellationToken,
        authority_cancel: &CancellationToken,
        deadline: Instant,
    ) {
        // Cancellation stops waiting for capacity; it does not discard an
        // already journaled terminal/status event when the funded queue has
        // room. Explicit stream close still closes its receiver independently.
        let event = match sender.try_send(event) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => return,
            Err(mpsc::error::TrySendError::Full(event)) => event,
        };
        tokio::select! {
            biased;
            _ = self.delivery_stop.cancelled() => {},
            _ = cancel.cancelled() => {},
            _ = authority_cancel.cancelled() => {},
            _ = tokio::time::sleep_until(deadline.into()) => {},
            _ = sender.send(event) => {},
        }
    }
}
impl StreamCloseControl for RunCloseControl {
    fn record_close(&self, _reason: StreamCloseReason) -> Result<(), StepError> {
        // Release event-channel backpressure BEFORE waking source cancellation.
        // final_event still awaits its journal; this is not a terminal receipt.
        self.delivery_stop.cancel();
        if !self.execution_finished.load(Ordering::Acquire) {
            self.cancel.cancel();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunEventKind;
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize},
        time::Duration,
    };
    use tobkiri_canon::{Digest, ids::RequestId};
    use tobkiri_gate::CoreControlLimits;
    use tokio::sync::oneshot;

    fn close(control: &CoreControl) -> Arc<RunCloseControl> {
        Arc::new(RunCloseControl {
            cancel: CancellationToken::new_with_control(control).unwrap(),
            delivery_stop: CancellationToken::new_with_control(control).unwrap(),
            execution_finished: AtomicBool::new(false),
            _reservation: control.reserve(ControlKind::Frame, 4096).unwrap(),
        })
    }
    fn spawner(control: &CoreControl) -> TokioRunTaskSpawner {
        TokioRunTaskSpawner {
            control: control.clone(),
            runtime: tokio::runtime::Handle::current(),
        }
    }
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn event() -> RunEvent {
        RunEvent {
            request: RequestId::parse("req_real_flow_join").unwrap(),
            plan_digest: Digest::hash(b"real Flow task receipt"),
            sequence: 1,
            kind: RunEventKind::Cancelled {
                reason: "fixture terminal".into(),
            },
        }
    }

    #[tokio::test]
    async fn business_signal_cannot_complete_original_join_before_execution_drops() {
        let control = CoreControl::default();
        let dropped = Arc::new(AtomicUsize::new(0));
        let (published, observed) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let guard = Dropped(dropped.clone());
        let task = RunTask::new(
            async move {
                let _guard = guard;
                published.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            },
            &control,
        )
        .unwrap();
        let receipt = spawner(&control).spawn(task, close(&control)).unwrap();
        observed.await.unwrap();
        let waiting = receipt.wait();
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        // A physical observer is holding the Join slot. Its original launch
        // receipt remains immediately available to a cleanup sibling.
        receipt.wait_started().await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        waiting.await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        receipt.wait().await.unwrap();
    }

    #[tokio::test]
    async fn abandoned_wait_retains_same_real_task_and_receiver() {
        let control = CoreControl::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let ran = calls.clone();
        let (published, observed) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let task = RunTask::new(
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
                published.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            },
            &control,
        )
        .unwrap();
        let receipt = spawner(&control).spawn(task, close(&control)).unwrap();
        observed.await.unwrap();
        {
            let waiting = receipt.wait();
            tokio::pin!(waiting);
            assert!(futures::poll!(&mut waiting).is_pending());
        }
        release.send(()).unwrap();
        receipt.wait().await.unwrap();
        receipt.wait().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn actual_task_panic_and_physical_failure_remain_cached_uncertainty() {
        for panic_body in [false, true] {
            let control = CoreControl::default();
            let dropped = Arc::new(AtomicUsize::new(0));
            let guard = Dropped(dropped.clone());
            let task = RunTask::new(
                async move {
                    let _guard = guard;
                    assert!(!panic_body, "actual interpreter fixture panic");
                    Err(RunTaskPhysicalError::CompletionUnknown)
                },
                &control,
            )
            .unwrap();
            let receipt = spawner(&control).spawn(task, close(&control)).unwrap();
            let first = receipt.wait().await.unwrap_err();
            assert_eq!(first, task_unknown());
            assert_eq!(receipt.wait().await.unwrap_err(), first);
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn receipt_funding_rejection_never_publishes_the_actual_body() {
        let control = CoreControl::new(CoreControlLimits {
            max_queue_entries: 1,
            ..Default::default()
        })
        .unwrap();
        let occupied = control.reserve(ControlKind::Queue, 1).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let ran = calls.clone();
        let dropped = Arc::new(AtomicUsize::new(0));
        let guard = Dropped(dropped.clone());
        let task = RunTask::new(
            async move {
                let _guard = guard;
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            &control,
        )
        .unwrap();
        assert!(
            matches!(spawner(&control).spawn(task, close(&control)), Err(error) if error.code == "limit-exceeded")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(control.usage().count(ControlKind::Task), 0);
        drop(occupied);
    }

    #[tokio::test]
    async fn close_releases_full_delivery_queue_and_joins_the_original_body() {
        let control = CoreControl::default();
        let close = close(&control);
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(event()).await.unwrap();
        let (published, observed) = oneshot::channel();
        let body_close = close.clone();
        let task = RunTask::new(
            async move {
                published.send(()).unwrap();
                body_close
                    .deliver(
                        &sender,
                        event(),
                        &body_close.cancel,
                        &body_close.cancel,
                        Instant::now() + Duration::from_secs(60),
                    )
                    .await;
                Ok(())
            },
            &control,
        )
        .unwrap();
        let receipt = spawner(&control).spawn(task, close.clone()).unwrap();
        observed.await.unwrap();
        let waiting = receipt.wait();
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        close.record_close(StreamCloseReason::Manual).unwrap();
        waiting.await.unwrap();
        assert!(close.cancel.is_cancelled());
        assert_eq!(receiver.recv().await.unwrap().sequence, 1);
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn completed_companion_close_keeps_owner_context_live() {
        let control = CoreControl::default();
        let close = close(&control);
        close.execution_finished.store(true, Ordering::Release);
        close.record_close(StreamCloseReason::Shutdown).unwrap();
        assert!(close.delivery_stop.is_cancelled());
        assert!(!close.cancel.is_cancelled());
    }
}

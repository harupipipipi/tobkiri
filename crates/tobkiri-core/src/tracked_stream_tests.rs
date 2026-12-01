use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tobkiri_canon::{
    CanonValue, CoreValue, Digest, Variant,
    ids::{InputSourceId, OpName, ProfileId, RequestId, ShapeRef},
};

use tobkiri_gate::{
    ApprovalAnswer, ApprovalPrompt, ApprovalStore, AuditEvent, AuditSink, EffectRequest, GateError,
    MediatorChain, Principal, ResourceLimits, TrustedPrompt,
};
use tobkiri_store::{Approvals, DataRoot};

#[derive(Default)]
struct Audit {
    events: Mutex<Vec<AuditEvent>>,
    fail: AtomicBool,
    delivered: Mutex<BTreeMap<Digest, Vec<u8>>>,
}
impl AuditSink for Audit {
    fn append(&self, event: AuditEvent) -> Result<(), GateError> {
        if event.kind == "outcome" && self.fail.load(Ordering::SeqCst) {
            return Err(GateError::Persistence("fixture audit unavailable".into()));
        }
        self.events.lock().unwrap().push(event);
        Ok(())
    }
    fn append_idempotent(&self, id: &Digest, event: AuditEvent) -> Result<(), GateError> {
        crate::test_support::append_once(&self.delivered, id, &event, || self.append(event.clone()))
    }
}
struct Prompt;
#[async_trait]
impl TrustedPrompt for Prompt {
    async fn prompt_approval(&self, _: ApprovalPrompt) -> ApprovalAnswer {
        ApprovalAnswer::Deny
    }
}
struct Source {
    frames: Vec<CoreValue>,
    cancelled: Arc<AtomicUsize>,
}
#[async_trait]
impl StreamSource for Source {
    async fn pull(&mut self, max: u32) -> Result<CoreValue, StepError> {
        let count = self.frames.len().min(max as usize);
        Ok(crate::test_support::batch(self.frames.drain(..count)))
    }
    fn cancel(&mut self) {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
    }
}
struct Fixture {
    gate: Arc<GateEngine>,
    audit: Arc<Audit>,
    cx: CallCx,
    grant: GrantId,
    approvals: Arc<Approvals>,
    _dir: tempfile::TempDir,
}
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = DataRoot::open(std::fs::canonicalize(dir.path()).unwrap()).unwrap();
    let profile = ProfileId::parse("prof_stream").unwrap();
    let source = InputSourceId::parse("local.input").unwrap();
    let shape = ShapeRef::parse("local.fixture.input@1.0").unwrap();
    let audit = Arc::new(Audit::default());
    let approvals = Arc::new(Approvals::open(&root, &profile).unwrap());
    let gate = Arc::new(GateEngine::new(
        approvals.clone(),
        audit.clone(),
        Arc::new(Prompt),
        MediatorChain::default(),
    ));
    let limits = ResourceLimits {
        fuel_per_call: 100000,
        memory_mib: 8,
        wall_ms: 1000,
        table_elements: 1024,
        output_bytes: 1048576,
    };
    gate.register_input(
        &profile,
        &source,
        BTreeSet::from([shape.to_string()]),
        limits.clone(),
    )
    .unwrap();
    let revision = Digest::hash(b"tracked-view");
    gate.register_operation_views(
        &profile,
        &revision,
        BTreeMap::from([(
            shape.clone(),
            [OpName::parse("submit").unwrap()].into_iter().collect(),
        )]),
    )
    .unwrap();
    let cx = CallCx::root(
        profile,
        Principal::Input { source },
        RequestId::parse("req_stream").unwrap(),
        tobkiri_gate::CancellationToken::new(),
        Instant::now() + Duration::from_secs(1),
        limits,
    )
    .with_revision(revision);
    let request = EffectRequest::PortCall {
        shape,
        op: OpName::parse("submit").unwrap(),
    };
    let args = Digest::hash(b"input");
    let grant = gate
        .authorize(&cx, request.clone(), args.clone())
        .await
        .unwrap()
        .consume(&cx, &request, &args)
        .unwrap()
        .id()
        .clone();
    Fixture {
        gate,
        audit,
        cx,
        grant,
        approvals,
        _dir: dir,
    }
}
impl Fixture {
    fn wrap(&self, source: CoreStream) -> CoreStream {
        CoreStream::new(TrackedStream::new(
            source,
            self.gate.clone(),
            self.cx.clone(),
            self.grant.clone(),
            Handle::current(),
        ))
    }
    fn outcomes(&self) -> Vec<CanonValue> {
        self.audit
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.kind == "outcome")
            .filter_map(|event| match &event.payload {
                CanonValue::Obj(fields) => fields.get("outcome").cloned(),
                _ => None,
            })
            .collect()
    }
}
fn outcome(value: Outcome) -> CanonValue {
    tobkiri_canon::parse(&serde_json::to_vec(&value).unwrap(), Variant::StrictV1).unwrap()
}
fn completed(cx: &CallCx) -> CoreValue {
    RunEvent {
        request: cx.request().clone(),
        plan_digest: Digest::hash(b"frozen"),
        sequence: 1,
        kind: RunEventKind::Completed {
            value: crate::test_support::value(&CanonValue::Null),
            cost_units: 1,
        },
    }
    .to_value(&crate::test_support::value_budget())
    .unwrap()
}
#[tokio::test]
async fn silent_eof_is_failed_and_never_a_success() {
    let fixture = fixture().await;
    let counter = Arc::new(AtomicUsize::new(0));
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: counter.clone(),
    }));
    assert_eq!(stream.pull(1).await.unwrap_err().code, "internal");
    assert_eq!(
        fixture.outcomes(),
        vec![outcome(Outcome::Failed {
            code: "internal".into()
        })]
    );
    stream.close().await.unwrap();
    assert!(counter.load(Ordering::SeqCst) > 0);
}
#[tokio::test]
async fn aborted_subflow_channel_is_failed() {
    let fixture = fixture().await;
    // The production RunHandle constructor is private because it owns native
    // transport reservations. Exercise the same abrupt channel EOF at the
    // TrackedStream boundary without fabricating those reservations.
    struct AbortedChannel(tokio::sync::mpsc::Receiver<CoreValue>);
    #[async_trait]
    impl StreamSource for AbortedChannel {
        async fn pull(&mut self, _: u32) -> Result<CoreValue, StepError> {
            match self.0.recv().await {
                Some(value) => Ok(crate::test_support::batch(std::iter::once(value))),
                None => Err(StepError::new(
                    "internal",
                    "subflow producer ended without terminal",
                )),
            }
        }
        fn cancel(&mut self) {
            self.0.close();
        }
    }
    let (events_tx, events) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(async move {
        let _producer = events_tx;
        std::future::pending::<()>().await;
    });
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let source = CoreStream::new(AbortedChannel(events));
    let mut stream = fixture.wrap(source);
    assert_eq!(stream.pull(1).await.unwrap_err().code, "internal");
    assert_eq!(
        fixture.outcomes(),
        vec![outcome(Outcome::Failed {
            code: "internal".into()
        })]
    );
}
#[tokio::test]
async fn completed_terminal_is_preserved_at_eof_and_close() {
    let fixture = fixture().await;
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: vec![completed(&fixture.cx)],
        cancelled: Arc::new(AtomicUsize::new(0)),
    }));
    assert_eq!(stream.pull(1).await.unwrap().array().unwrap().len(), 1);
    assert!(fixture.outcomes().is_empty());
    assert!(stream.pull(1).await.unwrap().array().unwrap().is_empty());
    stream.close().await.unwrap();
    stream.close().await.unwrap();
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Succeeded)]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_runtime_thread_cancel_completes_on_captured_runtime() {
    let fixture = fixture().await;
    let counter = Arc::new(AtomicUsize::new(0));
    let stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: counter.clone(),
    }));
    let mut stream = std::thread::spawn(move || {
        assert!(Handle::try_current().is_err());
        let mut stream = stream;
        stream.cancel();
        stream
    })
    .join()
    .unwrap();
    tokio::time::timeout(Duration::from_millis(250), stream.close())
        .await
        .unwrap()
        .unwrap();
    assert!(counter.load(Ordering::SeqCst) > 0);
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Cancelled)]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_runtime_thread_drop_still_records_cleanup() {
    let fixture = fixture().await;
    let stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: Arc::new(AtomicUsize::new(0)),
    }));
    std::thread::spawn(move || {
        assert!(Handle::try_current().is_err());
        drop(stream);
    })
    .join()
    .unwrap();
    tokio::time::timeout(Duration::from_millis(250), async {
        while fixture.outcomes().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Cancelled)]);
}
#[tokio::test]
async fn failed_audit_is_visible_after_cancel_and_on_repeated_close() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: Arc::new(AtomicUsize::new(0)),
    }));
    stream.cancel();
    let error = stream.pull(1).await.unwrap_err();
    assert_eq!(error.audit_code(), "internal");
    assert_eq!(stream.close().await.unwrap_err(), error);
    assert_eq!(stream.close().await.unwrap_err(), error);
    assert!(fixture.outcomes().is_empty());
}
#[tokio::test]
async fn explicit_close_surfaces_audit_failure() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: vec![completed(&fixture.cx)],
        cancelled: Arc::new(AtomicUsize::new(0)),
    }));
    assert_eq!(stream.pull(1).await.unwrap().array().unwrap().len(), 1);
    assert!(stream.close().await.is_err());
    assert!(fixture.outcomes().is_empty());
}

#[tokio::test]
async fn close_retries_same_terminal_proposal_without_repeating_physical_cleanup() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let counter = Arc::new(AtomicUsize::new(0));
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: vec![completed(&fixture.cx)],
        cancelled: counter.clone(),
    }));
    stream.pull(1).await.unwrap();
    assert!(stream.close().await.is_err());
    let calls = counter.load(Ordering::SeqCst);
    assert!(calls > 0);
    let before = fixture
        .approvals
        .terminal_delivery(&fixture.grant)
        .unwrap()
        .unwrap();
    assert!(!before.acknowledged);
    fixture.audit.fail.store(false, Ordering::SeqCst);
    stream.close().await.unwrap();
    stream.close().await.unwrap();
    let after = fixture
        .approvals
        .terminal_delivery(&fixture.grant)
        .unwrap()
        .unwrap();
    assert!(after.acknowledged);
    assert_eq!(
        serde_json::to_vec(&after.decision).unwrap(),
        serde_json::to_vec(&before.decision).unwrap()
    );
    assert_eq!(counter.load(Ordering::SeqCst), calls);
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Succeeded)]);
    assert_eq!(fixture.audit.delivered.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancel_then_pull_failure_can_retry_only_its_audit() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let counter = Arc::new(AtomicUsize::new(0));
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: counter.clone(),
    }));
    stream.cancel();
    assert!(stream.pull(1).await.is_err());
    let calls = counter.load(Ordering::SeqCst);
    fixture.audit.fail.store(false, Ordering::SeqCst);
    // No producer-owned EOF batch was observed before cancellation. A
    // delivery retry may settle the same receipt but cannot invent one.
    assert_eq!(stream.pull(1).await.unwrap_err().code, "unavailable");
    stream.close().await.unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), calls);
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Cancelled)]);
}

#[tokio::test]
async fn cancelled_terminal_retry_after_deadline_preserves_original_winner() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let counter = Arc::new(AtomicUsize::new(0));
    let mut stream = fixture.wrap(CoreStream::new(Source {
        frames: Vec::new(),
        cancelled: counter.clone(),
    }));
    stream.cancel();
    assert!(stream.close().await.is_err());
    let cleanup_calls = counter.load(Ordering::SeqCst);
    let pending = fixture
        .approvals
        .terminal_delivery(&fixture.grant)
        .unwrap()
        .unwrap();
    assert!(!pending.acknowledged);
    assert_eq!(pending.decision.outcome, Outcome::Cancelled);

    tokio::time::sleep_until((fixture.cx.deadline() + Duration::from_millis(10)).into()).await;
    fixture.audit.fail.store(false, Ordering::SeqCst);
    stream.close().await.unwrap();
    stream.close().await.unwrap();
    let delivered = fixture
        .approvals
        .terminal_delivery(&fixture.grant)
        .unwrap()
        .unwrap();
    assert!(delivered.acknowledged);
    assert_eq!(
        serde_json::to_vec(&pending.decision).unwrap(),
        serde_json::to_vec(&delivered.decision).unwrap()
    );
    assert_eq!(counter.load(Ordering::SeqCst), cleanup_calls);
    assert_eq!(fixture.outcomes(), vec![outcome(Outcome::Cancelled)]);
    assert_eq!(fixture.audit.delivered.lock().unwrap().len(), 1);
}

struct FailingClose(Arc<AtomicUsize>);
#[async_trait]
impl StreamSource for FailingClose {
    async fn pull(&mut self, _: u32) -> Result<CoreValue, StepError> {
        Ok(crate::test_support::batch(std::iter::empty()))
    }
    fn cancel(&mut self) {}
    async fn close(&mut self) -> Result<(), StepError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(StepError::new("trap", "fixture physical cleanup failure"))
    }
}
#[tokio::test]
async fn retry_delivers_failed_cleanup_proposal_but_never_claims_cleanup_succeeded() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let closes = Arc::new(AtomicUsize::new(0));
    let mut stream = fixture.wrap(CoreStream::new(FailingClose(closes.clone())));
    let error = stream.close().await.unwrap_err();
    assert_eq!(error.code, "trap");
    fixture.audit.fail.store(false, Ordering::SeqCst);
    assert_eq!(stream.close().await.unwrap_err(), error);
    assert_eq!(stream.close().await.unwrap_err(), error);
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.outcomes(),
        vec![outcome(Outcome::Failed {
            code: "trap".into()
        })]
    );
}

struct WaitingClose {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl StreamSource for WaitingClose {
    async fn pull(&mut self, _: u32) -> Result<CoreValue, StepError> {
        Ok(crate::test_support::batch(std::iter::empty()))
    }
    fn cancel(&mut self) {}
    async fn close(&mut self) -> Result<(), StepError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_close_future_retains_cleanup_failure_receipt() {
    let fixture = fixture().await;
    fixture.audit.fail.store(true, Ordering::SeqCst);
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut stream = fixture.wrap(CoreStream::new(WaitingClose {
        started: started.clone(),
        release: release.clone(),
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.close())
            .await
            .is_err()
    );
    started.notified().await;
    release.notify_one();
    let error = tokio::time::timeout(Duration::from_millis(250), stream.close())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(stream.close().await.unwrap_err(), error);
    assert!(fixture.outcomes().is_empty());
}
#[test]
fn owning_runtime_shutdown_is_an_error_and_does_not_claim_a_terminal_audit() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (fixture, mut stream) = runtime.block_on(async {
        let fixture = fixture().await;
        let stream = fixture.wrap(CoreStream::new(Source {
            frames: Vec::new(),
            cancelled: Arc::new(AtomicUsize::new(0)),
        }));
        (fixture, stream)
    });
    runtime.shutdown_timeout(Duration::from_millis(100));
    stream.cancel();
    let error = futures_close(&mut stream).unwrap_err();
    assert_eq!(error.code, "internal");
    assert!(fixture.outcomes().is_empty());
    assert_eq!(futures_close(&mut stream).unwrap_err(), error);
}
fn futures_close(stream: &mut CoreStream) -> Result<(), StepError> {
    // A fresh executor only observes the captured runtime's aborted receipt;
    // it cannot pretend to finish cleanup owned by the shut-down runtime.
    let observer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    observer.block_on(stream.close())
}

mod factory_cleanup_tests {
    use super::*;
    use std::future::Future;
    use tobkiri_gate::{CoreControl, CoreControlLimits};

    #[derive(Default)]
    struct CloseProbe {
        reasons: Mutex<Vec<StreamCloseReason>>,
        fail: bool,
    }
    impl StreamCloseControl for CloseProbe {
        fn record_close(&self, reason: StreamCloseReason) -> Result<(), StepError> {
            self.reasons.lock().unwrap().push(reason);
            if self.fail {
                Err(StepError::new("trap", "fixture notification failed"))
            } else {
                Ok(())
            }
        }
    }
    struct RetainedSource(Arc<CloseProbe>);
    #[async_trait]
    impl StreamSource for RetainedSource {
        async fn pull(&mut self, _: u32) -> Result<CoreValue, StepError> {
            panic!("cleanup observation must not rerun the producer")
        }
        fn cancel(&mut self) {}
        fn close_control(&self) -> Option<Arc<dyn StreamCloseControl>> {
            Some(self.0.clone())
        }
    }
    struct UnusedBody;
    #[async_trait]
    impl RunTaskCompletion for UnusedBody {
        async fn wait(&self) -> Result<(), StepError> {
            panic!("shutdown notification is not body completion")
        }
    }
    fn state(
        factory: &Digest,
        control: &CoreControl,
    ) -> (Arc<NativeCleanupState>, Arc<CloseProbe>) {
        let cx = CallCx::try_root_with_control(
            ProfileId::parse("prof_factory_cleanup").unwrap(),
            Principal::User,
            RequestId::parse("req_factory_cleanup").unwrap(),
            tobkiri_gate::CancellationToken::new_with_control(control).unwrap(),
            Instant::now() + Duration::from_secs(60),
            ResourceLimits {
                fuel_per_call: 100_000,
                memory_mib: 8,
                wall_ms: 60_000,
                table_elements: 1024,
                output_bytes: 1024,
            },
            control.clone(),
        )
        .unwrap();
        let state = Arc::new(NativeCleanupState {
            source: tokio::sync::Mutex::new(None),
            body: Arc::new(UnusedBody),
            terminal: tokio::sync::Mutex::new(None),
            factory: factory.clone(),
            intent: Mutex::new(NativeCleanupIntent {
                handoff: SourceHandoff::Pending,
                outcome: None,
                early_close: None,
                source_control: None,
                abandon_failed: false,
                close_deadline: None,
            }),
            receipt: Mutex::new(None),
            cleanup_proved: AtomicBool::new(false),
            quarantined_unknown: AtomicBool::new(false),
            ready: tokio::sync::Notify::new(),
            cx,
            before_close_receipt: Mutex::new(None),
            _reservation: control.reserve(ControlKind::Queue, 4096).unwrap(),
        });
        let probe = Arc::new(CloseProbe::default());
        state.attach(CoreStream::new(RetainedSource(probe.clone())));
        (state, probe)
    }

    // An isolated registry drives the production observer without interference
    // from other tests' process maintenance. Its receipt owns a real funded
    // RunTask and its original Tokio Join across observer cancellation. These
    // fixtures deliberately never assert the worker's cleanup_proved flag;
    // neither successful Join nor notification may release their source.
    struct JoinReceipt {
        join: JoinHandle<RunTaskPhysicalResult>,
        result: Option<Result<(), StepError>>,
    }
    struct ActualJoin {
        receipt: tokio::sync::Mutex<JoinReceipt>,
        waits: AtomicUsize,
        joined: AtomicBool,
    }
    impl ActualJoin {
        fn spawn(
            control: &CoreControl,
            release: Option<tokio::sync::oneshot::Receiver<()>>,
            fail: bool,
        ) -> Arc<Self> {
            let task = RunTask::cleanup(
                async move {
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    if fail {
                        Err(RunTaskPhysicalError::CompletionUnknown)
                    } else {
                        Ok(())
                    }
                },
                control,
            )
            .unwrap();
            Arc::new(Self {
                receipt: tokio::sync::Mutex::new(JoinReceipt {
                    join: tokio::spawn(task),
                    result: None,
                }),
                waits: AtomicUsize::new(0),
                joined: AtomicBool::new(false),
            })
        }
    }
    #[async_trait]
    impl RunTaskCompletion for ActualJoin {
        async fn wait(&self) -> Result<(), StepError> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            let mut receipt = self.receipt.lock().await;
            if let Some(result) = &receipt.result {
                return result.clone();
            }
            let result = (&mut receipt.join)
                .await
                .map_err(|_| StepError::new("component", "fixture Join failed"))
                .and_then(|result| {
                    result.map_err(|_| StepError::new("component", "fixture physical unknown"))
                });
            self.joined.store(true, Ordering::SeqCst);
            receipt.result = Some(result.clone());
            result
        }
    }
    fn physical(
        state: &Arc<NativeCleanupState>,
        completion: Option<Arc<ActualJoin>>,
    ) -> Option<NativeCleanupEntry> {
        Some(NativeCleanupEntry::Physical(NativePhysicalEntry {
            state: state.clone(),
            completion: completion.map(|value| value as Arc<dyn RunTaskCompletion>),
            quarantined_unknown: false,
        }))
    }
    fn assert_retained(
        registry: &Mutex<[Option<NativeCleanupEntry>; NATIVE_CLEANUP_SLOTS]>,
        index: usize,
        state: &Arc<NativeCleanupState>,
    ) {
        let owner = registry.lock().unwrap();
        assert!(
            matches!(&owner[index], Some(NativeCleanupEntry::Physical(entry))
            if Arc::ptr_eq(&entry.state, state))
        );
        assert!(state.source.try_lock().unwrap().is_some());
        assert!(!state.cleanup_proved.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn earlier_physical_errors_notify_later_owners_and_preserve_original_joins() {
        for failure in ["missing", "join", "waiter", "timeout"] {
            let factory = Digest::hash(failure.as_bytes());
            let control = CoreControl::default();
            let early_control = CoreControl::new(CoreControlLimits {
                max_waiters: if failure == "waiter" { 0 } else { 4096 },
                ..CoreControlLimits::default()
            })
            .unwrap();
            let (early, early_probe) = state(&factory, &early_control);
            let (later, later_probe) = state(&factory, &control);
            let (early_release, early_blocked) = tokio::sync::oneshot::channel();
            let early_join = (failure != "missing").then(|| {
                ActualJoin::spawn(
                    &early_control,
                    (failure != "join").then_some(early_blocked),
                    failure == "join",
                )
            });
            if failure == "join" {
                assert_eq!(
                    early_join.as_ref().unwrap().wait().await.unwrap_err().code,
                    "component"
                );
            }
            let (later_release, later_blocked) = tokio::sync::oneshot::channel();
            let later_join = ActualJoin::spawn(&control, Some(later_blocked), false);
            let registry = Mutex::new([const { None }; NATIVE_CLEANUP_SLOTS]);
            {
                let mut owner = registry.lock().unwrap();
                owner[0] = physical(&early, early_join.clone());
                owner[1] = physical(&later, Some(later_join.clone()));
            }
            let deadline = if failure == "timeout" {
                tokio::time::Instant::now() - Duration::from_secs(1)
            } else {
                tokio::time::Instant::now() + Duration::from_secs(2)
            };
            let mut observer = Box::pin(TrackedStream::check_native_cleanup_in(
                &registry, &factory, deadline,
            ));
            let observed = observer
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            if failure == "timeout" {
                assert!(matches!(observed, Poll::Ready(Err(error))
                    if error.message == "Flow cleanup remains physically unresolved"));
            } else {
                assert!(observed.is_pending(), "{failure} skipped the later Join");
            }
            assert_eq!(
                *early_probe.reasons.lock().unwrap(),
                [StreamCloseReason::Shutdown]
            );
            assert_eq!(
                *later_probe.reasons.lock().unwrap(),
                [StreamCloseReason::Shutdown]
            );
            assert!(early.cx.cancel().is_cancelled());
            assert!(later.cx.cancel().is_cancelled());
            assert_eq!(later_join.waits.load(Ordering::SeqCst), 1);
            assert!(!later_join.joined.load(Ordering::SeqCst));
            assert_retained(&registry, 0, &early);
            assert_retained(&registry, 1, &later);
            drop(observer);
            assert_eq!(control.usage().count(ControlKind::Waiter), 0);
            assert_eq!(control.usage().count(ControlKind::Task), 1);
            let _ = early_release.send(());
            later_release.send(()).unwrap();
            // A later observer borrows the same real Join; errors and original
            // source custody survive the abandoned/timed-out first observer.
            let result = TrackedStream::check_native_cleanup_in(
                &registry,
                &factory,
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await;
            assert!(result.is_err());
            assert!(later_join.joined.load(Ordering::SeqCst));
            if let Some(join) = early_join {
                let _ = join.wait().await;
            }
            assert_eq!(control.usage().count(ControlKind::Task), 0);
            assert_retained(&registry, 0, &early);
            assert_retained(&registry, 1, &later);
            let retained = Arc::downgrade(&later);
            drop(later);
            assert!(retained.upgrade().is_some());
            drop(registry);
            assert!(retained.upgrade().is_none());
        }
    }

    #[tokio::test]
    async fn earlier_notification_failure_still_notifies_and_observes_later_factory_slots() {
        use crate::funded_arc::{Funding, new_funding};
        use crate::ui_operation_delivery::{UiDelivery, UiDeliveryOwner};
        use tobkiri_canon::ids::UiSessionId;

        let factory = Digest::hash(b"notification-before-physical");
        let control = CoreControl::default();
        let owner = UiDeliveryOwner::unpublished_for_test(&factory, &control).unwrap();
        let anchor = owner.weak().upgrade().unwrap();
        let record = anchor
            .admit(
                UiSessionId::parse("ui_cleanup_failure").unwrap(),
                None,
                tobkiri_gate::CancellationToken::new_with_control(&control).unwrap(),
                tokio_util::sync::CancellationToken::new(),
                new_funding(
                    control
                        .reserve(
                            ControlKind::Frame,
                            UiDelivery::storage_bytes().unwrap() + Funding::storage_bytes() as u64,
                        )
                        .unwrap(),
                )
                .unwrap(),
            )
            .unwrap();
        let failed = Arc::new(CloseProbe {
            fail: true,
            ..CloseProbe::default()
        });
        let source: Arc<dyn StreamCloseControl> = failed.clone();
        drop(record.bind(&source).unwrap());
        let (later, later_probe) = state(&factory, &control);
        let later_join = ActualJoin::spawn(&control, None, true);
        let join_error = later_join.wait().await.unwrap_err();
        let (unrelated, unrelated_probe) = state(&Digest::hash(b"other-factory"), &control);
        let registry = Mutex::new([const { None }; NATIVE_CLEANUP_SLOTS]);
        {
            let mut slots = registry.lock().unwrap();
            slots[0] = Some(NativeCleanupEntry::Notifications(anchor.clone()));
            slots[1] = physical(&later, Some(later_join.clone()));
            slots[2] = physical(&unrelated, None);
        }
        let funded = control.usage();
        for _ in 0..2 {
            let error = TrackedStream::check_native_cleanup_in(
                &registry,
                &factory,
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "unavailable");
            assert_eq!(error.message, "UI notification custody remains unresolved");
            assert_eq!(later_join.wait().await.unwrap_err(), join_error);
            assert!(later.quarantined_unknown.load(Ordering::Acquire));
            assert_retained(&registry, 1, &later);
            assert!(!anchor.removable());
            assert_eq!(control.usage(), funded);
        }
        assert_eq!(
            *failed.reasons.lock().unwrap(),
            [StreamCloseReason::Shutdown]
        );
        assert_eq!(record.accepted(), (Some(StreamCloseReason::Shutdown), true));
        assert!(
            later_probe
                .reasons
                .lock()
                .unwrap()
                .iter()
                .all(|reason| *reason == StreamCloseReason::Shutdown)
        );
        assert_eq!(later_join.waits.load(Ordering::SeqCst), 5);
        assert!(unrelated_probe.reasons.lock().unwrap().is_empty());
        assert!(!unrelated.cx.cancel().is_cancelled());
        assert_retained(&registry, 2, &unrelated);
        assert!(matches!(&registry.lock().unwrap()[0],
            Some(NativeCleanupEntry::Notifications(value)) if FundedArc::ptr_eq(value, &anchor)));
    }
}

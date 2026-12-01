use super::*;
use std::sync::atomic::AtomicUsize;
use tobkiri_canon::Digest;
use tobkiri_gate::CoreControlLimits;
use tokio::sync::oneshot;

fn generation(control: &CoreControl, number: u64) -> Arc<GenerationRetirement> {
    GenerationRetirement::new(
        control,
        &PackId::parse("local.retirement-test").unwrap(),
        &PackHash::new(Digest::hash(b"retirement-test")),
        number,
    )
    .unwrap()
}

fn completion(generation: &GenerationRetirement) -> Completion {
    let state = generation.state.lock().unwrap();
    match &*state {
        State::Retiring { completion, .. } => completion.clone(),
        _ => panic!("expected retained join receipt"),
    }
}

#[tokio::test]
async fn sibling_handles_join_one_actual_task_and_keep_control_until_it_finishes() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let starts = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let first = {
        let generation = generation.clone();
        let witness = generation.clone();
        let starts = starts.clone();
        tokio::spawn(async move {
            generation
                .retire(move || async move {
                    starts.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.await.unwrap();
                    witness.destroyed();
                    Ok(())
                })
                .await
        })
    };
    entered_rx.await.unwrap();
    assert!(!generation.is_live());
    assert!(!generation.replacement_ready().unwrap());
    assert!(!generation.destruction_observed());
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    let mut sibling = Box::pin(generation.retire(|| async { panic!("duplicate retirement task") }));
    assert!(futures_util::poll!(&mut sibling).is_pending());
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    release_tx.send(()).unwrap();
    first.await.unwrap().unwrap();
    sibling.await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(generation.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
}

#[tokio::test]
async fn abandoning_a_waiter_does_not_abandon_the_same_retirement_join() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let (release_tx, release_rx) = oneshot::channel();
    let witness = generation.clone();
    let mut abandoned = Box::pin(generation.retire(move || async move {
        release_rx.await.unwrap();
        witness.destroyed();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut abandoned).is_pending());
    drop(abandoned);
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
    assert!(!generation.replacement_ready().unwrap());
    release_tx.send(()).unwrap();
    generation
        .retire(|| async { panic!("abandoned waiter must not respawn") })
        .await
        .unwrap();
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

#[tokio::test]
async fn store_destruction_is_not_task_join_and_replacement_waits_for_both() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let (destroyed_tx, destroyed_rx) = oneshot::channel();
    let (join_tx, join_rx) = oneshot::channel();
    let witness = generation.clone();
    let mut waiter = Box::pin(generation.retire(move || async move {
        witness.destroyed();
        destroyed_tx.send(()).unwrap();
        join_rx.await.unwrap();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut waiter).is_pending());
    destroyed_rx.await.unwrap();
    assert!(generation.destruction_observed());
    assert!(!generation.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    join_tx.send(()).unwrap();
    waiter.await.unwrap();
    assert!(generation.replacement_ready().unwrap());
}

#[tokio::test]
async fn old_generation_cleanup_cannot_run_a_replacement_target() {
    let control = CoreControl::default();
    let old = generation(&control, 7);
    old.destroyed();
    assert!(old.replacement_ready().unwrap());
    let replacement = generation(&control, 8);
    let forbidden_target = replacement.clone();
    old.retire(move || async move {
        forbidden_target.destroyed();
        panic!("old joined receipt must not look up a replacement target")
    })
    .await
    .unwrap();
    assert!(replacement.is_live());
    assert!(!replacement.destruction_observed());
    assert!(!old.matches(&old.pack, &old.hash, replacement.number()));
    assert!(!old.matches(
        &PackId::parse("local.other").unwrap(),
        &old.hash,
        old.number()
    ));
    assert!(!old.matches(
        &old.pack,
        &PackHash::new(Digest::hash(b"other")),
        old.number()
    ));
}

#[tokio::test]
async fn task_success_without_owned_store_destruction_is_not_cleanup_success() {
    let generation = generation(&CoreControl::default(), 1);
    assert!(generation.retire(|| async { Ok(()) }).await.is_err());
    assert!(!generation.replacement_ready().unwrap());
    assert!(
        generation
            .retire(|| async { panic!("unknown must not retry") })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn failed_or_panicked_tasks_never_publish_success_even_after_store_drop() {
    for panic_task in [false, true] {
        let generation = generation(&CoreControl::default(), 1);
        let witness = generation.clone();
        assert!(
            generation
                .retire(move || async move {
                    witness.destroyed();
                    if panic_task {
                        panic!("retirement task failure");
                    }
                    bail!("retirement task failure")
                })
                .await
                .is_err()
        );
        assert!(generation.destruction_observed());
        assert!(!generation.replacement_ready().unwrap());
        assert!(generation.retire(|| async { Ok(()) }).await.is_err());
    }
}

#[tokio::test]
async fn retirement_timeout_keeps_the_task_and_original_deadline() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let (release_tx, release_rx) = oneshot::channel();
    let witness = generation.clone();
    let mut first = Box::pin(generation.retire(move || async move {
        release_rx.await.unwrap();
        witness.destroyed();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut first).is_pending());
    drop(first);
    // Force the already-created deadline to expire, without sleeping or
    // changing the production grace. The actual task remains blocked.
    let expired = Instant::now();
    {
        let mut state = generation.state.lock().unwrap();
        let State::Retiring { deadline, .. } = &mut *state else {
            panic!()
        };
        *deadline = expired;
    }
    assert!(
        generation
            .retire(|| async { panic!("timeout must not respawn") })
            .await
            .is_err()
    );
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert!(!generation.replacement_ready().unwrap());
    {
        let state = generation.state.lock().unwrap();
        let State::Retiring { deadline, .. } = &*state else {
            panic!()
        };
        assert_eq!(*deadline, expired);
    }
    let actual_join = completion(&generation);
    release_tx.send(()).unwrap();
    assert_eq!(actual_join.await, Ok(()));
    assert!(generation.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    // This shared physical proof does not mutate any per-handle unknown receipt.
}

#[tokio::test]
async fn control_failure_does_not_spawn_or_advertise_cleanup_and_no_store_is_not_a_receipt() {
    let control = CoreControl::new(CoreControlLimits {
        max_tasks: 0,
        ..CoreControlLimits::default()
    })
    .unwrap();
    let blocked = generation(&control, 1);
    assert!(
        blocked
            .retire(|| async { panic!("unadmitted task") })
            .await
            .is_err()
    );
    assert!(!blocked.replacement_ready().unwrap());
    assert!(blocked.is_live());
    assert!(!blocked.token().is_cancelled());
    assert!(!blocked.destruction_observed());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    let never_started = generation(&CoreControl::default(), 1);
    never_started.unstarted();
    assert!(never_started.replacement_ready().unwrap());
    assert!(!never_started.destruction_observed());
    assert!(
        never_started
            .retire(|| async { panic!("no actual Store") })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn waiter_admission_failure_retains_the_actual_task_until_a_join() {
    let control = CoreControl::new(CoreControlLimits {
        max_waiters: 0,
        ..CoreControlLimits::default()
    })
    .unwrap();
    let generation = generation(&control, 1);
    let witness = generation.clone();
    let (release_tx, release_rx) = oneshot::channel();
    assert!(
        generation
            .retire(move || async move {
                release_rx.await.unwrap();
                witness.destroyed();
                Ok(())
            })
            .await
            .is_err()
    );
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert!(!generation.replacement_ready().unwrap());
    let actual_join = completion(&generation);
    release_tx.send(()).unwrap();
    assert_eq!(actual_join.await, Ok(()));
    assert!(generation.replacement_ready().unwrap());
}

#[test]
fn generation_control_is_prepaid_and_zero_is_not_a_generation() {
    let control = CoreControl::new(CoreControlLimits {
        max_registrations: 0,
        ..CoreControlLimits::default()
    })
    .unwrap();
    assert!(
        GenerationRetirement::new(
            &control,
            &PackId::parse("local.test").unwrap(),
            &PackHash::new(Digest::hash(b"test")),
            1
        )
        .is_err()
    );
    let control = CoreControl::default();
    assert!(
        GenerationRetirement::new(
            &control,
            &PackId::parse("local.test").unwrap(),
            &PackHash::new(Digest::hash(b"test")),
            0
        )
        .is_err()
    );
    assert_eq!(control.usage().count(ControlKind::Registration), 0);
    let generation = generation(&control, 1);
    assert_eq!(control.usage().count(ControlKind::Registration), 1);
    drop(generation);
    assert_eq!(control.usage().count(ControlKind::Registration), 0);
}

fn entry_context() -> tobkiri_gate::CallCx {
    use tobkiri_canon::ids::{ProfileId, RequestId};
    use tobkiri_gate::{CoreCancellation, Principal, ResourceLimits};
    tobkiri_gate::CallCx::root(
        ProfileId::parse("retirement-entry-profile").unwrap(),
        Principal::Pack {
            pack: PackId::parse("local.retirement-test").unwrap(),
            hash: PackHash::new(Digest::hash(b"retirement-test")),
        },
        RequestId::parse("retirement-entry-request").unwrap(),
        CoreCancellation::new(),
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        ResourceLimits {
            fuel_per_call: 100_000,
            memory_mib: 8,
            wall_ms: 5_000,
            table_elements: 1024,
            output_bytes: 1024,
        },
    )
}

struct EntryDrop(Arc<AtomicUsize>);
impl Drop for EntryDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
struct EntrySlot {
    generation: Arc<GenerationRetirement>,
    store: Option<EntryDrop>,
    external_lease: Option<EntryDrop>,
    prepares: usize,
}
impl EntrySlot {
    fn drop_owned(&mut self) {
        let had_store = self.store.is_some();
        drop(self.store.take());
        drop(self.external_lease.take());
        if had_store {
            self.generation.destroyed();
        }
    }
    // Fixed test payload bookkeeping corresponding to prepare_generation; the
    // lock/join loop and GenerationRetirement below are the production helpers.
    fn prepare(&mut self) -> Result<Option<Arc<GenerationRetirement>>> {
        self.prepares += 1;
        if self.store.is_some() && self.generation.is_live() {
            return Ok(None);
        }
        self.drop_owned();
        if self.generation.replacement_ready()? {
            Ok(None)
        } else {
            Ok(Some(self.generation.clone()))
        }
    }
}

#[tokio::test]
async fn entry_unlocks_for_the_exact_retirement_task_queued_behind_it() {
    let control = CoreControl::default();
    let old = generation(&control, 1);
    let store_drops = Arc::new(AtomicUsize::new(0));
    let lease_drops = Arc::new(AtomicUsize::new(0));
    let slot = Arc::new(tokio::sync::Mutex::new(EntrySlot {
        generation: old.clone(),
        store: Some(EntryDrop(store_drops.clone())),
        external_lease: Some(EntryDrop(lease_drops.clone())),
        prepares: 0,
    }));
    let cx = entry_context();
    let held = slot.lock().await;
    let mut entry = Box::pin(lock_for_entry(&slot, &cx, false, EntrySlot::prepare));
    assert!(futures_util::poll!(&mut entry).is_pending());
    // Entry is the first FIFO mutex waiter. The exact retirement task is
    // queued second, while both are blocked by the original active holder.
    let task_slot = slot.clone();
    let target = old.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    let task_starts = starts.clone();
    let (queued_tx, queued_rx) = oneshot::channel();
    let mut retirement = Box::pin(old.retire(move || async move {
        task_starts.fetch_add(1, Ordering::SeqCst);
        let mut acquiring = Box::pin(task_slot.lock());
        assert!(futures_util::poll!(&mut acquiring).is_pending());
        queued_tx.send(()).unwrap();
        let mut instance = acquiring.await;
        if Arc::ptr_eq(&instance.generation, &target) {
            instance.drop_owned();
        }
        assert!(target.destruction_observed());
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retirement).is_pending());
    queued_rx.await.unwrap();
    drop(held);
    // The real entry helper acquires first, drops both payload owners, releases
    // the mutex, and waits on the one retained task. It must not return Err.
    assert!(futures_util::poll!(&mut entry).is_pending());
    assert_eq!(store_drops.load(Ordering::SeqCst), 1);
    assert_eq!(lease_drops.load(Ordering::SeqCst), 1);
    let guard = entry.await.unwrap();
    assert_eq!(guard.prepares, 2);
    assert!(Arc::ptr_eq(&guard.generation, &old));
    assert!(old.replacement_ready().unwrap());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    drop(guard);
    retirement.await.unwrap();
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
}

#[tokio::test]
async fn entry_rechecks_the_current_generation_after_its_old_join() {
    let control = CoreControl::default();
    let old = generation(&control, 7);
    let new = generation(&control, 8);
    let store_drops = Arc::new(AtomicUsize::new(0));
    let lease_drops = Arc::new(AtomicUsize::new(0));
    let slot = Arc::new(tokio::sync::Mutex::new(EntrySlot {
        generation: old.clone(),
        store: Some(EntryDrop(store_drops.clone())),
        external_lease: Some(EntryDrop(lease_drops.clone())),
        prepares: 0,
    }));
    let (release_tx, release_rx) = oneshot::channel();
    let target = old.clone();
    let mut retiring = Box::pin(old.retire(move || async move {
        release_rx.await.unwrap();
        assert!(target.destruction_observed());
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retiring).is_pending());
    let cx = entry_context();
    let mut entry = Box::pin(lock_for_entry(&slot, &cx, false, EntrySlot::prepare));
    assert!(futures_util::poll!(&mut entry).is_pending());
    // Another entry can hold the free mutex while the first waits for join.
    let mut winner = slot
        .try_lock()
        .expect("entry must release the instance mutex");
    let shared_join = completion(&old);
    release_tx.send(()).unwrap();
    assert_eq!(shared_join.await, Ok(()));
    assert!(old.replacement_ready().unwrap());
    let new_store_drops = Arc::new(AtomicUsize::new(0));
    let new_lease_drops = Arc::new(AtomicUsize::new(0));
    winner.generation = new.clone();
    winner.store = Some(EntryDrop(new_store_drops.clone()));
    winner.external_lease = Some(EntryDrop(new_lease_drops.clone()));
    assert!(futures_util::poll!(&mut entry).is_pending());
    drop(winner);
    let guard = entry.await.unwrap();
    assert!(Arc::ptr_eq(&guard.generation, &new));
    assert_eq!(guard.prepares, 2);
    assert!(new.is_live());
    assert_eq!(new_store_drops.load(Ordering::SeqCst), 0);
    assert_eq!(new_lease_drops.load(Ordering::SeqCst), 0);
    drop(guard);
    retiring.await.unwrap();
    // A late observer of old g never selects the new slot/generation for work.
    old.retire(|| async { panic!("old cleanup must not target new g") })
        .await
        .unwrap();
    assert!(new.is_live());
    assert!(!new.destruction_observed());
}

#[tokio::test]
async fn entry_expired_join_is_not_renewed_or_falsely_succeeded() {
    let control = CoreControl::default();
    let old = generation(&control, 1);
    let (release_tx, release_rx) = oneshot::channel();
    let witness = old.clone();
    let mut retirement = Box::pin(old.retire(move || async move {
        release_rx.await.unwrap();
        witness.destroyed();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retirement).is_pending());
    drop(retirement);
    let original_expired = Instant::now();
    {
        let mut state = old.state.lock().unwrap();
        let State::Retiring { deadline, .. } = &mut *state else {
            panic!()
        };
        *deadline = original_expired;
    }
    let slot = tokio::sync::Mutex::new(old.clone());
    let cx = entry_context();
    assert!(
        lock_for_entry(&slot, &cx, false, |g| Ok(Some(g.clone())))
            .await
            .is_err()
    );
    assert!(slot.try_lock().is_ok());
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert!(!old.replacement_ready().unwrap());
    {
        let state = old.state.lock().unwrap();
        let State::Retiring { deadline, .. } = &*state else {
            panic!()
        };
        assert_eq!(*deadline, original_expired);
    }
    let physical_join = completion(&old);
    release_tx.send(()).unwrap();
    assert_eq!(physical_join.await, Ok(()));
    assert!(old.replacement_ready().unwrap());
    // The earlier failed entry remains failed. No per-handle receipt is edited.
}

#[tokio::test]
async fn entry_cancellation_retains_the_task_and_releases_the_mutex_and_waiter() {
    let control = CoreControl::default();
    let old = generation(&control, 1);
    let (release_tx, release_rx) = oneshot::channel();
    let witness = old.clone();
    let mut retiring = Box::pin(old.retire(move || async move {
        release_rx.await.unwrap();
        witness.destroyed();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retiring).is_pending());
    drop(retiring);
    let slot = tokio::sync::Mutex::new(old.clone());
    let cx = entry_context();
    let mut entry = Box::pin(lock_for_entry(&slot, &cx, false, |g| Ok(Some(g.clone()))));
    assert!(futures_util::poll!(&mut entry).is_pending());
    assert_eq!(control.usage().count(ControlKind::Waiter), 1);
    cx.cancel().cancel();
    assert!(entry.await.is_err());
    assert!(slot.try_lock().is_ok());
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    let physical_join = completion(&old);
    release_tx.send(()).unwrap();
    assert_eq!(physical_join.await, Ok(()));
    assert!(old.replacement_ready().unwrap());
}

#[tokio::test]
async fn entry_reentrant_busy_and_original_expiry_do_not_prepare_or_spawn() {
    let control = CoreControl::default();
    let old = generation(&control, 1);
    let slot = tokio::sync::Mutex::new(old.clone());
    let held = slot.lock().await;
    let cx = entry_context();
    let error = lock_for_entry(&slot, &cx, true, |_| panic!("busy nested prepare"))
        .await
        .err()
        .expect("nested entry remains immediate conflict");
    assert_eq!(
        error
            .downcast_ref::<tobkiri_flow::StepError>()
            .unwrap()
            .code,
        "conflict"
    );
    drop(held);
    let expired = entry_context().cap_deadline(std::time::Instant::now());
    let error = lock_for_entry(&slot, &expired, false, |_| panic!("expired entry prepare"))
        .await
        .err()
        .expect("original request deadline remains binding");
    assert!(matches!(
        error.downcast_ref::<tobkiri_gate::GateError>(),
        Some(tobkiri_gate::GateError::Deadline)
    ));
    assert!(old.is_live());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

#[tokio::test]
async fn join_existing_cannot_start_cleanup_or_turn_failed_join_into_success() {
    let control = CoreControl::default();
    let live = generation(&control, 1);
    assert!(live.join_existing().await.is_err());
    assert!(live.is_live());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    let failed = generation(&control, 2);
    let witness = failed.clone();
    assert!(
        failed
            .retire(move || async move {
                witness.destroyed();
                bail!("actual task failure after physical destruction")
            })
            .await
            .is_err()
    );
    assert!(failed.destruction_observed());
    assert!(failed.join_existing().await.is_err());
    let slot = tokio::sync::Mutex::new(failed.clone());
    assert!(
        lock_for_entry(&slot, &entry_context(), false, |g| Ok(Some(g.clone())))
            .await
            .is_err()
    );
    assert!(!failed.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

#[tokio::test]
async fn entry_waiter_quota_failure_keeps_one_existing_task_without_dispatch() {
    let control = CoreControl::new(CoreControlLimits {
        max_waiters: 0,
        ..CoreControlLimits::default()
    })
    .unwrap();
    let old = generation(&control, 1);
    let (release_tx, release_rx) = oneshot::channel();
    let witness = old.clone();
    assert!(
        old.retire(move || async move {
            release_rx.await.unwrap();
            witness.destroyed();
            Ok(())
        })
        .await
        .is_err()
    );
    let slot = tokio::sync::Mutex::new(old.clone());
    assert!(
        lock_for_entry(&slot, &entry_context(), false, |g| Ok(Some(g.clone())))
            .await
            .is_err()
    );
    assert!(slot.try_lock().is_ok());
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
    let physical_join = completion(&old);
    release_tx.send(()).unwrap();
    assert_eq!(physical_join.await, Ok(()));
    assert!(old.replacement_ready().unwrap());
}

#[derive(Clone, Copy)]
enum ExpectedWakeReceipt {
    Retiring,
    Joined,
    Unstarted,
    Unknown,
}

/// Cancellation can synchronously invoke foreign wakers. Inspect only through
/// try_lock so a notification under the receipt guard fails without deadlock.
struct ReceiptWake {
    generation: Arc<GenerationRetirement>,
    expected: ExpectedWakeReceipt,
    destroyed: bool,
    observed: AtomicBool,
    coherent: AtomicBool,
}
impl ReceiptWake {
    fn observe(&self) {
        let coherent = self.generation.state.try_lock().is_ok_and(|state| {
            matches!(
                (self.expected, &*state),
                (ExpectedWakeReceipt::Retiring, State::Retiring { .. })
                    | (ExpectedWakeReceipt::Joined, State::Joined)
                    | (ExpectedWakeReceipt::Unstarted, State::Unstarted)
                    | (ExpectedWakeReceipt::Unknown, State::Unknown)
            ) && self.generation.destruction_observed() == self.destroyed
        });
        self.coherent.store(coherent, Ordering::SeqCst);
        self.observed.store(true, Ordering::SeqCst);
    }
}
impl std::task::Wake for ReceiptWake {
    fn wake(self: Arc<Self>) {
        self.observe();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.observe();
    }
}

#[tokio::test]
async fn retirement_publishes_original_join_before_guard_free_notification() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let witness = Arc::new(ReceiptWake {
        generation: generation.clone(),
        expected: ExpectedWakeReceipt::Retiring,
        destroyed: false,
        observed: AtomicBool::new(false),
        coherent: AtomicBool::new(false),
    });
    let waker = std::task::Waker::from(witness.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let token = generation.token();
    let mut notification = Box::pin(token.cancelled());
    assert!(notification.as_mut().poll(&mut context).is_pending());
    let (release_tx, release_rx) = oneshot::channel();
    let actual = generation.clone();
    let mut retirement = Box::pin(generation.retire(move || async move {
        release_rx.await.unwrap();
        actual.destroyed();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retirement).is_pending());
    assert!(witness.observed.load(Ordering::SeqCst));
    assert!(witness.coherent.load(Ordering::SeqCst));
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    assert!(!generation.destruction_observed());
    let original_join = completion(&generation);
    drop(retirement);
    release_tx.send(()).unwrap();
    assert_eq!(original_join.await, Ok(()));
    assert!(generation.replacement_ready().unwrap());
}

fn receipt_is_published_before_notification(
    expected: ExpectedWakeReceipt,
    destroyed: bool,
    update: impl FnOnce(&GenerationRetirement),
) {
    let generation = generation(&CoreControl::default(), 1);
    let witness = Arc::new(ReceiptWake {
        generation: generation.clone(),
        expected,
        destroyed,
        observed: AtomicBool::new(false),
        coherent: AtomicBool::new(false),
    });
    let waker = std::task::Waker::from(witness.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let token = generation.token();
    let mut notification = Box::pin(token.cancelled());
    assert!(notification.as_mut().poll(&mut context).is_pending());
    update(&generation);
    assert!(witness.observed.load(Ordering::SeqCst));
    assert!(witness.coherent.load(Ordering::SeqCst));
}

#[test]
fn actual_destruction_receipt_precedes_guard_free_notification() {
    receipt_is_published_before_notification(ExpectedWakeReceipt::Joined, true, |generation| {
        generation.destroyed();
    });
}

#[test]
fn unstarted_receipt_precedes_notification_without_claiming_store_destruction() {
    receipt_is_published_before_notification(ExpectedWakeReceipt::Unstarted, false, |generation| {
        generation.unstarted()
    });
}

#[test]
fn missing_runtime_rejects_before_retirement_and_refunds_task_admission() {
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let result = generation
        .retire(|| async { panic!("work without owning runtime") })
        .now_or_never()
        .expect("runtime rejection precedes every async wait");
    assert!(result.is_err());
    assert!(generation.is_live());
    assert!(!generation.token().is_cancelled());
    assert!(!generation.destruction_observed());
    assert!(!generation.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
}

#[tokio::test]
async fn construction_panic_keeps_unknown_and_notifies_guard_free_without_a_join() {
    let _owning_runtime = tokio::runtime::Handle::try_current().unwrap();
    let control = CoreControl::default();
    let generation = generation(&control, 1);
    let starts = Arc::new(AtomicUsize::new(0));
    let witness = Arc::new(ReceiptWake {
        generation: generation.clone(),
        expected: ExpectedWakeReceipt::Unknown,
        destroyed: false,
        observed: AtomicBool::new(false),
        coherent: AtomicBool::new(false),
    });
    let waker = std::task::Waker::from(witness.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let token = generation.token();
    let mut notification = Box::pin(token.cancelled());
    assert!(notification.as_mut().poll(&mut context).is_pending());
    let calls = starts.clone();
    let error = generation
        .retire(move || -> std::future::Ready<Result<()>> {
            calls.fetch_add(1, Ordering::SeqCst);
            panic!("retirement future construction failed");
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Store retirement spawn failed"));
    assert!(witness.observed.load(Ordering::SeqCst));
    assert!(witness.coherent.load(Ordering::SeqCst));
    assert!(token.is_cancelled());
    assert!(!generation.is_live());
    assert!(!generation.destruction_observed());
    assert!(!generation.replacement_ready().unwrap());
    assert!(matches!(*generation.state.lock().unwrap(), State::Unknown));
    assert_eq!(control.usage().count(ControlKind::Task), 0);
    assert_eq!(control.usage().count(ControlKind::Waiter), 0);
    assert!(
        generation
            .retire(|| async { panic!("unknown attempt must not retry") })
            .await
            .is_err()
    );
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!generation.destruction_observed());
}

#[test]
fn inline_seal_is_not_destruction_or_a_join_and_unknown_stays_unknown() {
    let control = CoreControl::default();
    let inline = generation(&control, 1);
    inline.seal_inline().unwrap();
    assert!(!inline.is_live());
    assert!(!inline.token().is_cancelled());
    assert!(!inline.destruction_observed());
    assert!(!inline.replacement_ready().unwrap());
    assert!(matches!(
        *inline.state.lock().unwrap(),
        State::InlineDropping
    ));
    // Only this unit receipt's original destruction producer publishes it;
    // seal_inline supplies neither physical proof nor a provider frame.
    inline.destroyed();
    assert!(inline.replacement_ready().unwrap());
    let unknown = generation(&control, 2);
    *unknown.state.lock().unwrap() = State::Unknown;
    assert!(unknown.seal_inline().is_err());
    unknown.destroyed();
    assert!(unknown.destruction_observed());
    assert!(!unknown.replacement_ready().unwrap());
    assert!(matches!(*unknown.state.lock().unwrap(), State::Unknown));
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

#[tokio::test]
async fn inline_store_drop_preserves_the_original_retirement_join() {
    let control = CoreControl::default();
    let receipt = generation(&control, 1);
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let actual = receipt.clone();
    let mut retiring = Box::pin(receipt.retire(move || async move {
        actual.seal_inline().unwrap();
        actual.destroyed();
        dropped_tx.send(()).unwrap();
        release_rx.await.unwrap();
        Ok(())
    }));
    assert!(futures_util::poll!(&mut retiring).is_pending());
    dropped_rx.await.unwrap();
    assert!(receipt.destruction_observed());
    assert!(!receipt.replacement_ready().unwrap());
    assert!(matches!(
        *receipt.state.lock().unwrap(),
        State::Retiring { .. }
    ));
    assert_eq!(control.usage().count(ControlKind::Task), 1);
    release_tx.send(()).unwrap();
    retiring.await.unwrap();
    assert!(receipt.replacement_ready().unwrap());
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

#[test]
fn coherent_slot_lookup_rejects_mixed_counter_and_substituted_receipt() {
    let control = CoreControl::default();
    let actual = generation(&control, 1);
    let other = generation(&control, 1);
    let slot = Mutex::new(Some(actual.clone()));
    let counter = AtomicU64::new(1);
    let observed = observe_current_generation(
        &slot,
        &counter,
        &actual.pack,
        &actual.hash,
        1,
        Some(&actual),
        true,
    )
    .unwrap();
    assert!(Arc::ptr_eq(&observed, &actual));
    assert!(
        observe_current_generation(
            &slot,
            &counter,
            &actual.pack,
            &actual.hash,
            1,
            Some(&other),
            true
        )
        .is_err()
    );
    counter.store(2, Ordering::Release);
    assert!(
        observe_current_generation(
            &slot,
            &counter,
            &actual.pack,
            &actual.hash,
            1,
            Some(&actual),
            true
        )
        .is_err()
    );
    counter.store(1, Ordering::Release);
    actual.seal_inline().unwrap();
    assert!(
        observe_current_generation(
            &slot,
            &counter,
            &actual.pack,
            &actual.hash,
            1,
            Some(&actual),
            true
        )
        .is_err()
    );
    assert!(
        observe_current_generation(
            &slot,
            &counter,
            &actual.pack,
            &actual.hash,
            1,
            Some(&actual),
            false
        )
        .is_ok()
    );
    assert!(!actual.destruction_observed());
}

#[test]
fn publication_requires_exact_observed_previous_join_without_polling_it() {
    let control = CoreControl::default();
    let first = generation(&control, 1);
    let next = generation(&control, 2);
    let slot = Mutex::new(None);
    let counter = AtomicU64::new(0);
    publish_current_generation(&slot, &counter, None, &first).unwrap();
    assert_eq!(counter.load(Ordering::Acquire), 1);
    assert!(publish_current_generation(&slot, &counter, Some(&first), &next).is_err());
    first.seal_inline().unwrap();
    assert!(publish_current_generation(&slot, &counter, Some(&first), &next).is_err());
    first.destroyed();
    assert!(first.replacement_ready().unwrap());
    let substituted = generation(&control, 1);
    substituted.destroyed();
    assert!(publish_current_generation(&slot, &counter, Some(&substituted), &next).is_err());
    publish_current_generation(&slot, &counter, Some(&first), &next).unwrap();
    let observed = observe_current_generation(
        &slot,
        &counter,
        &next.pack,
        &next.hash,
        2,
        Some(&next),
        true,
    )
    .unwrap();
    assert!(Arc::ptr_eq(&observed, &next));
    assert_eq!(counter.load(Ordering::Acquire), 2);
    assert_eq!(control.usage().count(ControlKind::Task), 0);
}

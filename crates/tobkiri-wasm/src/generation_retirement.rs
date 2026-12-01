//! Cleanup knowledge for one actual Store generation, never a dispatch grant.
use anyhow::{Context, Result, bail};
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tobkiri_canon::ids::{PackHash, PackId};
use tobkiri_gate::{ControlKind, ControlReservation, CoreControl};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

type Completion = Shared<BoxFuture<'static, Result<(), ()>>>;

enum State {
    Live,
    Retiring {
        deadline: Instant,
        completion: Completion,
    },
    Joined,
    // No actual Store was installed, so this is not a destruction receipt.
    Unstarted,
    Unknown,
}

pub(crate) struct GenerationRetirement {
    pack: PackId,
    hash: PackHash,
    number: u64,
    token: CancellationToken,
    destroyed: AtomicBool,
    state: Mutex<State>,
    control: CoreControl,
    _registration: ControlReservation,
}

impl GenerationRetirement {
    pub(crate) fn new(
        control: &CoreControl,
        pack: &PackId,
        hash: &PackHash,
        number: u64,
    ) -> Result<Arc<Self>> {
        if number == 0 {
            bail!("invalid Store generation")
        }
        let registration = control.reserve(ControlKind::Registration, 1024)?;
        Ok(Arc::new(Self {
            pack: pack.clone(),
            hash: hash.clone(),
            number,
            token: CancellationToken::new(),
            destroyed: AtomicBool::new(false),
            state: Mutex::new(State::Live),
            control: control.clone(),
            _registration: registration,
        }))
    }
    pub(crate) fn number(&self) -> u64 {
        self.number
    }
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }
    pub(crate) fn matches(&self, pack: &PackId, hash: &PackHash, number: u64) -> bool {
        &self.pack == pack && &self.hash == hash && self.number == number
    }
    pub(crate) fn is_live(&self) -> bool {
        !self.token.is_cancelled()
            && self
                .state
                .lock()
                .is_ok_and(|state| matches!(*state, State::Live))
    }
    /// Called only after the exact owned Store AND external physical lease drop.
    pub(crate) fn destroyed(&self) {
        self.destroyed.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() {
            if matches!(*state, State::Live) {
                *state = State::Joined;
            }
            // An existing retirement task must still be joined.
        }
        // Publish the actual receipt before waking; a synchronous observer
        // may inspect it and must never run under our state guard.
        self.token.cancel();
    }
    pub(crate) fn unstarted(&self) {
        if let Ok(mut state) = self.state.lock() {
            if matches!(*state, State::Live) {
                *state = State::Unstarted;
            }
        }
        // No Store was installed. Publish only that fact before notification.
        self.token.cancel();
    }
    pub(crate) fn destruction_observed(&self) -> bool {
        self.destroyed.load(Ordering::Acquire)
    }
    fn complete(&self, result: Result<(), ()>) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Store retirement state poisoned"))?;
        if result.is_ok() && self.destruction_observed() {
            *state = State::Joined;
            Ok(())
        } else {
            *state = State::Unknown;
            bail!("Store retirement completion unknown")
        }
    }
    /// Poll only an existing task receipt. Never start cleanup or wait here.
    pub(crate) fn replacement_ready(&self) -> Result<bool> {
        let completion = {
            let state = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("Store retirement state poisoned"))?;
            match &*state {
                State::Joined | State::Unstarted => return Ok(true),
                State::Retiring { completion, .. } => completion.clone(),
                State::Live | State::Unknown => return Ok(false),
            }
        };
        match completion.now_or_never() {
            Some(result) => self.complete(result).map(|()| true),
            None => Ok(false),
        }
    }
    /// Await an already-started retirement for replacement readiness. Never
    /// select a cleanup target or create a new task/grace from an entry request.
    /// The explicit Unstarted state permits initial creation, not a destruction
    /// receipt; an absent Store or a generation mismatch is never inferred here.
    pub(crate) async fn join_existing(&self) -> Result<()> {
        // A physically joined late task is usable for replacement, just as in
        // replacement_ready. This does not edit any per-handle unknown receipt.
        if self.replacement_ready()? {
            return Ok(());
        }
        let (deadline, completion) = {
            let state = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("Store retirement state poisoned"))?;
            match &*state {
                State::Joined | State::Unstarted => return Ok(()),
                State::Retiring {
                    deadline,
                    completion,
                } => (*deadline, completion.clone()),
                State::Live | State::Unknown => bail!("Store retirement completion unknown"),
            }
        };
        let _waiter = self.control.reserve(ControlKind::Waiter, 256)?;
        let result = tokio::time::timeout_at(deadline, completion)
            .await
            .context("Store retirement completion unknown")?;
        self.complete(result)
    }
    /// One task per actual generation. Dropped waiters keep its shared join.
    /// All waiters use the first task's absolute deadline, not a new grace.
    pub(crate) async fn retire<F, Fut>(self: &Arc<Self>, work: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let (deadline, completion, notify) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("Store retirement state poisoned"))?;
            match &*state {
                State::Joined => return Ok(()),
                State::Unstarted | State::Unknown => bail!("Store retirement completion unknown"),
                State::Retiring {
                    deadline,
                    completion,
                } => (*deadline, completion.clone(), false),
                State::Live => {
                    // Admission failure is not retirement. Leave the original
                    // live Store/token untouched until its real task is funded
                    // and the owning runtime is available.
                    let task_control = self.control.reserve(ControlKind::Task, 4096)?;
                    let runtime = tokio::runtime::Handle::try_current()
                        .context("Store retirement runtime unavailable")?;
                    *state = State::Unknown;
                    let task = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let future = work();
                        runtime.spawn(async move {
                            let _task_control = task_control;
                            future.await
                        })
                    })) {
                        Ok(task) => task,
                        Err(_) => {
                            // Construction/spawn entered an uncertain attempt.
                            // Keep Unknown sticky and notify outside the guard;
                            // no actual Join or physical proof exists to retry.
                            drop(state);
                            self.token.cancel();
                            bail!("Store retirement spawn failed");
                        }
                    };
                    let completion = async move {
                        match task.await {
                            Ok(Ok(())) => Ok(()),
                            _ => Err(()),
                        }
                    }
                    .boxed()
                    .shared();
                    let deadline = Instant::now() + std::time::Duration::from_secs(2);
                    *state = State::Retiring {
                        deadline,
                        completion: completion.clone(),
                    };
                    (deadline, completion, true)
                }
            }
        };
        // The original Join and its one absolute grace are now retained.
        // Notification is outside the receipt guard, before any waiter can
        // fail admission or abandon its observation of that same work.
        if notify {
            self.token.cancel();
        }
        let _waiter = self.control.reserve(ControlKind::Waiter, 256)?;
        let result = tokio::time::timeout_at(deadline, completion)
            .await
            .context("Store retirement completion unknown")?;
        self.complete(result)
    }
}

/// Acquire a new entry's instance without holding its mutex across the old
/// generation's physical join. `prepare` is fixed host bookkeeping, not guest
/// code; every reacquisition must inspect the actual current generation again.
pub(crate) async fn lock_for_entry<'a, T>(
    slot: &'a tokio::sync::Mutex<T>,
    cx: &tobkiri_gate::CallCx,
    reentrant: bool,
    mut prepare: impl FnMut(&mut T) -> Result<Option<Arc<GenerationRetirement>>>,
) -> Result<tokio::sync::MutexGuard<'a, T>> {
    loop {
        cx.check_active()?;
        let mut instance = if reentrant {
            slot.try_lock().map_err(|_| {
                tobkiri_flow::StepError::new(
                    "conflict",
                    "nested component has no free instance capacity",
                )
            })?
        } else {
            tokio::select! {
                _ = cx.cancel().cancelled() => bail!("component call cancelled while waiting"),
                _ = tokio::time::sleep_until(cx.deadline().into()) => bail!("original component deadline elapsed while waiting"),
                instance = slot.lock() => instance,
            }
        };
        cx.check_active()?;
        let Some(previous) = prepare(&mut instance)? else {
            return Ok(instance);
        };
        // The captured generation's existing task itself may need this mutex.
        // Retain only its Arc, not the instance guard, while observing the join.
        drop(instance);
        tokio::select! {
            _ = cx.cancel().cancelled() => bail!("component call cancelled while joining retirement"),
            _ = tokio::time::sleep_until(cx.deadline().into()) => bail!("original component deadline elapsed while joining retirement"),
            joined = previous.join_existing() => joined?,
        }
        // No new deadline or cleanup target. Reacquire and prepare the actual
        // slot: another entry may already have installed a different generation.
    }
}

#[cfg(test)]
mod tests;

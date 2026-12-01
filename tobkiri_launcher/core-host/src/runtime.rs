use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use tobkiri_core::{
    CanonValue, Core, CoreBuffer, CoreConfig, CoreError, Digest, HostIo, ProfileStartBinding,
    Session, UiInvokeRequest, UiOperationCloseHandle, UiOperationPreparation,
    UiOperationTermination, Variant,
    ids::{OpName, PackHash, ProfileId, ShapeRef, UiSessionId},
    parse,
};
use tokio_util::sync::CancellationToken;

use crate::{
    HostCaller, HostError, PackAssetRequest, core_error,
    transport::{TransportTickets, copy_core_buffer, escaped_envelope_bound},
};

/// Trusted frontend metadata derived exclusively from a Core UI attachment.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiFrame {
    pub ui_session_id: UiSessionId,
    pub generation: u64,
    pub pack_hash: String,
    pub entry: String,
    pub platform: &'static str,
}

/// Host-minted flow ticket paired with a bounded CoreBuffer host copy.
/// `ticket_id` is exposed only to the trusted Launcher, never to the Pack frame.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiTransportResponse {
    pub namespace: String,
    pub generation: u64,
    pub receiver: UiSessionId,
    pub ticket_id: u64,
    pub payload: String,
}

/// Namespaced logical flow ticket for an operation whose payload is null.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiTransportTicket {
    pub namespace: String,
    pub generation: u64,
    pub receiver: UiSessionId,
    pub ticket_id: u64,
}

/// Borrowed routing metadata only; constructing it proves no authority.
/// Each accepting API still validates the caller, namespace, generation and
/// receiver against the current native/Core records before dispatch.
#[derive(Clone, Copy, Debug)]
pub struct UiRoute<'a> {
    pub namespace: &'a str,
    pub generation: u64,
    pub receiver: &'a str,
}

/// Exact operation identity accepted by the trusted native registration
/// handshake. The frame's request ID remains correlation metadata only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiOperationKind {
    Invoke,
    StreamPull,
    StreamCancel,
}

impl UiOperationKind {
    pub fn parse(value: &str) -> Result<Self, HostError> {
        match value {
            "invoke" => Ok(Self::Invoke),
            "stream-pull" => Ok(Self::StreamPull),
            "stream-cancel" => Ok(Self::StreamCancel),
            _ => Err(HostError::Invalid),
        }
    }
}

/// ACK for a closed host-side registration handshake. It has no flow ticket
/// and does not account for Core allocation lifetime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiOperationRegistration {
    namespace: String,
    generation: u64,
    receiver: UiSessionId,
    id: u64,
    kind: UiOperationKind,
    handle: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OperationScope {
    namespace: String,
    generation: u64,
    receiver: UiSessionId,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OperationKey {
    scope: OperationScope,
    id: u64,
    kind: UiOperationKind,
    handle: Option<u64>,
}

impl OperationKey {
    fn new(
        namespace: &str,
        generation: u64,
        receiver: UiSessionId,
        id: u64,
        kind: UiOperationKind,
        handle: Option<u64>,
    ) -> Self {
        Self {
            scope: OperationScope {
                namespace: namespace.to_owned(),
                generation,
                receiver,
            },
            id,
            kind,
            handle,
        }
    }

    fn registration(&self) -> UiOperationRegistration {
        UiOperationRegistration {
            namespace: self.scope.namespace.clone(),
            generation: self.scope.generation,
            receiver: self.scope.receiver.clone(),
            id: self.id,
            kind: self.kind,
            handle: self.handle,
        }
    }
}

// Bound only the native registration-to-dispatch handshake, using the Pack UI
// SDK's maximum request timeout (its default is 30 seconds). Repeated ACKs do
// not renew it. Claimed Core work has no TTL: its slot and exact Session remain
// in custody until actual completion, including cancelled or unknown work.
const REGISTERED_OPERATION_TTL: Duration = Duration::from_secs(300);

enum OperationPhase {
    // Internal admission only: no ACK exists before the original Core owner.
    Preparing {
        expires_at: Instant,
        cancel: CancellationToken,
    },
    Registered {
        cancel_requested: bool,
        expires_at: Instant,
    },
    Running {
        cancel_requested: bool,
        cancel: CancellationToken,
    },
    Retired,
}

struct OperationRecord {
    identity: u64,
    phase: OperationPhase,
    preparation: Option<UiOperationPreparation>,
    external: Option<CancellationToken>,
    preparation_taken: bool,
    termination: Option<UiOperationTermination>,
    retirement: Option<UiOperationTermination>,
    // A claimed native task retains its exact Session even if its runtime is
    // lost. Such an unknown completion must never free a Running slot.
    session: Option<Arc<Session>>,
    close_control: Option<UiOperationCloseHandle>,
}

struct ActiveSession {
    generation: u64,
    session: Arc<Session>,
    runtime: tokio::runtime::Handle,
    activation_observation: Option<ActivationObservation>,
}

struct ActivationObservation {
    stop: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

impl Drop for ActivationObservation {
    fn drop(&mut self) {
        // The wrapper can be dropped without an explicit native stop. End the
        // passive observer in that case; it holds only Weak runtime owners and
        // must not keep the ticket registry alive indefinitely.
        self.stop.cancel();
        self.join.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupPhase {
    Pending,
    Running,
    Failed,
}

struct RetiringSession {
    active: ActiveSession,
    phase: CleanupPhase,
}

#[derive(Default)]
struct SessionRetirement {
    generation: u64,
    session: Option<Arc<Session>>,
    observer_stop: Option<CancellationToken>,
}

#[derive(Default)]
struct SessionCustody {
    active: Option<ActiveSession>,
    // Publication requires this slot to be free. Moving active into it can
    // therefore never fail because another cleanup consumed its capacity.
    retiring: Option<RetiringSession>,
}

#[derive(Default)]
struct OperationState {
    next_identity: u64,
    active: BTreeMap<OperationKey, OperationRecord>,
    // One bounded high-water value per receiver seen in this generation.
    // Detach keeps its tombstone until generation retirement so a registration
    // already racing with detach cannot resurrect the receiver. A full
    // registration consumes its monotonic ID too, so it cannot be replayed.
    highwater: BTreeMap<OperationScope, u64>,
    closed: BTreeSet<OperationScope>,
    sessions: SessionCustody,
}

#[derive(Default)]
struct OperationRegistry {
    state: Mutex<OperationState>,
    cleanup_changed: tokio::sync::Notify,
    #[cfg(test)]
    dispatch_hook: Mutex<Option<DispatchHook>>,
}

// Fixed extraction storage uses the existing four-operation bound. No callback,
// token wake, Core owner destruction or Session final Drop runs under state.
#[derive(Default)]
struct OperationEffects {
    removed: [Option<OperationRecord>; crate::transport::MAX_HOST_INFLIGHT],
    stored_keys: [Option<OperationKey>; crate::transport::MAX_HOST_INFLIGHT],
    highwater: [Option<(OperationScope, u64)>; crate::transport::MAX_HOST_UI_ATTACHMENTS],
    closed: [Option<OperationScope>; crate::transport::MAX_HOST_UI_ATTACHMENTS],
    released: [Option<CancellationToken>; crate::transport::MAX_HOST_INFLIGHT],
    delivery: [Option<(u64, CancellationToken, Option<UiOperationCloseHandle>)>;
        crate::transport::MAX_HOST_INFLIGHT],
}
impl OperationEffects {
    fn extract(
        &mut self,
        active: &mut BTreeMap<OperationKey, OperationRecord>,
        key: &OperationKey,
    ) -> Option<OperationRecord> {
        active.remove_entry(key).map(|(key, record)| {
            *self
                .stored_keys
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("bounded stored keys") = Some(key);
            record
        })
    }
    fn remove(&mut self, record: OperationRecord) {
        *self
            .removed
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("bounded removals") = Some(record);
    }
    fn release(&mut self, cancel: CancellationToken) {
        *self
            .released
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("bounded token moves") = Some(cancel);
    }
    fn wake(
        &mut self,
        identity: u64,
        cancel: CancellationToken,
        control: Option<UiOperationCloseHandle>,
    ) {
        if self
            .delivery
            .iter()
            .flatten()
            .any(|(existing, _, _)| *existing == identity)
        {
            return;
        }
        *self
            .delivery
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("bounded deliveries") = Some((identity, cancel, control));
    }
}
impl Drop for OperationEffects {
    fn drop(&mut self) {
        for slot in &mut self.delivery {
            if let Some((_, cancel, control)) = slot.take() {
                if let Some(control) = control {
                    let _ = control.deliver();
                } else {
                    cancel.cancel();
                }
            }
        }
        for slot in &mut self.removed {
            if let Some(mut record) = slot.take() {
                if let Some(control) = &record.close_control {
                    let _ = control.deliver();
                } else if record.termination.is_some()
                    && let OperationPhase::Preparing { cancel, .. }
                    | OperationPhase::Running { cancel, .. } = &record.phase
                {
                    cancel.cancel();
                }
                record.phase = OperationPhase::Retired;
                // Core's funded last owner retains any still-owed/Unknown duty.
                drop(record);
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum DispatchBoundary {
    AfterPublish,
    AfterClaim,
}
#[cfg(test)]
struct DispatchHook {
    boundary: DispatchBoundary,
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

struct RegistrationPreparation {
    identity: u64,
    session: Arc<Session>,
    cancel: CancellationToken,
}

enum RegistrationStart {
    Existing(UiOperationRegistration),
    Prepare(RegistrationPreparation),
}

struct PreparedDispatch {
    identity: u64,
    session: Arc<Session>,
    runtime: tokio::runtime::Handle,
    owner: UiOperationPreparation,
}

// Owns the pre-spawn IPC interval, including a dropped publication future.
// Once Running is committed the native record takes over physical custody.
struct PreparationGuard {
    registry: Arc<OperationRegistry>,
    identity: u64,
    armed: bool,
}
impl Drop for PreparationGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.registry.retire_abandoned_preparation(self.identity);
        }
    }
}

// Waiter loss and spawn uncertainty accept a fixed cause under the SAME
// registry boundary as completion. Only original funded handle clones move.
struct WaiterControl {
    registry: Arc<OperationRegistry>,
    identity: u64,
    control: UiOperationCloseHandle,
}
impl WaiterControl {
    fn terminate(&self, cause: UiOperationTermination) {
        match self.registry.state.lock() {
            Ok(mut state) => {
                if let Some(record) = state
                    .active
                    .values_mut()
                    .find(|record| record.identity == self.identity)
                {
                    OperationRegistry::accept(record, cause);
                } else {
                    // Physical work may already have returned while its IPC
                    // response was lost. The exact handle still owns that duty.
                    self.control.accept(cause);
                }
            }
            Err(poisoned) => {
                // Poison is uncertainty, never permission to dispatch. Retain
                // the record and accept only on the existing exact owner.
                let guard = poisoned.into_inner();
                self.control.accept(UiOperationTermination::Unknown);
                drop(guard);
            }
        }
        let _ = self.control.deliver();
    }
    fn cancel(&self) {
        self.terminate(UiOperationTermination::Manual);
    }
}

/// The caller owns only cancellation and the response receiver. Dropping an
/// IPC future leaves the bounded native task and its Running record intact.
struct OperationWaiter<T> {
    cancel: CancellationToken,
    close_control: Option<WaiterControl>,
    cancel_on_drop: bool,
    response: tokio::sync::oneshot::Receiver<Result<T, HostError>>,
}

impl<T> OperationWaiter<T> {
    async fn wait(mut self) -> Result<T, HostError> {
        let result = (&mut self.response).await.map_err(|_| HostError::Core)?;
        // A successful invocation may have transferred its token into a live
        // Core stream. Normal response delivery must not cancel that stream.
        if result.is_ok() {
            self.cancel_on_drop = false;
        }
        result
    }
}

impl<T> Drop for OperationWaiter<T> {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            if let Some(control) = &self.close_control {
                control.cancel();
            } else {
                self.cancel.cancel();
            }
        }
    }
}

struct CleanupGuard {
    registry: Arc<OperationRegistry>,
    session: Arc<Session>,
    generation: u64,
    completed: bool,
}

impl CleanupGuard {
    fn complete(&mut self, successful: bool) {
        if let Ok(mut state) = self.registry.state.lock()
            && let Some(retiring) = state.sessions.retiring.as_mut()
            && retiring.active.generation == self.generation
            && Arc::ptr_eq(&retiring.active.session, &self.session)
        {
            if successful {
                state.sessions.retiring.take();
            } else {
                retiring.phase = CleanupPhase::Failed;
            }
        }
        self.completed = true;
        self.registry.cleanup_changed.notify_one();
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.complete(false);
        }
    }
}

impl OperationRegistry {
    #[cfg(test)]
    async fn pause_dispatch(&self, boundary: DispatchBoundary) {
        let hook = {
            let mut slot = self.dispatch_hook.lock().unwrap();
            if slot.as_ref().is_some_and(|hook| hook.boundary == boundary) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(hook) = hook {
            let _ = hook.reached.send(());
            let _ = hook.release.await;
        }
    }

    fn accept(record: &mut OperationRecord, cause: UiOperationTermination) {
        record.termination.get_or_insert(cause);
        if matches!(
            cause,
            UiOperationTermination::Shutdown | UiOperationTermination::Retired
        ) {
            record.retirement.get_or_insert(cause);
        }
        if let Some(control) = &record.close_control {
            // Core preserves its first reason AND independently accepts the
            // retired bit. Do not replay only the first reason here.
            control.accept(cause);
        }
        match &mut record.phase {
            OperationPhase::Registered {
                cancel_requested, ..
            }
            | OperationPhase::Running {
                cancel_requested, ..
            } => *cancel_requested = true,
            OperationPhase::Preparing { .. } | OperationPhase::Retired => {}
        }
    }

    fn cancel_pair(
        record: &OperationRecord,
    ) -> Option<(CancellationToken, Option<UiOperationCloseHandle>)> {
        let cancel = match &record.phase {
            // Before the original candidate exists, latch the fixed cause
            // only. Waking its external token early would make Core interpret
            // Deadline/Retired/Shutdown as a new Manual cancellation.
            OperationPhase::Preparing { .. } => return None,
            OperationPhase::Running { cancel, .. } => cancel.clone(),
            OperationPhase::Registered { .. } => record.external.as_ref()?.clone(),
            OperationPhase::Retired => return None,
        };
        Some((cancel, record.close_control.clone()))
    }

    fn expire_unclaimed(state: &mut OperationState, effects: &mut OperationEffects) {
        let now = Instant::now();
        // Preparing is not acknowledged. Keep its identity until the original
        // synchronous constructor returns, even after cancellation/retirement.
        for record in state.active.values_mut() {
            if matches!(&record.phase, OperationPhase::Preparing { expires_at, .. } if *expires_at <= now)
            {
                Self::accept(record, UiOperationTermination::Deadline);
                if let Some((cancel, control)) = Self::cancel_pair(record) {
                    effects.wake(record.identity, cancel, control);
                }
            }
        }
        for (key, mut record) in state.active.extract_if(.., |_, record| {
            matches!(&record.phase, OperationPhase::Registered { expires_at, .. } if *expires_at <= now)
        }) {
            Self::accept(&mut record, UiOperationTermination::Deadline);
            *effects.stored_keys.iter_mut().find(|slot| slot.is_none()).expect("bounded stored keys") = Some(key);
            effects.remove(record);
        }
    }

    fn check_new_key(state: &mut OperationState, key: &OperationKey) -> Result<(), HostError> {
        if state.closed.contains(&key.scope) {
            return Err(HostError::Cancelled);
        }
        if state
            .active
            .keys()
            .any(|active| active.scope == key.scope && active.id == key.id)
        {
            return Err(HostError::Duplicate);
        }
        if key.id <= state.highwater.get(&key.scope).copied().unwrap_or(0) {
            return Err(HostError::Duplicate);
        }
        if !state.highwater.contains_key(&key.scope)
            && state.highwater.len() >= crate::transport::MAX_HOST_UI_ATTACHMENTS
        {
            return Err(HostError::RegistrationFull);
        }
        if let Some(previous) = state.highwater.get_mut(&key.scope) {
            *previous = key.id;
        } else {
            state.highwater.insert(key.scope.clone(), key.id);
        }
        if state.active.len() >= crate::transport::MAX_HOST_INFLIGHT {
            return Err(HostError::RegistrationFull);
        }
        Ok(())
    }

    fn next_identity(state: &mut OperationState) -> Result<u64, HostError> {
        state.next_identity = state.next_identity.checked_add(1).ok_or(HostError::Limit)?;
        Ok(state.next_identity)
    }

    // Legacy StreamCancel and kernel-only tests retain their existing path.
    // Invoke/Pull production registration always uses begin/finish below.
    fn register(
        &self,
        key: OperationKey,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<UiOperationRegistration, HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            Self::expire_unclaimed(&mut state, &mut effects);
            (|| {
                if !generation_is_active() || state.closed.contains(&key.scope) {
                    return Err(HostError::Cancelled);
                }
                if state.active.contains_key(&key) {
                    return Ok(key.registration());
                }
                Self::check_new_key(&mut state, &key)?;
                let identity = Self::next_identity(&mut state)?;
                state.active.insert(
                    key.clone(),
                    OperationRecord {
                        identity,
                        phase: OperationPhase::Registered {
                            cancel_requested: false,
                            expires_at: Instant::now() + REGISTERED_OPERATION_TTL,
                        },
                        preparation: None,
                        external: None,
                        preparation_taken: false,
                        termination: None,
                        retirement: None,
                        session: None,
                        close_control: None,
                    },
                );
                Ok(key.registration())
            })()
        };
        drop(effects);
        result
    }

    fn begin_registration(
        &self,
        key: &OperationKey,
        session: &Arc<Session>,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<RegistrationStart, HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            Self::expire_unclaimed(&mut state, &mut effects);
            (|| {
                if !generation_is_active() || state.closed.contains(&key.scope) {
                    return Err(HostError::Cancelled);
                }
                let active = state.sessions.active.as_ref().ok_or(HostError::NoSession)?;
                if active.generation != key.scope.generation
                    || !Arc::ptr_eq(&active.session, session)
                {
                    return Err(HostError::Cancelled);
                }
                if let Some(record) = state.active.get(key) {
                    if matches!(&record.phase, OperationPhase::Preparing { .. }) {
                        return Err(HostError::Limit);
                    }
                    return Ok(RegistrationStart::Existing(key.registration()));
                }
                Self::check_new_key(&mut state, key)?;
                let identity = Self::next_identity(&mut state)?;
                let cancel = CancellationToken::new();
                state.active.insert(
                    key.clone(),
                    OperationRecord {
                        identity,
                        phase: OperationPhase::Preparing {
                            expires_at: Instant::now() + REGISTERED_OPERATION_TTL,
                            cancel: cancel.clone(),
                        },
                        preparation: None,
                        external: Some(cancel.clone()),
                        preparation_taken: false,
                        termination: None,
                        retirement: None,
                        session: Some(session.clone()),
                        close_control: None,
                    },
                );
                Ok(RegistrationStart::Prepare(RegistrationPreparation {
                    identity,
                    session: session.clone(),
                    cancel,
                }))
            })()
        };
        drop(effects);
        result
    }

    fn finish_registration(
        &self,
        key: &OperationKey,
        pending: RegistrationPreparation,
        preparation: Result<UiOperationPreparation, HostError>,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<UiOperationRegistration, HostError> {
        // Keep all fallible constructor results and final owners outside the guard.
        let (mut preparation, mut failure) = match preparation {
            Ok(owner) => (Some(owner), None),
            Err(error) => (None, Some(error)),
        };
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let current = generation_is_active()
                && !state.closed.contains(&key.scope)
                && state.sessions.active.as_ref().is_some_and(|active| {
                    active.generation == key.scope.generation
                        && Arc::ptr_eq(&active.session, &pending.session)
                });
            (|| {
                let record = state.active.get_mut(key).ok_or(HostError::Cancelled)?;
                if record.identity != pending.identity
                    || !record
                        .session
                        .as_ref()
                        .is_some_and(|session| Arc::ptr_eq(session, &pending.session))
                    || !matches!(&record.phase, OperationPhase::Preparing { .. })
                {
                    return Err(HostError::Cancelled);
                }
                if !current {
                    Self::accept(record, UiOperationTermination::Retired);
                }
                let expires_at = match &record.phase {
                    OperationPhase::Preparing { expires_at, .. } => *expires_at,
                    _ => unreachable!(),
                };
                if expires_at <= Instant::now() {
                    Self::accept(record, UiOperationTermination::Deadline);
                }
                if let Some(owner) = preparation.as_ref() {
                    if let Some(cause) = record.termination {
                        owner.accept(cause);
                    }
                    if let Some(cause) = record.retirement {
                        owner.accept(cause);
                    }
                }
                if record.termination.is_some() || preparation.is_none() {
                    if record.termination.is_none() {
                        Self::accept(record, UiOperationTermination::Unknown);
                    }
                    let removed = effects
                        .extract(&mut state.active, key)
                        .expect("same preparation record");
                    effects.remove(removed);
                    return Err(if current && preparation.is_none() {
                        failure.take().unwrap_or(HostError::Core)
                    } else {
                        HostError::Cancelled
                    });
                }
                let owner = preparation.take().expect("checked original preparation");
                record.close_control = Some(owner.close_handle());
                record.preparation = Some(owner);
                // Drop the old Preparing token only after leaving state.
                let old = std::mem::replace(
                    &mut record.phase,
                    OperationPhase::Registered {
                        cancel_requested: false,
                        expires_at,
                    },
                );
                if let OperationPhase::Preparing { cancel, .. } = old {
                    effects.release(cancel);
                }
                Ok(key.registration())
            })()
        };
        // A failed registration still owns and flushes the original candidate.
        if let Some(owner) = &preparation {
            let _ = owner.flush();
        }
        drop(effects);
        drop(preparation);
        result
    }

    /// Kernel-only legacy claim. Production Invoke/Pull use the prepared claim.
    #[cfg(test)]
    fn claim(
        &self,
        key: &OperationKey,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<CancellationToken, HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            Self::claim_locked(&mut state, key, generation_is_active, &mut effects)
        };
        drop(effects);
        result
    }

    fn claim_locked(
        state: &mut OperationState,
        key: &OperationKey,
        generation_is_active: impl FnOnce() -> bool,
        effects: &mut OperationEffects,
    ) -> Result<CancellationToken, HostError> {
        Self::expire_unclaimed(state, effects);
        if !generation_is_active() || state.closed.contains(&key.scope) {
            return Err(HostError::Cancelled);
        }
        let Some(record) = state.active.get(key) else {
            return Err(
                if state
                    .active
                    .keys()
                    .any(|active| active.scope == key.scope && active.id == key.id)
                    || state
                        .highwater
                        .get(&key.scope)
                        .is_some_and(|last| key.id <= *last)
                {
                    HostError::Duplicate
                } else {
                    HostError::Invalid
                },
            );
        };
        match &record.phase {
            OperationPhase::Registered {
                cancel_requested: true,
                ..
            } => {
                let removed = effects
                    .extract(&mut state.active, key)
                    .expect("same cancelled registration");
                effects.remove(removed);
                Err(HostError::Cancelled)
            }
            OperationPhase::Registered {
                cancel_requested: false,
                ..
            } => {
                let cancel = CancellationToken::new();
                state.active.get_mut(key).expect("same registration").phase =
                    OperationPhase::Running {
                        cancel_requested: false,
                        cancel: cancel.clone(),
                    };
                Ok(cancel)
            }
            OperationPhase::Preparing { .. }
            | OperationPhase::Running { .. }
            | OperationPhase::Retired => Err(HostError::Duplicate),
        }
    }

    fn take_preparation(
        &self,
        key: &OperationKey,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<PreparedDispatch, HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            Self::expire_unclaimed(&mut state, &mut effects);
            (|| {
                if !generation_is_active() || state.closed.contains(&key.scope) {
                    return Err(HostError::Cancelled);
                }
                let Some(active) = state.sessions.active.as_ref() else {
                    if let Some(mut record) = effects.extract(&mut state.active, key) {
                        Self::accept(&mut record, UiOperationTermination::Unknown);
                        effects.remove(record);
                    }
                    return Err(HostError::NoSession);
                };
                if active.generation != key.scope.generation {
                    if let Some(mut record) = effects.extract(&mut state.active, key) {
                        Self::accept(&mut record, UiOperationTermination::Retired);
                        effects.remove(record);
                    }
                    return Err(HostError::Cancelled);
                }
                let session = active.session.clone();
                let runtime = active.runtime.clone();
                let Some(record) = state.active.get_mut(key) else {
                    return Err(
                        if state
                            .highwater
                            .get(&key.scope)
                            .is_some_and(|last| key.id <= *last)
                        {
                            HostError::Duplicate
                        } else {
                            HostError::Invalid
                        },
                    );
                };
                if record.termination.is_some() {
                    let removed = effects
                        .extract(&mut state.active, key)
                        .expect("same cancelled preparation");
                    effects.remove(removed);
                    return Err(HostError::Cancelled);
                }
                if !matches!(
                    &record.phase,
                    OperationPhase::Registered {
                        cancel_requested: false,
                        ..
                    }
                ) || record.preparation_taken
                {
                    return Err(HostError::Duplicate);
                }
                if !record
                    .session
                    .as_ref()
                    .is_some_and(|original| Arc::ptr_eq(original, &session))
                {
                    return Err(HostError::Cancelled);
                }
                let owner = record.preparation.take().ok_or(HostError::Core)?;
                record.preparation_taken = true;
                Ok(PreparedDispatch {
                    identity: record.identity,
                    session,
                    runtime,
                    owner,
                })
            })()
        };
        drop(effects);
        result
    }

    fn retire_unstarted(
        &self,
        key: &OperationKey,
        identity: u64,
        cause: UiOperationTermination,
    ) -> Result<(), HostError> {
        let mut effects = OperationEffects::default();
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            if let Some(record) = state.active.get_mut(key)
                && record.identity == identity
                && matches!(&record.phase, OperationPhase::Registered { .. })
            {
                Self::accept(record, cause);
                let removed = effects
                    .extract(&mut state.active, key)
                    .expect("same unstarted preparation");
                effects.remove(removed);
            }
        }
        drop(effects);
        Ok(())
    }

    fn retire_abandoned_preparation(&self, identity: u64) -> Result<(), HostError> {
        let mut effects = OperationEffects::default();
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            for (key, record) in state.active.extract_if(.., |_, record| {
                if record.identity == identity
                    && matches!(&record.phase, OperationPhase::Registered { .. })
                {
                    Self::accept(record, UiOperationTermination::Unknown);
                    true
                } else {
                    false
                }
            }) {
                *effects
                    .stored_keys
                    .iter_mut()
                    .find(|slot| slot.is_none())
                    .expect("one original record") = Some(key);
                effects.remove(record);
            }
        }
        drop(effects);
        Ok(())
    }

    async fn spawn_prepared_operation<T, F, Fut>(
        self: &Arc<Self>,
        key: OperationKey,
        generation_is_active: impl Fn() -> bool,
        operation: F,
    ) -> Result<OperationWaiter<T>, HostError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Session>, CancellationToken, UiOperationPreparation) -> Fut,
        Fut: Future<Output = Result<T, HostError>> + Send + 'static,
    {
        let mut dispatch = self.take_preparation(&key, &generation_is_active)?;
        let mut guard = PreparationGuard {
            registry: self.clone(),
            identity: dispatch.identity,
            armed: true,
        };
        // Exactly one Core counter/candidate/context is retained across its own
        // typed Busy waits. No registry, ticket or lifecycle guard crosses await.
        if let Err(error) = dispatch.owner.publish().await {
            let cause = dispatch.owner.accepted().unwrap_or_else(|| {
                if Instant::now() >= dispatch.owner.deadline() {
                    UiOperationTermination::Deadline
                } else {
                    UiOperationTermination::Unknown
                }
            });
            let _ = self.retire_unstarted(&key, dispatch.identity, cause);
            guard.armed = false;
            return Err(core_error(CoreError::Step(error)));
        }
        #[cfg(test)]
        self.pause_dispatch(DispatchBoundary::AfterPublish).await;
        if let Some(cause) = dispatch.owner.accepted() {
            let _ = self.retire_unstarted(&key, dispatch.identity, cause);
            guard.armed = false;
            return Err(HostError::Cancelled);
        }
        if !dispatch.owner.is_live() {
            let cause = if Instant::now() >= dispatch.owner.deadline() {
                UiOperationTermination::Deadline
            } else if dispatch.owner.external_token().is_cancelled() {
                UiOperationTermination::Manual
            } else {
                UiOperationTermination::Unknown
            };
            let _ = self.retire_unstarted(&key, dispatch.identity, cause);
            guard.armed = false;
            return Err(if cause == UiOperationTermination::Unknown {
                HostError::Core
            } else {
                HostError::Cancelled
            });
        }
        let cancel = dispatch.owner.external_token();
        let control = dispatch.owner.close_handle();
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            if !generation_is_active()
                || state.closed.contains(&key.scope)
                || !state.sessions.active.as_ref().is_some_and(|active| {
                    active.generation == key.scope.generation
                        && Arc::ptr_eq(&active.session, &dispatch.session)
                })
            {
                control.accept(UiOperationTermination::Retired);
                return Err(HostError::Cancelled);
            }
            let record = state.active.get_mut(&key).ok_or(HostError::Cancelled)?;
            if record.identity != dispatch.identity
                || !record.preparation_taken
                || !record
                    .session
                    .as_ref()
                    .is_some_and(|session| Arc::ptr_eq(session, &dispatch.session))
                || !matches!(
                    &record.phase,
                    OperationPhase::Registered {
                        cancel_requested: false,
                        ..
                    }
                )
                || record.termination.is_some()
                || cancel.is_cancelled()
            {
                return Err(HostError::Cancelled);
            }
            if matches!(&record.phase, OperationPhase::Registered { expires_at, .. } if *expires_at <= Instant::now())
            {
                Self::accept(record, UiOperationTermination::Deadline);
                return Err(HostError::Cancelled);
            }
            // Genuine one-use claim and Running form one commit. Cancellation
            // that acquires this guard first prevents both claim and spawn.
            if let Err(error) = dispatch.owner.claim() {
                let cause = dispatch.owner.accepted().unwrap_or_else(|| {
                    if Instant::now() >= dispatch.owner.deadline() {
                        UiOperationTermination::Deadline
                    } else {
                        UiOperationTermination::Unknown
                    }
                });
                Self::accept(record, cause);
                return Err(core_error(CoreError::Gate(error)));
            }
            record.phase = OperationPhase::Running {
                cancel_requested: false,
                cancel: cancel.clone(),
            };
            guard.armed = false;
        }
        let (send, response) = tokio::sync::oneshot::channel();
        let registry = self.clone();
        #[cfg(test)]
        self.pause_dispatch(DispatchBoundary::AfterClaim).await;
        let operation_cancel = cancel.clone();
        let scheduled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let work = operation(dispatch.session, operation_cancel, dispatch.owner);
            dispatch.runtime.spawn(async move {
                let completion = work.await;
                let result = match registry.retire_completed(&key, completion.is_err()) {
                    Ok(true) => Err(HostError::Cancelled),
                    Ok(false) => completion,
                    Err(error) => Err(error),
                };
                let _ = send.send(result);
            })
        }));
        if scheduled.is_err() {
            // The exact Running Session and funded candidate remain in custody.
            WaiterControl {
                registry: self.clone(),
                identity: dispatch.identity,
                control,
            }
            .terminate(UiOperationTermination::Unknown);
            return Err(HostError::Core);
        }
        Ok(OperationWaiter {
            cancel,
            close_control: Some(WaiterControl {
                registry: self.clone(),
                identity: dispatch.identity,
                control,
            }),
            cancel_on_drop: true,
            response,
        })
    }

    /// Legacy StreamCancel (and kernel-only tests). Its original close path is
    /// deliberately retained until Core exposes the additive cleanup owner.
    fn spawn_operation<T, F, Fut>(
        self: &Arc<Self>,
        key: OperationKey,
        generation_is_active: impl FnOnce() -> bool,
        operation: F,
    ) -> Result<OperationWaiter<T>, HostError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Session>, CancellationToken, UiOperationCloseHandle) -> Fut,
        Fut: Future<Output = Result<T, HostError>> + Send + 'static,
    {
        let mut effects = OperationEffects::default();
        let (session, runtime, cancel, identity) = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let cancel = Self::claim_locked(&mut state, &key, generation_is_active, &mut effects)?;
            let Some(active) = state.sessions.active.as_ref() else {
                if let Some(record) = effects.extract(&mut state.active, &key) {
                    effects.remove(record);
                }
                return Err(HostError::NoSession);
            };
            if active.generation != key.scope.generation {
                if let Some(record) = effects.extract(&mut state.active, &key) {
                    effects.remove(record);
                }
                return Err(HostError::Cancelled);
            }
            let session = active.session.clone();
            let runtime = active.runtime.clone();
            let record = state.active.get_mut(&key).expect("claimed legacy record");
            record.session = Some(session.clone());
            (session, runtime, cancel, record.identity)
        };
        drop(effects);
        // Legacy construction is also outside native guards; B1 does not claim
        // that this late factory is the registered stream's original owner.
        let control = match session.ui_operation_close_control(
            &key.scope.receiver,
            key.handle,
            cancel.clone(),
        ) {
            Ok(control) => control,
            Err(_) => {
                let _ = self.retire_completed(&key, true);
                return Err(HostError::Core);
            }
        };
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let record = state.active.get_mut(&key).ok_or(HostError::Cancelled)?;
            if record.identity != identity {
                return Err(HostError::Cancelled);
            }
            if let Some(cause) = record.termination {
                control.accept(cause);
            }
            if let Some(cause) = record.retirement {
                control.accept(cause);
            }
            record.close_control = Some(control.clone());
        }
        let _ = control.deliver();
        let (send, response) = tokio::sync::oneshot::channel();
        let registry = self.clone();
        let operation_control = control.clone();
        let operation_cancel = cancel.clone();
        let scheduled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let work = operation(session, operation_cancel, operation_control);
            runtime.spawn(async move {
                let completion = work.await;
                let result = match registry.retire_completed(&key, completion.is_err()) {
                    Ok(true) => Err(HostError::Cancelled),
                    Ok(false) => completion,
                    Err(error) => Err(error),
                };
                let _ = send.send(result);
            })
        }));
        if scheduled.is_err() {
            WaiterControl {
                registry: self.clone(),
                identity,
                control,
            }
            .terminate(UiOperationTermination::Unknown);
            return Err(HostError::Core);
        }
        Ok(OperationWaiter {
            cancel,
            close_control: Some(WaiterControl {
                registry: self.clone(),
                identity,
                control,
            }),
            cancel_on_drop: true,
            response,
        })
    }

    /// Completion and cancellation share the logical transport boundary.
    #[cfg(test)]
    fn retire(&self, key: &OperationKey) -> Result<bool, HostError> {
        self.retire_completed(key, false)
    }

    fn retire_completed(&self, key: &OperationKey, failed: bool) -> Result<bool, HostError> {
        let mut effects = OperationEffects::default();
        let cancelled = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            if let Some(mut record) = effects.extract(&mut state.active, key) {
                let cancelled = record.termination.is_some()
                    || match &record.phase {
                        OperationPhase::Registered {
                            cancel_requested, ..
                        } => *cancel_requested,
                        OperationPhase::Running {
                            cancel_requested,
                            cancel,
                        } => *cancel_requested || cancel.is_cancelled(),
                        OperationPhase::Preparing { cancel, .. } => cancel.is_cancelled(),
                        OperationPhase::Retired => false,
                    };
                if failed && !cancelled {
                    Self::accept(&mut record, UiOperationTermination::Unknown);
                }
                effects.remove(record);
                cancelled
            } else {
                false
            }
        };
        drop(effects);
        Ok(cancelled)
    }

    fn cancel(
        &self,
        key: &OperationKey,
        generation_is_active: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            Self::expire_unclaimed(&mut state, &mut effects);
            (|| {
                if !generation_is_active() || state.closed.contains(&key.scope) {
                    return Err(HostError::Cancelled);
                }
                if let Some(record) = state.active.get_mut(key) {
                    Self::accept(record, UiOperationTermination::Manual);
                    if let Some((cancel, control)) = Self::cancel_pair(record) {
                        effects.wake(record.identity, cancel, control);
                    }
                    return Ok(());
                }
                if state
                    .active
                    .keys()
                    .any(|active| active.scope == key.scope && active.id == key.id)
                {
                    return Err(HostError::Duplicate);
                }
                if state
                    .highwater
                    .get(&key.scope)
                    .is_some_and(|last| key.id <= *last)
                {
                    return Ok(());
                }
                Err(HostError::Invalid)
            })()
        };
        drop(effects);
        result
    }

    fn retire_records(
        state: &mut OperationState,
        effects: &mut OperationEffects,
        matches: impl Fn(&OperationKey) -> bool,
        cause: UiOperationTermination,
    ) {
        for (key, record) in &mut state.active {
            if !matches(key) {
                continue;
            }
            Self::accept(record, cause);
            // Preparing retains its slot until the original constructor returns.
            // Running retains its exact Session through actual native return.
            if let OperationPhase::Running { .. } = &record.phase
                && let Some((cancel, control)) = Self::cancel_pair(record)
            {
                effects.wake(record.identity, cancel, control);
            }
        }
        for (key, record) in state.active.extract_if(.., |key, record| {
            matches(key) && matches!(&record.phase, OperationPhase::Registered { .. })
        }) {
            *effects
                .stored_keys
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("bounded stored keys") = Some(key);
            effects.remove(record);
        }
    }

    fn retire_receiver(&self, scope: &OperationScope) -> Result<(), HostError> {
        let mut effects = OperationEffects::default();
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            state.closed.insert(scope.clone());
            Self::retire_records(
                &mut state,
                &mut effects,
                |key| key.scope == *scope,
                UiOperationTermination::Retired,
            );
        }
        drop(effects);
        Ok(())
    }

    #[cfg(test)]
    fn retire_generation(
        &self,
        namespace: &str,
        generation: u64,
        invalidate: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let mut effects = OperationEffects::default();
        {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            invalidate()?;
            Self::retire_matching_generation(
                &mut state,
                namespace,
                generation,
                &mut effects,
                UiOperationTermination::Retired,
            );
        }
        drop(effects);
        Ok(())
    }

    #[cfg(test)]
    fn retire_active_generation(
        &self,
        namespace: &str,
        active_generation: impl FnOnce() -> u64,
        invalidate: impl FnOnce(u64) -> Result<(), HostError>,
    ) -> Result<u64, HostError> {
        let mut effects = OperationEffects::default();
        let generation = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let generation = active_generation();
            invalidate(generation)?;
            Self::retire_matching_generation(
                &mut state,
                namespace,
                generation,
                &mut effects,
                UiOperationTermination::Retired,
            );
            generation
        };
        drop(effects);
        Ok(generation)
    }

    fn prune_generation(
        state: &mut OperationState,
        namespace: &str,
        generation: u64,
        effects: &mut OperationEffects,
    ) {
        for entry in state.highwater.extract_if(.., |scope, _| {
            scope.namespace == namespace && scope.generation == generation
        }) {
            *effects
                .highwater
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("bounded receiver highwater") = Some(entry);
        }
        for scope in state.closed.extract_if(.., |scope| {
            scope.namespace == namespace && scope.generation == generation
        }) {
            *effects
                .closed
                .iter_mut()
                .find(|slot| slot.is_none())
                .expect("bounded receiver tombstones") = Some(scope);
        }
    }

    fn retire_matching_generation(
        state: &mut OperationState,
        namespace: &str,
        generation: u64,
        effects: &mut OperationEffects,
        cause: UiOperationTermination,
    ) {
        Self::retire_records(
            state,
            effects,
            |key| key.scope.namespace == namespace && key.scope.generation == generation,
            cause,
        );
        Self::prune_generation(state, namespace, generation, effects);
    }

    #[cfg(test)]
    fn commit_if(
        &self,
        still_current: impl FnOnce() -> bool,
        commit: impl FnOnce(),
    ) -> Result<(), HostError> {
        let _state = self.state.lock().map_err(|_| HostError::Core)?;
        if !still_current() {
            return Err(HostError::Cancelled);
        }
        commit();
        Ok(())
    }

    fn publish_session(
        &self,
        active: ActiveSession,
        still_current: impl FnOnce() -> bool,
        commit: impl FnOnce(),
    ) -> Result<(), HostError> {
        let mut state = self.state.lock().map_err(|_| HostError::Core)?;
        if !still_current() {
            return Err(HostError::Cancelled);
        }
        if state.sessions.active.is_some() || state.sessions.retiring.is_some() {
            return Err(HostError::Core);
        }
        state.sessions.active = Some(active);
        commit();
        Ok(())
    }

    fn attach_activation_observation(
        &self,
        generation: u64,
        observation: ActivationObservation,
    ) -> Result<(), (HostError, ActivationObservation)> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return Err((HostError::Core, observation)),
        };
        let Some(active) = state
            .sessions
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
        else {
            return Err((HostError::Cancelled, observation));
        };
        if active.activation_observation.is_some() {
            return Err((HostError::Core, observation));
        }
        active.activation_observation = Some(observation);
        Ok(())
    }

    fn retire_session(
        &self,
        namespace: &str,
        expected_generation: Option<u64>,
        invalidate: impl FnOnce(u64) -> Result<(), HostError>,
    ) -> Result<SessionRetirement, HostError> {
        let mut effects = OperationEffects::default();
        let result = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let active_generation = state
                .sessions
                .active
                .as_ref()
                .map(|active| active.generation)
                .unwrap_or(0);
            if expected_generation.is_some_and(|expected| active_generation != expected) {
                return Ok(SessionRetirement::default());
            }
            if state.sessions.active.is_some() && state.sessions.retiring.is_some() {
                return Err(HostError::Core);
            }
            invalidate(active_generation)?;
            if active_generation != 0 {
                Self::retire_matching_generation(
                    &mut state,
                    namespace,
                    active_generation,
                    &mut effects,
                    UiOperationTermination::Shutdown,
                );
            }
            let (session, observer_stop) =
                state.sessions.active.take().map_or((None, None), |active| {
                    let session = active.session.clone();
                    let observer_stop = active
                        .activation_observation
                        .as_ref()
                        .map(|observation| observation.stop.clone());
                    state.sessions.retiring = Some(RetiringSession {
                        active,
                        phase: CleanupPhase::Pending,
                    });
                    (Some(session), observer_stop)
                });
            SessionRetirement {
                generation: active_generation,
                session,
                observer_stop,
            }
        };
        drop(effects);
        Ok(result)
    }

    fn retain_unpublished(&self, active: ActiveSession) -> Result<(), HostError> {
        let mut state = self.state.lock().map_err(|_| HostError::Core)?;
        if state.sessions.active.is_some() || state.sessions.retiring.is_some() {
            return Err(HostError::Core);
        }
        state.sessions.retiring = Some(RetiringSession {
            active,
            phase: CleanupPhase::Pending,
        });
        Ok(())
    }

    fn schedule_cleanup(self: &Arc<Self>) -> Result<(), HostError> {
        let pending = {
            let mut state = self.state.lock().map_err(|_| HostError::Core)?;
            let Some(retiring) = state.sessions.retiring.as_mut() else {
                return Ok(());
            };
            if retiring.phase != CleanupPhase::Pending {
                return Ok(());
            }
            retiring.phase = CleanupPhase::Running;
            let observation = retiring.active.activation_observation.take();
            (
                retiring.active.session.clone(),
                retiring.active.generation,
                retiring.active.runtime.clone(),
                observation,
            )
        };
        let (session, generation, runtime, observation) = pending;
        let mut guard = CleanupGuard {
            registry: self.clone(),
            session,
            generation,
            completed: false,
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.spawn(async move {
                if let Some(mut observation) = observation {
                    let _ = (&mut observation.join).await;
                }
                let successful = guard.session.close().await.is_ok();
                guard.complete(successful);
            })
        }))
        .map_err(|_| HostError::Core)?;
        Ok(())
    }

    async fn drain_retiring(self: &Arc<Self>) -> Result<(), HostError> {
        loop {
            let changed = self.cleanup_changed.notified();
            let phase = self
                .state
                .lock()
                .map_err(|_| HostError::Core)?
                .sessions
                .retiring
                .as_ref()
                .map(|retiring| retiring.phase);
            match phase {
                None => return Ok(()),
                Some(CleanupPhase::Failed) => return Err(HostError::Core),
                Some(CleanupPhase::Pending) => self.schedule_cleanup()?,
                Some(CleanupPhase::Running) => changed.await,
            }
        }
    }

    #[cfg(test)]
    fn active_len(&self) -> usize {
        self.state.lock().unwrap().active.len()
    }
}

#[derive(Debug)]
struct UiRequest {
    id: u64,
    shape: ShapeRef,
    op: OpName,
    args: CanonValue,
}

fn copy_request_json(json: &str) -> Result<String, HostError> {
    if json.len() > crate::transport::MAX_HOST_RESPONSE_BODY_BYTES {
        return Err(HostError::Limit);
    }
    let mut owned = String::new();
    owned
        .try_reserve_exact(json.len())
        .map_err(|_| HostError::Limit)?;
    owned.push_str(json);
    Ok(owned)
}

fn ui_request(json: &str) -> Result<UiRequest, HostError> {
    // StrictV1 rejects duplicate keys, unsafe numbers and oversized/deep input
    // before the lossy JSON/typed command layer can erase those distinctions.
    if json.len() > crate::transport::MAX_HOST_RESPONSE_BODY_BYTES {
        return Err(HostError::Limit);
    }
    let CanonValue::Obj(mut fields) =
        parse(json.as_bytes(), Variant::StrictV1).map_err(|_| HostError::Invalid)?
    else {
        return Err(HostError::Invalid);
    };
    if fields.len() != 4 {
        return Err(HostError::Invalid);
    }
    let id = match fields.remove("id") {
        Some(CanonValue::Int(id)) if id > 0 && id <= 9_007_199_254_740_991 => id as u64,
        _ => return Err(HostError::Invalid),
    };
    let shape = match fields.remove("shape") {
        Some(CanonValue::Str(shape)) => ShapeRef::parse(&shape).map_err(|_| HostError::Invalid)?,
        _ => return Err(HostError::Invalid),
    };
    let op = match fields.remove("op") {
        Some(CanonValue::Str(op)) => OpName::parse(&op).map_err(|_| HostError::Invalid)?,
        _ => return Err(HostError::Invalid),
    };
    let args = fields.remove("args").ok_or(HostError::Invalid)?;
    Ok(UiRequest {
        id,
        shape,
        op,
        args,
    })
}

fn wire(buffer: &CoreBuffer, receiver: &UiSessionId) -> Result<String, HostError> {
    // Core currently mints UI receivers as `ui_` plus a 26-character ULID.
    // Reject an unexpected identity format rather than exceed the fixed
    // envelope allowance used when reserving the host copy.
    if receiver.as_str().len() != 29 {
        return Err(HostError::Invalid);
    }
    escaped_envelope_bound(buffer.len())?;
    copy_core_buffer(buffer)
}

/// Successfully admitted Pack asset: verified bytes, their finite MIME, and
/// the exact-source CSP bound to the active attachment that served them. It
/// is constructed only after the request hash matched an active Core UI
/// attachment and the verified file map returned the original bytes.
#[derive(Debug)]
pub struct PackAsset {
    pub bytes: tobkiri_core::VerifiedSourceBytes,
    pub mime: &'static str,
    pub csp: String,
}

/// The desktop process embeds one Core. The adapter owns no Pack registry,
/// permissions, provider resolution, original CallCx, or stream handles.
pub struct LauncherCore {
    core: Arc<Core>,
    startup: tokio::sync::Mutex<()>,
    lifecycle: Arc<Lifecycle>,
    // This mutex owns the only active/retiring Session state as well as the
    // bounded native task ledger. No async lock is needed by lifecycle events.
    operations: Arc<OperationRegistry>,
    tickets: TransportTickets,
}

struct BoundPresentation<'a> {
    binding: &'a ProfileStartBinding,
    activation: &'a CancellationToken,
    host: Arc<dyn HostIo>,
}

enum ProfileSelection<'a> {
    Unbound(&'a ProfileId),
    Bound(&'a ProfileStartBinding, &'a CancellationToken),
    Presentation(BoundPresentation<'a>),
}

impl<'a> ProfileSelection<'a> {
    fn bound(&self) -> Option<(&'a ProfileStartBinding, &'a CancellationToken)> {
        match self {
            Self::Unbound(_) => None,
            Self::Bound(binding, activation) => Some((binding, activation)),
            Self::Presentation(presentation) => {
                Some((presentation.binding, presentation.activation))
            }
        }
    }
}

#[derive(Default)]
struct Lifecycle {
    lifecycle: AtomicU64,
    lifecycle_exhausted: std::sync::atomic::AtomicBool,
    native_shutdown: std::sync::atomic::AtomicBool,
    generation: AtomicU64,
    active_lifecycle: AtomicU64,
    active_generation: AtomicU64,
    active_activation: Mutex<Option<(u64, CancellationToken)>>,
}

impl Lifecycle {
    fn generation_is_active(&self, generation: u64) -> bool {
        let activation_is_live = match self.active_activation.lock() {
            Ok(active) => match active.as_ref() {
                Some((active_generation, activation)) if *active_generation == generation => {
                    !activation.is_cancelled()
                }
                Some(_) => false,
                None => true,
            },
            Err(_) => false,
        };
        activation_is_live
            && !self.native_shutdown.load(Ordering::SeqCst)
            && !self.lifecycle_exhausted.load(Ordering::SeqCst)
            && generation != 0
            && generation == self.generation.load(Ordering::SeqCst)
            && generation == self.active_generation.load(Ordering::SeqCst)
            && self.active_lifecycle.load(Ordering::SeqCst) == self.lifecycle.load(Ordering::SeqCst)
    }

    fn set_active_activation(&self, generation: u64, activation: Option<CancellationToken>) {
        let mut active = self
            .active_activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = activation.map(|activation| (generation, activation));
    }

    fn clear_active_activation(&self, generation: u64) {
        let mut active = self
            .active_activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|(active_generation, _)| *active_generation == generation)
        {
            *active = None;
        }
    }

    fn invalidate_active_generation(&self, generation: u64) {
        self.active_generation.store(0, Ordering::SeqCst);
        self.active_lifecycle.store(0, Ordering::SeqCst);
        self.clear_active_activation(generation);
    }
}

fn retire_session_parts(
    operations: &Arc<OperationRegistry>,
    tickets: &TransportTickets,
    expected_generation: Option<u64>,
    invalidate: impl FnOnce(u64) -> Result<(), HostError>,
) -> Result<(), HostError> {
    let SessionRetirement {
        generation,
        session,
        observer_stop,
    } = operations.retire_session(tickets.namespace(), expected_generation, invalidate)?;
    // Cancellation and Core shutdown can wake tasks, so both happen after the
    // registry has transferred custody and released its state lock.
    if let Some(observer_stop) = observer_stop {
        observer_stop.cancel();
    }
    if let Some(session) = session {
        session.request_shutdown();
    }
    let cleanup_result = operations.schedule_cleanup();
    if generation != 0 {
        tickets.retire_generation(generation)?;
    }
    cleanup_result
}

async fn observe_activation(
    generation: u64,
    activation: CancellationToken,
    stop: CancellationToken,
    ready: tokio::sync::oneshot::Receiver<()>,
    operations: Weak<OperationRegistry>,
    lifecycle: Weak<Lifecycle>,
    tickets: TransportTickets,
) {
    if ready.await.is_err() {
        return;
    }
    tokio::select! {
        biased;
        _ = stop.cancelled() => {}
        _ = activation.cancelled() => {
            if let (Some(operations), Some(lifecycle)) = (operations.upgrade(), lifecycle.upgrade()) {
                let _ = retire_session_parts(
                    &operations,
                    &tickets,
                    Some(generation),
                    |active_generation| {
                        debug_assert_eq!(active_generation, generation);
                        lifecycle.invalidate_active_generation(active_generation);
                        Ok(())
                    },
                );
            }
        }
    }
}

impl LauncherCore {
    pub fn open(host: Arc<dyn HostIo>) -> Result<Self, HostError> {
        Self::open_with_tickets(host, TransportTickets::new()?)
    }

    pub fn open_with_tickets(
        host: Arc<dyn HostIo>,
        tickets: TransportTickets,
    ) -> Result<Self, HostError> {
        Self::open_with_config_and_tickets(host, CoreConfig::default(), tickets)
    }

    /// Open Core against an explicit configuration. The isolated debug
    /// harness passes `CoreConfig::for_test_data_root`; normal startup keeps
    /// `CoreConfig::default()` through `open`/`open_with_tickets`.
    pub fn open_with_config_and_tickets(
        host: Arc<dyn HostIo>,
        config: CoreConfig,
        tickets: TransportTickets,
    ) -> Result<Self, HostError> {
        Ok(Self::from_shared_core_with_tickets(
            Arc::new(Core::open(config, host).map_err(|_| HostError::Core)?),
            tickets,
        ))
    }

    #[cfg(test)]
    fn from_core(core: Core) -> Self {
        Self::from_shared_core_with_tickets(Arc::new(core), TransportTickets::default())
    }

    /// Wrap the actual Core already opened by the native application owner.
    /// No root/configuration detection, Profile recovery or replacement Host
    /// runs here. Transport/session state belongs to this frontend wrapper;
    /// all runtime decisions keep the same underlying Core and its accounts.
    pub fn from_shared_core_with_tickets(core: Arc<Core>, tickets: TransportTickets) -> Self {
        Self {
            core,
            startup: tokio::sync::Mutex::new(()),
            lifecycle: Arc::new(Lifecycle::default()),
            operations: Arc::new(OperationRegistry::default()),
            tickets,
        }
    }

    /// Return the active Core generation for trusted host-side event routing.
    pub fn current_generation(&self) -> Option<u64> {
        let generation = self.lifecycle.active_generation.load(Ordering::SeqCst);
        self.generation_is_active(generation).then_some(generation)
    }

    /// List bounded Profile directory identities for a trusted native caller.
    /// Inventory does not establish revision validity, selection or readiness.
    pub fn profile_ids(&self, caller: HostCaller<'_>) -> Result<Vec<ProfileId>, HostError> {
        caller.check()?;
        self.core.profile_ids().map_err(core_error)
    }

    /// Return bounded, non-secret metadata for one persisted Profile revision.
    pub fn inspect_profile(
        &self,
        caller: HostCaller<'_>,
        profile: &str,
    ) -> Result<crate::ProfileInspection, HostError> {
        caller.check()?;
        let id = ProfileId::parse(profile).map_err(|_| HostError::Invalid)?;
        let (profile, revision) = self.core.profile(&id).map_err(core_error)?;
        crate::profile_inspection::inspect(&profile, revision)
    }

    /// Structurally check a Profile candidate of at most 1 MiB without saving
    /// it, approving it, or creating a Session. Its Core-compatible canonical
    /// identity is bounded before Core reads any Pack source.
    pub fn check_profile_candidate(
        &self,
        caller: HostCaller<'_>,
        candidate: &[u8],
    ) -> Result<crate::ProfileCandidateCheck, HostError> {
        caller.check()?;
        crate::profile_inspection::check_candidate_size(candidate)?;
        let profile =
            tobkiri_core::profile::parse_profile(candidate).map_err(|_| HostError::Invalid)?;
        let canonical_digest = crate::profile_inspection::candidate_digest(&profile)?;
        let report = self.core.check_profile(&profile).map_err(core_error)?;
        crate::profile_inspection::check_candidate(canonical_digest, report)
    }

    pub async fn start(
        &self,
        caller: HostCaller<'_>,
        profile: &str,
    ) -> Result<Vec<UiFrame>, HostError> {
        caller.check()?;
        let profile = ProfileId::parse(profile).map_err(|_| HostError::Invalid)?;
        self.start_profile(ProfileSelection::Unbound(&profile))
            .await
    }

    /// Start from the native application's verified activation. The caller
    /// owns the original activation proof and retires the running Session when
    /// that activation expires. Only in-process application code calls this
    /// entry. The cancellation token fences creation and publication.
    pub async fn start_bound(
        &self,
        binding: &ProfileStartBinding,
        activation: &CancellationToken,
    ) -> Result<Vec<UiFrame>, HostError> {
        self.start_profile(ProfileSelection::Bound(binding, activation))
            .await
    }

    /// Start a Core Profile only when its verified startup UI is attached to
    /// this generation. Headless setup and development callers keep using
    /// `start_bound`; presentation callers supply their trusted Host. It
    /// belongs to the Session and cannot replace the Core's Setup Host.
    pub async fn start_bound_presentation(
        &self,
        binding: &ProfileStartBinding,
        activation: &CancellationToken,
        host: Arc<dyn HostIo>,
    ) -> Result<Vec<UiFrame>, HostError> {
        self.start_profile(ProfileSelection::Presentation(BoundPresentation {
            binding,
            activation,
            host,
        }))
        .await
    }

    async fn start_profile(
        &self,
        selection: ProfileSelection<'_>,
    ) -> Result<Vec<UiFrame>, HostError> {
        let require_presentation = matches!(selection, ProfileSelection::Presentation(_));
        let bound = selection.bound();
        let activation = bound.map(|(_, activation)| activation.child_token());
        let activation_is_current = || {
            activation
                .as_ref()
                .is_none_or(|activation| !activation.is_cancelled())
        };
        if !activation_is_current() {
            return Err(HostError::Cancelled);
        }
        if let Some((binding, _)) = bound {
            self.core
                .check_profile_start_snapshot(binding)
                .map_err(core_error)?;
        }
        let generation = self.next_generation()?;
        let lifecycle = self.next_lifecycle()?;
        let _startup = self.startup.lock().await;
        self.close_current().await?;
        if !self.startup_is_current(lifecycle, generation) || !activation_is_current() {
            return Err(HostError::Cancelled);
        }
        let session = Arc::new(
            match selection {
                ProfileSelection::Unbound(id) => self.core.start(id).await,
                ProfileSelection::Bound(binding, _) => self.core.start_bound(binding).await,
                ProfileSelection::Presentation(presentation) => {
                    self.core
                        .start_bound_for_presentation(presentation.binding, presentation.host)
                        .await
                }
            }
            .map_err(|_| HostError::Core)?,
        );
        let runtime = tokio::runtime::Handle::current();
        // Bind before any attachment is visible to the renderer. The received
        // UI entry verifies this generation against the Core source record.
        let attachments = match session
            .bind_ui_generation(generation)
            .and_then(|()| session.ui_attachments())
        {
            Ok(attachments) => attachments,
            Err(_) => {
                self.close_unpublished(session, generation, runtime).await?;
                return Err(HostError::Core);
            }
        };
        if attachments.len() > crate::transport::MAX_HOST_UI_ATTACHMENTS {
            self.close_unpublished(session, generation, runtime).await?;
            return Err(HostError::Limit);
        }
        if require_presentation
            && !attachments
                .iter()
                .any(|attachment| attachment.generation == Some(generation))
        {
            self.close_unpublished(session, generation, runtime).await?;
            return Err(HostError::Rejected("startup-ui-unavailable"));
        }
        let frames = attachments
            .into_iter()
            .map(|attachment| UiFrame {
                ui_session_id: attachment.session,
                generation,
                pack_hash: attachment.hash.to_string(),
                entry: attachment.entry,
                platform: if cfg!(windows) { "windows" } else { "native" },
            })
            .collect();
        if let Some((binding, _)) = bound
            && let Err(error) = self.core.check_profile_start_snapshot(binding)
        {
            self.close_unpublished(session, generation, runtime).await?;
            return Err(core_error(error));
        }
        let commit = self.operations.publish_session(
            ActiveSession {
                session: session.clone(),
                generation,
                runtime: runtime.clone(),
                activation_observation: None,
            },
            || self.startup_is_current(lifecycle, generation) && activation_is_current(),
            || {
                self.lifecycle
                    .set_active_activation(generation, activation.clone());
                self.lifecycle
                    .active_lifecycle
                    .store(lifecycle, Ordering::SeqCst);
                self.lifecycle
                    .active_generation
                    .store(generation, Ordering::SeqCst);
            },
        );
        if commit.is_err() {
            self.close_unpublished(session, generation, runtime).await?;
            return Err(HostError::Cancelled);
        }
        if let Some(activation) = activation.clone() {
            let stop = CancellationToken::new();
            let (ready, ready_rx) = tokio::sync::oneshot::channel();
            let join = runtime.spawn(observe_activation(
                generation,
                activation,
                stop.clone(),
                ready_rx,
                Arc::downgrade(&self.operations),
                Arc::downgrade(&self.lifecycle),
                self.tickets.clone(),
            ));
            let observation = ActivationObservation { stop, join };
            match self
                .operations
                .attach_activation_observation(generation, observation)
            {
                Ok(()) => {
                    if ready.send(()).is_err() {
                        self.retire_bound_generation(generation)?;
                        return Err(HostError::Cancelled);
                    }
                }
                Err((error, mut observation)) => {
                    observation.stop.cancel();
                    drop(ready);
                    let _ = (&mut observation.join).await;
                    self.retire_bound_generation(generation)?;
                    return Err(error);
                }
            }
            if !self.generation_is_active(generation) {
                self.retire_bound_generation(generation)?;
                return Err(HostError::Cancelled);
            }
        }
        Ok(frames)
    }

    #[cfg(test)]
    async fn active(&self) -> Result<Arc<Session>, HostError> {
        let generation = self.current_generation().ok_or(HostError::NoSession)?;
        self.active_for_generation_now(generation)
    }

    fn generation_is_active(&self, generation: u64) -> bool {
        self.lifecycle.generation_is_active(generation)
    }

    fn startup_is_current(&self, lifecycle: u64, generation: u64) -> bool {
        !self.lifecycle.native_shutdown.load(Ordering::SeqCst)
            && !self.lifecycle.lifecycle_exhausted.load(Ordering::SeqCst)
            && lifecycle == self.lifecycle.lifecycle.load(Ordering::SeqCst)
            && generation == self.lifecycle.generation.load(Ordering::SeqCst)
    }

    fn next_generation(&self) -> Result<u64, HostError> {
        if self.lifecycle.native_shutdown.load(Ordering::SeqCst) {
            return Err(HostError::Cancelled);
        }
        let mut current = self.lifecycle.generation.load(Ordering::SeqCst);
        loop {
            let next = current
                .checked_add(1)
                .filter(|value| *value <= 9_007_199_254_740_991)
                .ok_or(HostError::Limit)?;
            match self.lifecycle.generation.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(next),
                Err(observed) => current = observed,
            }
        }
    }

    fn next_lifecycle(&self) -> Result<u64, HostError> {
        if self.lifecycle.native_shutdown.load(Ordering::SeqCst) {
            return Err(HostError::Cancelled);
        }
        if self.lifecycle.lifecycle_exhausted.load(Ordering::SeqCst) {
            return Err(HostError::Limit);
        }
        let mut current = self.lifecycle.lifecycle.load(Ordering::SeqCst);
        loop {
            let Some(next) = current.checked_add(1) else {
                self.lifecycle
                    .lifecycle_exhausted
                    .store(true, Ordering::SeqCst);
                return Err(HostError::Limit);
            };
            match self.lifecycle.lifecycle.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(next),
                Err(observed) => current = observed,
            }
        }
    }

    fn active_for_generation_now(&self, generation: u64) -> Result<Arc<Session>, HostError> {
        if !self.generation_is_active(generation) {
            return Err(HostError::Cancelled);
        }
        let state = self
            .operations
            .state
            .try_lock()
            .map_err(|_| HostError::Limit)?;
        let active = state.sessions.active.as_ref().ok_or(HostError::NoSession)?;
        if active.generation != generation {
            return Err(HostError::Cancelled);
        }
        if !self.generation_is_active(generation) {
            return Err(HostError::Cancelled);
        }
        Ok(active.session.clone())
    }

    fn receiver_is_attached(session: &Session, ui: &UiSessionId) -> Result<bool, HostError> {
        Ok(session
            .ui_attachments()
            .map_err(|_| HostError::Core)?
            .iter()
            .any(|attachment| &attachment.session == ui))
    }

    pub fn register_ui_operation(
        &self,
        caller: HostCaller<'_>,
        route: UiRoute<'_>,
        id: u64,
        kind: &str,
        handle: Option<u64>,
    ) -> Result<UiOperationRegistration, HostError> {
        caller.check()?;
        let UiRoute {
            namespace,
            generation,
            receiver: ui,
        } = route;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if id == 0 || id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let kind = UiOperationKind::parse(kind)?;
        match (kind, handle) {
            (UiOperationKind::Invoke, None) => {}
            (UiOperationKind::StreamPull | UiOperationKind::StreamCancel, Some(handle))
                if handle > 0 && handle <= 9_007_199_254_740_991 => {}
            _ => return Err(HostError::Invalid),
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        let session = self.active_for_generation_now(generation)?;
        if !Self::receiver_is_attached(&session, &ui)? {
            return Err(HostError::Cancelled);
        }
        if !self.generation_is_active(generation) {
            return Err(HostError::Cancelled);
        }
        let key = OperationKey::new(
            self.tickets.namespace(),
            generation,
            ui.clone(),
            id,
            kind,
            handle,
        );
        if kind == UiOperationKind::StreamCancel {
            // B2 must use Core's actual additive source-cleanup owner. A pull
            // preparation is not valid once that source context has expired.
            return self
                .operations
                .register(key, || self.generation_is_active(generation));
        }
        let pending = match self
            .operations
            .begin_registration(&key, &session, || self.generation_is_active(generation))?
        {
            RegistrationStart::Existing(ack) => return Ok(ack),
            RegistrationStart::Prepare(pending) => pending,
        };
        // All Core locks, allocations and context construction are outside the
        // registry. Exactly one constructor owns this internal record identity.
        let preparation = match kind {
            UiOperationKind::Invoke => (|| {
                let attachment = session
                    .ui_attachments()
                    .map_err(core_error)?
                    .into_iter()
                    .find(|attachment| {
                        attachment.session == ui && attachment.generation == Some(generation)
                    })
                    .ok_or(HostError::Cancelled)?;
                session
                    .ui_operation_preparation(
                        &ui,
                        &attachment.host_session,
                        generation,
                        &attachment.receiver,
                        pending.cancel.clone(),
                    )
                    .map_err(core_error)
            })(),
            UiOperationKind::StreamPull => session
                .ui_stream_pull_preparation(
                    &ui,
                    handle.expect("validated stream handle"),
                    pending.cancel.clone(),
                )
                .map_err(core_error),
            UiOperationKind::StreamCancel => unreachable!("legacy cleanup returned above"),
        };
        self.operations
            .finish_registration(&key, pending, preparation, || {
                self.generation_is_active(generation)
            })
    }

    async fn close_unpublished(
        &self,
        session: Arc<Session>,
        generation: u64,
        runtime: tokio::runtime::Handle,
    ) -> Result<(), HostError> {
        self.operations.retain_unpublished(ActiveSession {
            session: session.clone(),
            generation,
            runtime,
            activation_observation: None,
        })?;
        session.request_shutdown();
        self.operations.schedule_cleanup()?;
        self.operations.drain_retiring().await
    }

    fn retire_current(&self, advance_lifecycle: bool) -> Result<(), HostError> {
        let mut lifecycle_result = Ok(());
        let cleanup_result =
            retire_session_parts(&self.operations, &self.tickets, None, |generation| {
                if advance_lifecycle {
                    lifecycle_result = self.next_lifecycle().map(|_| ());
                }
                self.lifecycle.invalidate_active_generation(generation);
                Ok(())
            });
        cleanup_result?;
        lifecycle_result
    }

    fn retire_bound_generation(&self, generation: u64) -> Result<(), HostError> {
        retire_session_parts(
            &self.operations,
            &self.tickets,
            Some(generation),
            |active_generation| {
                debug_assert_eq!(active_generation, generation);
                self.lifecycle
                    .invalidate_active_generation(active_generation);
                Ok(())
            },
        )
    }

    async fn close_current(&self) -> Result<(), HostError> {
        self.retire_current(false)?;
        self.operations.drain_retiring().await
    }

    /// Invalidate navigation synchronously, promptly stop new Session work,
    /// and transfer its exact Arc to the single bounded native cleanup task.
    pub fn retire_active_generation(&self) -> Result<(), HostError> {
        self.retire_current(true)
    }

    pub async fn stop(&self, caller: HostCaller<'_>) -> Result<(), HostError> {
        caller.check()?;
        self.stop_current().await
    }

    /// Synchronously reject new Session work after an actual native exit.
    /// This does not claim that existing workers, review or cleanup finished.
    /// Native owners must subsequently await `shutdown_from_native_owner`.
    pub fn request_native_shutdown(&self) {
        self.lifecycle.native_shutdown.store(true, Ordering::SeqCst);
    }

    /// Drain this frontend's actual owned Session from native lifecycle code.
    /// Not an IPC/Pack operation: accepts no synthetic caller or alternate Core.
    /// UI Stop remains guarded and restartable through `stop`. Native shutdown
    /// permanently closes this wrapper's admission; Arc drop is not completion.
    pub async fn shutdown_from_native_owner(&self) -> Result<(), HostError> {
        self.request_native_shutdown();
        self.stop_current().await
    }

    async fn stop_current(&self) -> Result<(), HostError> {
        let _ = self.next_lifecycle();
        let _startup = self.startup.lock().await;
        self.close_current().await
    }

    pub async fn invoke(
        &self,
        caller: HostCaller<'_>,
        namespace: &str,
        generation: u64,
        ui: &str,
        id: u64,
        json: &str,
    ) -> Result<UiTransportResponse, HostError> {
        caller.check()?;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if id == 0 || id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        let key = OperationKey::new(
            self.tickets.namespace(),
            generation,
            ui.clone(),
            id,
            UiOperationKind::Invoke,
            None,
        );
        let tickets = self.tickets.clone();
        let lifecycle = self.lifecycle.clone();
        let completion = self
            .operations
            .spawn_prepared_operation(
                key,
                || self.generation_is_active(generation),
                |session, cancel, preparation| {
                    // The bounded Running slot is claimed before retaining the
                    // request's host copy. Parsing then belongs to its native task.
                    let request_json = copy_request_json(json);
                    async move {
                        if cancel.is_cancelled() {
                            return Err(HostError::Cancelled);
                        }
                        let attachment = session
                            .ui_attachments()
                            .map_err(|_| HostError::Core)?
                            .into_iter()
                            .find(|attachment| attachment.session == ui)
                            .filter(|attachment| attachment.generation == Some(generation))
                            .ok_or(HostError::Cancelled)?;
                        let request = ui_request(&request_json?)?;
                        if request.id != id {
                            return Err(HostError::Invalid);
                        }
                        let reservation = tickets.reserve(generation, ui.clone())?;
                        let ticket_id = reservation.ticket_id();
                        let result = session
                            .ui_invoke_prepared(
                                UiInvokeRequest {
                                    session: &ui,
                                    host_session: &attachment.host_session,
                                    generation,
                                    receiver: &attachment.receiver,
                                    shape: request.shape,
                                    op: request.op,
                                    args: &request.args,
                                },
                                preparation,
                            )
                            .await;
                        if !lifecycle.generation_is_active(generation)
                            || !Self::receiver_is_attached(&session, &ui)?
                        {
                            return Err(HostError::Cancelled);
                        }
                        let buffer = result.map_err(core_error)?;
                        let output = wire(&buffer, &ui)?;
                        let namespace = tickets.copy_namespace()?;
                        Ok((
                            UiTransportResponse {
                                namespace,
                                generation,
                                receiver: ui,
                                ticket_id,
                                payload: output,
                            },
                            reservation,
                        ))
                    }
                },
            )
            .await?;
        let (response, reservation) = completion.wait().await?;
        reservation.keep_until_ack();
        Ok(response)
    }

    pub fn cancel(
        &self,
        caller: HostCaller<'_>,
        route: UiRoute<'_>,
        id: u64,
        kind: &str,
        handle: Option<u64>,
    ) -> Result<(), HostError> {
        caller.check()?;
        let UiRoute {
            namespace,
            generation,
            receiver: ui,
        } = route;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if id == 0 || id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let kind = UiOperationKind::parse(kind)?;
        match (kind, handle) {
            (UiOperationKind::Invoke, None) => {}
            (UiOperationKind::StreamPull | UiOperationKind::StreamCancel, Some(handle))
                if handle > 0 && handle <= 9_007_199_254_740_991 => {}
            _ => return Err(HostError::Invalid),
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        let key = OperationKey::new(self.tickets.namespace(), generation, ui, id, kind, handle);
        self.operations
            .cancel(&key, || self.generation_is_active(generation))
    }

    pub fn acknowledge(
        &self,
        caller: HostCaller<'_>,
        namespace: &str,
        generation: u64,
        ui: &str,
        ticket_id: u64,
    ) -> Result<(), HostError> {
        caller.check()?;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if ticket_id == 0 || ticket_id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        if !self.generation_is_active(generation) {
            return Ok(());
        }
        let _ = self
            .tickets
            .acknowledge(namespace, generation, ui, ticket_id)?;
        Ok(())
    }

    pub async fn detach(
        &self,
        caller: HostCaller<'_>,
        namespace: &str,
        generation: u64,
        ui: &str,
    ) -> Result<(), HostError> {
        caller.check()?;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        let session = self.active_for_generation_now(generation)?;
        if !Self::receiver_is_attached(&session, &ui)? {
            return Err(HostError::Cancelled);
        }
        let scope = OperationScope {
            namespace: self.tickets.namespace().to_owned(),
            generation,
            receiver: ui.clone(),
        };
        self.operations.retire_receiver(&scope)?;
        self.tickets.retire_receiver(generation, &ui)?;
        session.detach_ui(&ui).await.map_err(|_| HostError::Core)?;
        Ok(())
    }

    pub async fn stream_pull(
        &self,
        caller: HostCaller<'_>,
        route: UiRoute<'_>,
        id: u64,
        handle: u64,
        max: u32,
    ) -> Result<UiTransportResponse, HostError> {
        caller.check()?;
        let UiRoute {
            namespace,
            generation,
            receiver: ui,
        } = route;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if id == 0 || id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        let key = OperationKey::new(
            self.tickets.namespace(),
            generation,
            ui.clone(),
            id,
            UiOperationKind::StreamPull,
            Some(handle),
        );
        let tickets = self.tickets.clone();
        let lifecycle = self.lifecycle.clone();
        let completion = self
            .operations
            .spawn_prepared_operation(
                key,
                || self.generation_is_active(generation),
                move |session, cancel, preparation| async move {
                    if cancel.is_cancelled() {
                        return Err(HostError::Cancelled);
                    }
                    if !Self::receiver_is_attached(&session, &ui)? {
                        return Err(HostError::Cancelled);
                    }
                    if handle == 0 || handle > 9_007_199_254_740_991 || !(1..=32).contains(&max) {
                        return Err(HostError::Invalid);
                    }
                    let reservation = tickets.reserve(generation, ui.clone())?;
                    let ticket_id = reservation.ticket_id();
                    let pull = session.ui_stream_pull_prepared(&ui, handle, max, preparation);
                    tokio::pin!(pull);
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            // The Core cancel signals the pull's context before
                            // waiting for its lock. Drain both actual futures; a
                            // transport cancellation is not physical completion.
                            let close = session.ui_stream_cancel(&ui, handle);
                            let _ = tokio::join!(&mut pull, close);
                            return Err(HostError::Cancelled);
                        }
                        result = &mut pull => result.map_err(core_error)?,
                    };
                    if !lifecycle.generation_is_active(generation)
                        || !Self::receiver_is_attached(&session, &ui)?
                    {
                        return Err(HostError::Cancelled);
                    }
                    let output = wire(&result, &ui)?;
                    let namespace = tickets.copy_namespace()?;
                    Ok((
                        UiTransportResponse {
                            namespace,
                            generation,
                            receiver: ui.clone(),
                            ticket_id,
                            payload: output,
                        },
                        reservation,
                    ))
                },
            )
            .await?;
        let (response, reservation) = completion.wait().await?;
        reservation.keep_until_ack();
        Ok(response)
    }

    pub async fn stream_cancel(
        &self,
        caller: HostCaller<'_>,
        route: UiRoute<'_>,
        id: u64,
        handle: u64,
        abort_pull: bool,
    ) -> Result<Option<UiTransportTicket>, HostError> {
        caller.check()?;
        let UiRoute {
            namespace,
            generation,
            receiver: ui,
        } = route;
        if !self.tickets.namespace_matches(namespace) {
            return Err(HostError::Cancelled);
        }
        if id == 0 || id > 9_007_199_254_740_991 {
            return Err(HostError::Invalid);
        }
        let ui = UiSessionId::parse(ui).map_err(|_| HostError::Invalid)?;
        if abort_pull {
            self.cancel(
                caller,
                UiRoute {
                    namespace,
                    generation,
                    receiver: ui.as_str(),
                },
                id,
                "stream-pull",
                Some(handle),
            )?;
            // Pull abort is an out-of-band control signal, never a response
            // ticket. The running operation sends the actual Core cancel.
            return Ok(None);
        }
        let key = OperationKey::new(
            self.tickets.namespace(),
            generation,
            ui.clone(),
            id,
            UiOperationKind::StreamCancel,
            Some(handle),
        );
        let tickets = self.tickets.clone();
        let lifecycle = self.lifecycle.clone();
        let completion = self.operations.spawn_operation(
            key,
            || self.generation_is_active(generation),
            move |session, cancel, _close_control| async move {
                if cancel.is_cancelled() {
                    return Err(HostError::Cancelled);
                }
                if !Self::receiver_is_attached(&session, &ui)? {
                    return Err(HostError::Cancelled);
                }
                if handle == 0 || handle > 9_007_199_254_740_991 {
                    return Err(HostError::Invalid);
                }
                let reservation = tickets.reserve(generation, ui.clone())?;
                let ticket_id = reservation.ticket_id();
                // Once started, Core close stays owned and polled through its
                // actual terminal result even if this IPC caller disappears.
                session
                    .ui_stream_cancel(&ui, handle)
                    .await
                    .map_err(core_error)?;
                if !lifecycle.generation_is_active(generation)
                    || !Self::receiver_is_attached(&session, &ui)?
                {
                    return Err(HostError::Cancelled);
                }
                let namespace = tickets.copy_namespace()?;
                Ok((
                    UiTransportTicket {
                        namespace,
                        generation,
                        receiver: ui,
                        ticket_id,
                    },
                    reservation,
                ))
            },
        )?;
        let (ticket, reservation) = completion.wait().await?;
        reservation.keep_until_ack();
        Ok(Some(ticket))
    }

    /// Bind the active Core frame to the original trusted HTTP frontend
    /// inventory before the native application publishes the frame.
    pub fn verify_frontend_inventory(
        &self,
        frame: &UiFrame,
        entry: &str,
        expected: &BTreeMap<String, Digest>,
    ) -> Result<(), HostError> {
        let session = self.active_for_generation_now(frame.generation)?;
        session
            .verify_ui_inventory(&frame.ui_session_id, entry, expected)
            .map_err(core_error)?;
        if !self.generation_is_active(frame.generation) {
            return Err(HostError::Cancelled);
        }
        Ok(())
    }

    /// Deliver a declared asset to the native, same-origin HTTP presenter.
    /// The presenter supplies the frame captured during native admission.
    pub fn frontend_asset(
        &self,
        frame: &UiFrame,
        path: &str,
    ) -> Result<Option<tobkiri_core::VerifiedSourceBytes>, HostError> {
        if !path.starts_with("ui/") {
            return Err(HostError::AssetPath);
        }
        let session = self.active_for_generation_now(frame.generation)?;
        let result = match session.verified_ui_asset(&frame.ui_session_id, path) {
            Ok(bytes) => Some(bytes),
            Err(CoreError::NotFound(_)) => None,
            Err(error) => return Err(core_error(error)),
        };
        if !self.generation_is_active(frame.generation) {
            return Err(HostError::Cancelled);
        }
        Ok(result)
    }

    /// Observe the explicit declaration of the current native Shell frame.
    pub fn declares_shell_ui_port(
        &self,
        frame: &UiFrame,
        shape: &ShapeRef,
    ) -> Result<bool, HostError> {
        let session = self.active_for_generation_now(frame.generation)?;
        session
            .declares_ui_port(&frame.ui_session_id, frame.generation, shape)
            .map_err(core_error)
    }

    /// Dispatch an already-authorized native action to the current Core
    /// Session and the exact Pack admitted by the native receipt.
    #[allow(clippy::too_many_arguments)]
    pub async fn call_shell_ui_value_for_pack(
        &self,
        frame: &UiFrame,
        shape: ShapeRef,
        operation: OpName,
        args: &CanonValue,
        pack: &PackHash,
        deadline: std::time::Instant,
        cancellation: CancellationToken,
    ) -> Result<CoreBuffer, CoreError> {
        let retired = || CoreError::Invalid("the admitted Shell Session retired".into());
        let session = self
            .active_for_generation_now(frame.generation)
            .map_err(|_| retired())?;
        let attachment = session
            .ui_attachments()?
            .into_iter()
            .find(|attachment| {
                attachment.session == frame.ui_session_id
                    && attachment.generation == Some(frame.generation)
            })
            .ok_or_else(retired)?;
        let result = session
            .ui_invoke_value_for_pack_with_cancel(
                UiInvokeRequest {
                    session: &attachment.session,
                    host_session: &attachment.host_session,
                    generation: frame.generation,
                    receiver: &attachment.receiver,
                    shape,
                    op: operation,
                    args,
                },
                pack,
                deadline,
                cancellation,
            )
            .await;
        if !self.generation_is_active(frame.generation)
            || !Self::receiver_is_attached(&session, &attachment.session).map_err(|_| retired())?
        {
            return Err(retired());
        }
        result
    }

    /// Verified Pack asset plus the exact-source CSP bound to the active UI
    /// attachment that served it. No positive policy exists for a malformed
    /// request, an inactive or mismatched hash, or a failed verified lookup.
    pub async fn asset_with_policy(&self, uri: &str) -> Result<PackAsset, HostError> {
        let request = PackAssetRequest::parse(uri)?;
        let mime = request.path.mime().ok_or(HostError::AssetPath)?;
        let generation = self.current_generation().ok_or(HostError::NoSession)?;
        let session = self.active_for_generation_now(generation)?;
        let attachment = session
            .ui_attachments()
            .map_err(|_| HostError::Core)?
            .into_iter()
            .find(|attachment| attachment.hash.hex() == request.hash_hex)
            .ok_or(HostError::AssetPath)?;
        let bytes = session
            .verified_ui_asset(&attachment.session, request.path.as_str())
            .map_err(|_| HostError::AssetPath)?;
        if !self.generation_is_active(generation) {
            return Err(HostError::Cancelled);
        }
        // The find above enforced immutable active-attachment hash equality,
        // so the canonical request source is the verified hash.
        debug_assert_eq!(attachment.hash.hex(), request.hash_hex);
        let csp = request.pack_ui_policy()?;
        Ok(PackAsset { bytes, mime, csp })
    }

    pub async fn asset(
        &self,
        uri: &str,
    ) -> Result<(tobkiri_core::VerifiedSourceBytes, &'static str), HostError> {
        let PackAsset { bytes, mime, .. } = self.asset_with_policy(uri).await?;
        Ok((bytes, mime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::{Barrier, atomic::AtomicU64};
    use tobkiri_core::{
        ApprovalAnswer, ApprovalPrompt, HostError as IoError, TrustedPrompt, UiEmbed,
    };

    fn caller() -> HostCaller<'static> {
        HostCaller {
            label: "core-host",
            url: "tauri://localhost/",
        }
    }

    #[tokio::test]
    async fn asset_policy_never_exists_for_inactive_or_malformed_requests() {
        let (launcher, _profile, _dir) = launcher_fixture().await;
        let hash = "a".repeat(64);
        for uri in [
            format!("tobkiri-pack://{hash}/ui/index.html"),
            format!("http://tobkiri-pack.localhost/{hash}/ui/index.html"),
            format!("https://tobkiri-pack.localhost/{hash}/ui/index.html"),
            format!("tobkiri-pack://{hash}/ui/../pack.json"),
            "not a pack uri".to_string(),
        ] {
            assert!(launcher.asset_with_policy(&uri).await.is_err(), "{uri}");
        }
    }

    // These tests exercise Host scheduling over an ordinarily approved, real
    // Core-minted UI and its real preparation/publication/one-use claim. The
    // DATA Pack has no provider ports: no model/Flow/GUI acceptance is claimed.
    async fn prepared_ui_fixture() -> (Arc<LauncherCore>, UiFrame, tempfile::TempDir) {
        let (launcher, binding, expected_hash, directory) =
            prepared_ui_binding_fixture(Arc::new(RejectingEmbedUiHost::default())).await;
        let mut frames = launcher
            .start_bound_presentation(&binding, &CancellationToken::new(), Arc::new(AssetUiHost))
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        let frame = frames.pop().unwrap();
        assert_eq!(frame.pack_hash, expected_hash);
        (Arc::new(launcher), frame, directory)
    }

    async fn prepared_ui_binding_fixture(
        host: Arc<dyn HostIo>,
    ) -> (LauncherCore, ProfileStartBinding, String, tempfile::TempDir) {
        let (launcher, profile_id, directory) = launcher_fixture_with_host(host).await;
        let (profile, head) = launcher.core.profile(&profile_id).unwrap();
        let pack_root = directory.path().join("prepared-ui-pack");
        std::fs::create_dir_all(pack_root.join("ui")).unwrap();
        let html = "<!doctype html><p>Prepared UI fixture</p>";
        std::fs::write(pack_root.join("ui/index.html"), html).unwrap();
        let manifest = serde_json::json!({
            "format":"tobkiri.pack/1", "id":"local.prepared-ui", "version":"1.0.0",
            "publisher_key":null, "runtime":{"kind":"data"},
            "shapes":[], "ports":{"provides":[],"consumes":[],"untyped":[]},
            "flows":[], "overlays":[], "stores":[], "permissions":profile.ceiling,
            "ui":{"entry":"ui/index.html","ports_used":[]},
            "files":[{"path":"ui/index.html", "sha256":tobkiri_core::Digest::hash(html.as_bytes()).to_string(), "size":html.len()}],
        });
        std::fs::write(
            pack_root.join("pack.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let verified = tobkiri_core::pack::verify_directory(&pack_root, &BTreeMap::new()).unwrap();
        let mut document = serde_json::to_value(&profile).unwrap();
        document["packs"] = serde_json::json!([{
            "id":"local.prepared-ui", "version":"1.0.0", "sha256":verified.hash.to_string(),
            "source":format!("file:{}", pack_root.display()),
        }]);
        document["pack_limits"] = serde_json::json!({"local.prepared-ui":document["ceiling"]});
        document["startup"]["ui"] = serde_json::json!("local.prepared-ui");
        let profile =
            tobkiri_core::profile::parse_profile(&serde_json::to_vec(&document).unwrap()).unwrap();
        let head = launcher
            .core
            .save_profile(profile, Some(head))
            .await
            .unwrap();
        let binding = launcher
            .core
            .profile_start_binding(&profile_id, &head)
            .unwrap();
        (launcher, binding, verified.hash.to_string(), directory)
    }

    fn register_prepared_invoke(launcher: &LauncherCore, frame: &UiFrame, id: u64) -> OperationKey {
        launcher
            .register_ui_operation(
                caller(),
                UiRoute {
                    namespace: launcher.tickets.namespace(),
                    generation: frame.generation,
                    receiver: frame.ui_session_id.as_str(),
                },
                id,
                "invoke",
                None,
            )
            .unwrap();
        operation_key(
            launcher.tickets.namespace(),
            frame.generation,
            frame.ui_session_id.as_str(),
            id,
            UiOperationKind::Invoke,
            None,
        )
    }

    fn dispatch_boundary(
        registry: &OperationRegistry,
        boundary: DispatchBoundary,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, observed) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let mut slot = registry.dispatch_hook.lock().unwrap();
        assert!(slot.is_none());
        *slot = Some(DispatchHook {
            boundary,
            reached,
            release: wait,
        });
        (observed, release)
    }

    fn start_prepared_test_task(
        launcher: &LauncherCore,
        key: OperationKey,
        started: Arc<AtomicU64>,
    ) -> tokio::task::JoinHandle<Result<OperationWaiter<()>, HostError>> {
        let registry = launcher.operations.clone();
        let lifecycle = launcher.lifecycle.clone();
        let generation = key.scope.generation;
        tokio::spawn(async move {
            registry
                .spawn_prepared_operation(
                    key,
                    move || lifecycle.generation_is_active(generation),
                    move |_session, _cancel, owner| {
                        started.fetch_add(1, Ordering::SeqCst);
                        async move {
                            drop(owner);
                            Ok(())
                        }
                    },
                )
                .await
        })
    }

    #[tokio::test]
    async fn actual_preparing_duplicate_and_cancel_do_not_mint_or_wake_a_replacement_owner() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let session = launcher
            .active_for_generation_now(frame.generation)
            .unwrap();
        let key = operation_key(
            launcher.tickets.namespace(),
            frame.generation,
            frame.ui_session_id.as_str(),
            1,
            UiOperationKind::Invoke,
            None,
        );
        let pending = match launcher
            .operations
            .begin_registration(&key, &session, || {
                launcher.generation_is_active(frame.generation)
            })
            .unwrap()
        {
            RegistrationStart::Prepare(pending) => pending,
            RegistrationStart::Existing(_) => panic!("first registration"),
        };
        assert!(matches!(
            launcher
                .operations
                .begin_registration(&key, &session, || launcher
                    .generation_is_active(frame.generation)),
            Err(HostError::Limit)
        ));
        launcher
            .operations
            .cancel(&key, || launcher.generation_is_active(frame.generation))
            .unwrap();
        assert!(!pending.cancel.is_cancelled());
        let attachment = session
            .ui_attachments()
            .unwrap()
            .into_iter()
            .find(|row| row.session == frame.ui_session_id)
            .unwrap();
        let owner = session
            .ui_operation_preparation(
                &attachment.session,
                &attachment.host_session,
                frame.generation,
                &attachment.receiver,
                pending.cancel.clone(),
            )
            .unwrap();
        assert_eq!(owner.accepted(), None);
        let control = owner.close_handle();
        let token = owner.external_token();
        assert!(matches!(
            launcher
                .operations
                .finish_registration(&key, pending, Ok(owner), || launcher
                    .generation_is_active(frame.generation)),
            Err(HostError::Cancelled)
        ));
        assert!(token.is_cancelled());
        control.deliver().unwrap();
        assert_eq!(launcher.operations.active_len(), 0);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        drop(control);
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_preparing_expiry_preserves_deadline_cause_until_same_owner_install() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let session = launcher
            .active_for_generation_now(frame.generation)
            .unwrap();
        let key = operation_key(
            launcher.tickets.namespace(),
            frame.generation,
            frame.ui_session_id.as_str(),
            1,
            UiOperationKind::Invoke,
            None,
        );
        let pending = match launcher
            .operations
            .begin_registration(&key, &session, || {
                launcher.generation_is_active(frame.generation)
            })
            .unwrap()
        {
            RegistrationStart::Prepare(pending) => pending,
            RegistrationStart::Existing(_) => panic!("first registration"),
        };
        {
            let mut state = launcher.operations.state.lock().unwrap();
            let record = state.active.get_mut(&key).unwrap();
            let OperationPhase::Preparing { expires_at, .. } = &mut record.phase else {
                panic!("preparing")
            };
            *expires_at = Instant::now() - Duration::from_secs(1);
        }
        launcher
            .operations
            .cancel(&key, || launcher.generation_is_active(frame.generation))
            .unwrap();
        {
            let state = launcher.operations.state.lock().unwrap();
            assert_eq!(
                state.active.get(&key).unwrap().termination,
                Some(UiOperationTermination::Deadline)
            );
        }
        assert!(!pending.cancel.is_cancelled());
        let attachment = session
            .ui_attachments()
            .unwrap()
            .into_iter()
            .find(|row| row.session == frame.ui_session_id)
            .unwrap();
        let owner = session
            .ui_operation_preparation(
                &attachment.session,
                &attachment.host_session,
                frame.generation,
                &attachment.receiver,
                pending.cancel.clone(),
            )
            .unwrap();
        assert_eq!(owner.accepted(), None);
        let control = owner.close_handle();
        let token = owner.external_token();
        assert!(matches!(
            launcher
                .operations
                .finish_registration(&key, pending, Ok(owner), || launcher
                    .generation_is_active(frame.generation)),
            Err(HostError::Cancelled)
        ));
        assert!(token.is_cancelled());
        control.deliver().unwrap();
        assert_eq!(launcher.operations.active_len(), 0);
        drop(control);
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_prepared_registration_binds_original_owner_before_ack_and_reuses_it() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (identity, deadline, control, session) = {
            let state = launcher.operations.state.lock().unwrap();
            let record = state.active.get(&key).unwrap();
            let owner = record.preparation.as_ref().unwrap();
            let control = record.close_control.as_ref().unwrap();
            assert!(std::ptr::eq(&**control, &*owner.close_handle()));
            assert_eq!(owner.accepted(), None);
            assert!(!record.preparation_taken);
            (
                record.identity,
                owner.deadline(),
                control.clone(),
                record.session.as_ref().unwrap().clone(),
            )
        };
        let second = launcher
            .register_ui_operation(
                caller(),
                UiRoute {
                    namespace: launcher.tickets.namespace(),
                    generation: frame.generation,
                    receiver: frame.ui_session_id.as_str(),
                },
                1,
                "invoke",
                None,
            )
            .unwrap();
        assert_eq!(second, key.registration());
        {
            let state = launcher.operations.state.lock().unwrap();
            let record = state.active.get(&key).unwrap();
            assert_eq!(record.identity, identity);
            assert_eq!(record.preparation.as_ref().unwrap().deadline(), deadline);
            assert!(std::ptr::eq(
                &**record.close_control.as_ref().unwrap(),
                &*control
            ));
            assert!(Arc::ptr_eq(record.session.as_ref().unwrap(), &session));
        }
        assert_eq!(launcher.operations.active_len(), 1);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        drop(control);
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_prepared_cancel_after_publication_prevents_claim_and_native_spawn() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (published, release) =
            dispatch_boundary(&launcher.operations, DispatchBoundary::AfterPublish);
        let started = Arc::new(AtomicU64::new(0));
        let task = start_prepared_test_task(&launcher, key.clone(), started.clone());
        published.await.unwrap();
        {
            let state = launcher.operations.state.lock().unwrap();
            let record = state.active.get(&key).unwrap();
            assert!(record.preparation_taken);
            assert!(record.preparation.is_none());
            assert!(matches!(
                &record.phase,
                OperationPhase::Registered {
                    cancel_requested: false,
                    ..
                }
            ));
        }
        launcher
            .cancel(
                caller(),
                UiRoute {
                    namespace: launcher.tickets.namespace(),
                    generation: frame.generation,
                    receiver: frame.ui_session_id.as_str(),
                },
                1,
                "invoke",
                None,
            )
            .unwrap();
        release.send(()).unwrap();
        assert!(matches!(task.await.unwrap(), Err(HostError::Cancelled)));
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(launcher.operations.active_len(), 0);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_prepared_retirement_after_publication_prevents_native_spawn() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (published, release) =
            dispatch_boundary(&launcher.operations, DispatchBoundary::AfterPublish);
        let started = Arc::new(AtomicU64::new(0));
        let task = start_prepared_test_task(&launcher, key, started.clone());
        published.await.unwrap();
        launcher.retire_active_generation().unwrap();
        release.send(()).unwrap();
        assert!(matches!(task.await.unwrap(), Err(HostError::Cancelled)));
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(launcher.operations.active_len(), 0);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_prepared_expiry_after_publication_prevents_native_spawn() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (published, release) =
            dispatch_boundary(&launcher.operations, DispatchBoundary::AfterPublish);
        let started = Arc::new(AtomicU64::new(0));
        let task = start_prepared_test_task(&launcher, key.clone(), started.clone());
        published.await.unwrap();
        expire_registration(&launcher.operations, &key);
        release.send(()).unwrap();
        assert!(matches!(task.await.unwrap(), Err(HostError::Cancelled)));
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(launcher.operations.active_len(), 0);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_dropped_publication_waiter_retires_unstarted_record_without_native_spawn() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (published, _release) =
            dispatch_boundary(&launcher.operations, DispatchBoundary::AfterPublish);
        let started = Arc::new(AtomicU64::new(0));
        let task = start_prepared_test_task(&launcher, key.clone(), started.clone());
        published.await.unwrap();
        task.abort();
        let failure = match task.await {
            Err(error) => error,
            Ok(_) => panic!("publication waiter must be aborted"),
        };
        assert!(failure.is_cancelled());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(launcher.operations.active_len(), 0);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        assert!(matches!(
            launcher.register_ui_operation(
                caller(),
                UiRoute {
                    namespace: launcher.tickets.namespace(),
                    generation: frame.generation,
                    receiver: frame.ui_session_id.as_str(),
                },
                1,
                "invoke",
                None
            ),
            Err(HostError::Duplicate)
        ));
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn actual_prepared_claim_before_cancel_keeps_running_custody_until_native_return() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let (claimed, release_spawn) =
            dispatch_boundary(&launcher.operations, DispatchBoundary::AfterClaim);
        let (started_send, started) = tokio::sync::oneshot::channel();
        let (release_work, work_release) = tokio::sync::oneshot::channel();
        let registry = launcher.operations.clone();
        let lifecycle = launcher.lifecycle.clone();
        let task_key = key.clone();
        let generation = frame.generation;
        let task = tokio::spawn(async move {
            registry
                .spawn_prepared_operation(
                    task_key,
                    move || lifecycle.generation_is_active(generation),
                    move |session, cancel, owner| async move {
                        assert_eq!(owner.accepted(), Some(UiOperationTermination::Manual));
                        let _ = started_send.send(());
                        // Observe the actual accepted token; retain the original
                        // owner and Session through this native task's real return.
                        cancel.cancelled().await;
                        work_release.await.map_err(|_| HostError::Core)?;
                        drop(owner);
                        drop(session);
                        Err::<(), HostError>(HostError::Cancelled)
                    },
                )
                .await
        });
        claimed.await.unwrap();
        launcher
            .cancel(
                caller(),
                UiRoute {
                    namespace: launcher.tickets.namespace(),
                    generation,
                    receiver: frame.ui_session_id.as_str(),
                },
                1,
                "invoke",
                None,
            )
            .unwrap();
        launcher.operations.retire_receiver(&key.scope).unwrap();
        release_spawn.send(()).unwrap();
        let waiter = task.await.unwrap().unwrap();
        started.await.unwrap();
        {
            let state = launcher.operations.state.lock().unwrap();
            let record = state.active.get(&key).unwrap();
            assert!(
                matches!(&record.phase, OperationPhase::Running { cancel_requested: true, cancel } if cancel.is_cancelled())
            );
            assert!(record.session.is_some());
            assert_eq!(record.termination, Some(UiOperationTermination::Manual));
            assert_eq!(record.retirement, Some(UiOperationTermination::Retired));
        }
        assert_eq!(launcher.operations.active_len(), 1);
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        release_work.send(()).unwrap();
        assert!(matches!(waiter.wait().await, Err(HostError::Cancelled)));
        assert_eq!(launcher.operations.active_len(), 0);
        launcher.stop(caller()).await.unwrap();
    }

    struct RegistryWake {
        registry: Arc<OperationRegistry>,
        outside: AtomicU64,
        inside: AtomicU64,
    }
    impl std::task::Wake for RegistryWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            if self.registry.state.try_lock().is_ok() {
                self.outside.fetch_add(1, Ordering::SeqCst);
            } else {
                self.inside.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[tokio::test]
    async fn actual_prepared_cancel_delivers_original_token_wake_outside_registry_guard() {
        let (launcher, frame, _directory) = prepared_ui_fixture().await;
        let key = register_prepared_invoke(&launcher, &frame, 1);
        let token = {
            let state = launcher.operations.state.lock().unwrap();
            state
                .active
                .get(&key)
                .unwrap()
                .preparation
                .as_ref()
                .unwrap()
                .external_token()
        };
        let wake = Arc::new(RegistryWake {
            registry: launcher.operations.clone(),
            outside: AtomicU64::new(0),
            inside: AtomicU64::new(0),
        });
        {
            let waker = std::task::Waker::from(wake.clone());
            let mut context = std::task::Context::from_waker(&waker);
            let mut cancelled = std::pin::pin!(token.cancelled());
            assert!(cancelled.as_mut().poll(&mut context).is_pending());
            launcher
                .cancel(
                    caller(),
                    UiRoute {
                        namespace: launcher.tickets.namespace(),
                        generation: frame.generation,
                        receiver: frame.ui_session_id.as_str(),
                    },
                    1,
                    "invoke",
                    None,
                )
                .unwrap();
            assert!(token.is_cancelled());
            assert!(wake.outside.load(Ordering::SeqCst) > 0);
            assert_eq!(wake.inside.load(Ordering::SeqCst), 0);
        }
        launcher.stop(caller()).await.unwrap();
    }

    async fn launcher_fixture() -> (LauncherCore, ProfileId, tempfile::TempDir) {
        launcher_fixture_with_host(Arc::new(ClosedHost)).await
    }

    #[tokio::test]
    async fn native_activation_starts_the_bound_profile_and_rejects_expired_starts() {
        let (launcher, id, _directory) = launcher_fixture().await;
        let (_, head) = launcher.core.profile(&id).unwrap();
        let binding = launcher.core.profile_start_binding(&id, &head).unwrap();
        let activation = CancellationToken::new();
        launcher.start_bound(&binding, &activation).await.unwrap();
        let active = launcher.current_generation().unwrap();
        let session = launcher.active_for_generation_now(active).unwrap();
        assert_eq!(session.plan_digest(), &binding.plan_digest);
        drop(session);
        let expired = CancellationToken::new();
        expired.cancel();
        assert!(matches!(
            launcher.start_bound(&binding, &expired).await,
            Err(HostError::Cancelled)
        ));
        assert_eq!(launcher.current_generation(), Some(active));
        let mut stale = binding;
        stale.head = tobkiri_core::Digest::hash(b"superseded head");
        assert!(launcher.start_bound(&stale, &activation).await.is_err());
        assert_eq!(launcher.current_generation(), Some(active));
        launcher.shutdown_from_native_owner().await.unwrap();
        assert_eq!(launcher.current_generation(), None);
    }

    #[tokio::test]
    async fn presentation_frontend_uses_the_complete_verified_inventory_until_retirement() {
        let host = Arc::new(AssetUiHost);
        let (launcher, binding, pack_hash, _directory) =
            prepared_ui_binding_fixture(host.clone()).await;
        let activation = CancellationToken::new();
        let frames = launcher
            .start_bound_presentation(&binding, &activation, host)
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.pack_hash, pack_hash);
        let entry = "ui/index.html";
        let html = b"<!doctype html><p>Prepared UI fixture</p>";
        let expected = BTreeMap::from([(entry.to_owned(), Digest::hash(html))]);

        launcher
            .verify_frontend_inventory(frame, entry, &expected)
            .unwrap();
        let actual = launcher.frontend_asset(frame, entry).unwrap().unwrap();
        assert_eq!(actual.as_ref(), html);
        assert!(
            launcher
                .frontend_asset(frame, "ui/missing.js")
                .unwrap()
                .is_none()
        );
        assert!(launcher.frontend_asset(frame, "pack.json").is_err());
        for inventory in [
            BTreeMap::new(),
            BTreeMap::from([(entry.to_owned(), Digest::hash(b"obsolete"))]),
            BTreeMap::from([
                (entry.to_owned(), Digest::hash(html)),
                ("ui/extra.js".to_owned(), Digest::hash(b"unavailable")),
            ]),
        ] {
            assert!(
                launcher
                    .verify_frontend_inventory(frame, entry, &inventory)
                    .is_err()
            );
        }
        assert!(
            launcher
                .verify_frontend_inventory(frame, "ui/wrong.html", &expected)
                .is_err()
        );

        activation.cancel();
        assert!(matches!(
            launcher.frontend_asset(frame, entry),
            Err(HostError::Cancelled)
        ));
        launcher.shutdown_from_native_owner().await.unwrap();
        let state = launcher.operations.state.lock().unwrap();
        assert!(state.sessions.active.is_none());
        assert!(state.sessions.retiring.is_none());
    }

    #[tokio::test]
    async fn presentation_start_rejects_headless_profile_without_publishing_a_session() {
        let (launcher, id, _directory) = launcher_fixture().await;
        let (_, head) = launcher.core.profile(&id).unwrap();
        let binding = launcher.core.profile_start_binding(&id, &head).unwrap();

        assert!(matches!(
            launcher
                .start_bound_presentation(
                    &binding,
                    &CancellationToken::new(),
                    Arc::new(AssetUiHost)
                )
                .await,
            Err(HostError::Core)
        ));
        assert_eq!(launcher.current_generation(), None);
        let state = launcher.operations.state.lock().unwrap();
        assert!(state.sessions.active.is_none());
        assert!(state.sessions.retiring.is_none());
    }

    #[tokio::test]
    async fn presentation_start_rejects_failed_embed_without_publishing_a_session() {
        let host = Arc::new(RejectingEmbedUiHost::default());
        let (launcher, binding, _hash, _directory) =
            prepared_ui_binding_fixture(Arc::new(AssetUiHost)).await;

        assert!(matches!(
            launcher
                .start_bound_presentation(&binding, &CancellationToken::new(), host.clone())
                .await,
            Err(HostError::Core)
        ));
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        assert_eq!(launcher.current_generation(), None);
        let state = launcher.operations.state.lock().unwrap();
        assert!(state.sessions.active.is_none());
        assert!(state.sessions.retiring.is_none());
    }

    #[tokio::test]
    async fn cancelled_published_activation_retires_only_its_bound_generation() {
        let (launcher, id, _directory) = launcher_fixture().await;
        let (_, head) = launcher.core.profile(&id).unwrap();
        let binding = launcher.core.profile_start_binding(&id, &head).unwrap();
        let activation = CancellationToken::new();
        launcher.start_bound(&binding, &activation).await.unwrap();
        let old_generation = launcher.current_generation().unwrap();
        let old_session = launcher.active_for_generation_now(old_generation).unwrap();

        activation.cancel();
        assert_eq!(launcher.current_generation(), None);
        assert!(matches!(
            launcher.active_for_generation_now(old_generation),
            Err(HostError::Cancelled)
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = launcher.operations.cleanup_changed.notified();
                let retired = {
                    let state = launcher.operations.state.lock().unwrap();
                    state.sessions.active.is_none() && state.sessions.retiring.is_none()
                };
                if retired {
                    break;
                }
                changed.await;
            }
        })
        .await
        .expect("the activation observer must retire and drain its Session");

        // The old activation is already fully drained before its replacement
        // publishes, so the delayed-observer check below is deterministic.
        let replacement_activation = CancellationToken::new();
        launcher
            .start_bound(&binding, &replacement_activation)
            .await
            .unwrap();
        let replacement_generation = launcher.current_generation().unwrap();
        assert_ne!(replacement_generation, old_generation);
        let replacement = launcher
            .active_for_generation_now(replacement_generation)
            .unwrap();
        assert!(!Arc::ptr_eq(&old_session, &replacement));

        // Model a delayed completion from the old observer. The exact-
        // generation check must reject it before lifecycle state is touched.
        retire_session_parts(
            &launcher.operations,
            &launcher.tickets,
            Some(old_generation),
            |_| panic!("a stale activation must not invalidate its replacement"),
        )
        .unwrap();
        assert_eq!(launcher.current_generation(), Some(replacement_generation));
        assert!(
            launcher
                .active_for_generation_now(replacement_generation)
                .is_ok()
        );
        launcher.shutdown_from_native_owner().await.unwrap();
        assert!(!replacement_activation.is_cancelled());
    }

    #[tokio::test]
    async fn native_owner_shutdown_drains_and_refuses_restart_without_a_synthetic_ui_caller() {
        let (launcher, id, _directory) = launcher_fixture().await;
        launcher.start(caller(), id.as_str()).await.unwrap();
        let generation = launcher
            .current_generation()
            .expect("actual started Session");
        assert!(matches!(
            launcher
                .stop(HostCaller {
                    label: "foreign",
                    url: "https://foreign.invalid/"
                })
                .await,
            Err(HostError::Caller)
        ));
        assert_eq!(launcher.current_generation(), Some(generation));
        assert!(launcher.active_for_generation_now(generation).is_ok());

        // UI Stop keeps its original ability to start the same Profile again.
        launcher.stop(caller()).await.unwrap();
        launcher.start(caller(), id.as_str()).await.unwrap();
        let restarted = launcher.current_generation().unwrap();
        launcher.request_native_shutdown();
        assert_eq!(launcher.current_generation(), None);
        assert!(launcher.active_for_generation_now(restarted).is_err());
        assert!(matches!(
            launcher.start(caller(), id.as_str()).await,
            Err(HostError::Cancelled)
        ));
        launcher.shutdown_from_native_owner().await.unwrap();
        assert_eq!(launcher.current_generation(), None);
        // A repeated native exit still waits through the same cleanup path.
        launcher.shutdown_from_native_owner().await.unwrap();
        assert!(matches!(
            launcher.start(caller(), id.as_str()).await,
            Err(HostError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn native_shutdown_before_publication_closes_the_actual_unpublished_session() {
        let (launcher, profile, _directory) = launcher_fixture().await;
        let generation = launcher.next_generation().unwrap();
        let lifecycle = launcher.next_lifecycle().unwrap();
        let session = Arc::new(launcher.core.start(&profile).await.unwrap());
        launcher.request_native_shutdown();
        assert!(matches!(
            launcher.operations.publish_session(
                ActiveSession {
                    session: session.clone(),
                    generation,
                    runtime: tokio::runtime::Handle::current(),
                    activation_observation: None,
                },
                || launcher.startup_is_current(lifecycle, generation),
                || panic!("native shutdown must prevent startup publication"),
            ),
            Err(HostError::Cancelled)
        ));
        launcher
            .close_unpublished(
                session.clone(),
                generation,
                tokio::runtime::Handle::current(),
            )
            .await
            .unwrap();
        launcher.shutdown_from_native_owner().await.unwrap();
        assert!(session.bind_ui_generation(generation).is_err());
        let state = launcher.operations.state.lock().unwrap();
        assert!(state.sessions.active.is_none());
        assert!(state.sessions.retiring.is_none());
    }

    #[tokio::test]
    async fn frontend_wrapper_retains_the_actual_shared_core_without_reopening_it() {
        let (original, id, _directory) = launcher_fixture().await;
        let shared = original.core.clone();
        let weak = Arc::downgrade(&shared);
        let expected_head = shared.profile(&id).unwrap().1;
        drop(original);

        let wrapper = LauncherCore::from_shared_core_with_tickets(
            shared.clone(),
            TransportTickets::default(),
        );
        assert!(Arc::ptr_eq(&wrapper.core, &shared));
        drop(shared);
        assert!(
            weak.upgrade().is_some(),
            "the wrapper retains the actual runtime owner"
        );
        assert_eq!(wrapper.core.profile(&id).unwrap().1, expected_head);
        assert_eq!(wrapper.profile_ids(caller()).unwrap(), vec![id]);
        drop(wrapper);
        assert!(
            weak.upgrade().is_none(),
            "wrapper drop releases its original ownership"
        );
    }

    async fn launcher_fixture_with_host(
        host: Arc<dyn HostIo>,
    ) -> (LauncherCore, ProfileId, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let launcher = LauncherCore::open_with_config_and_tickets(
            host,
            CoreConfig::for_test_data_root(directory.path().canonicalize().unwrap()),
            TransportTickets::default(),
        )
        .unwrap();
        // An ordinary deny-by-default Profile goes through Core's real
        // persistence, approval, compiler, factory, and admission paths.
        let profile = tobkiri_core::profile::parse_profile(
            br#"{
                "format":"tobkiri.profile/1", "id":"prof_launcher_lifecycle",
                "name":"Launcher lifecycle fixture", "packs":[], "publishers":{},
                "ceiling":{
                    "wasm":{"fuel_per_call":100000,"memory_mib":8,"wall_ms":1000},
                    "loops":{"max_iterations":8,"max_wall_ms":1000,"max_cost_units":100}
                },
                "pack_limits":{}, "bindings":{}, "overlay_order":[], "user_overlays":[],
                "startup":{"inputs":[],"ui":null}
            }"#,
        )
        .unwrap();
        let id = profile.id.clone();
        launcher.core.save_profile(profile, None).await.unwrap();
        (launcher, id, directory)
    }

    /// Trusted test host supplies only ordinary approval and embedding replies;
    /// Core still verifies the Pack, saves/compiles the Profile, and mints the UI.
    struct AssetUiHost;
    #[async_trait]
    impl TrustedPrompt for AssetUiHost {
        async fn prompt_approval(&self, _: ApprovalPrompt) -> ApprovalAnswer {
            ApprovalAnswer::Approve
        }
    }
    #[async_trait]
    impl HostIo for AssetUiHost {
        fn display(&self, _: &str, _: &CanonValue) {}
        async fn terminal_read_line(&self, _: &str) -> Result<String, IoError> {
            Err(IoError("unavailable".into()))
        }
        fn terminal_write(&self, _: &str) {}
        fn embed_ui(&self, _: UiEmbed) -> Result<UiSessionId, IoError> {
            UiSessionId::parse("host_asset_fixture").map_err(|error| IoError(error.to_string()))
        }
        async fn pick_directory(&self, _: &str) -> Option<std::path::PathBuf> {
            None
        }
    }

    #[derive(Default)]
    struct RejectingEmbedUiHost {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl TrustedPrompt for RejectingEmbedUiHost {
        async fn prompt_approval(&self, _: ApprovalPrompt) -> ApprovalAnswer {
            ApprovalAnswer::Approve
        }
    }
    #[async_trait]
    impl HostIo for RejectingEmbedUiHost {
        fn display(&self, _: &str, _: &CanonValue) {}
        async fn terminal_read_line(&self, _: &str) -> Result<String, IoError> {
            Err(IoError("unavailable".into()))
        }
        fn terminal_write(&self, _: &str) {}
        fn embed_ui(&self, _: UiEmbed) -> Result<UiSessionId, IoError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(IoError("fixture rejects UI embedding".into()))
        }
        async fn pick_directory(&self, _: &str) -> Option<std::path::PathBuf> {
            None
        }
    }

    #[tokio::test]
    async fn asset_policy_requires_actual_active_attachment_and_verified_file_map() {
        let (launcher, profile_id, directory) =
            launcher_fixture_with_host(Arc::new(AssetUiHost)).await;
        let (profile, head) = launcher.core.profile(&profile_id).unwrap();
        let pack_root = directory.path().join("asset-pack");
        std::fs::create_dir_all(pack_root.join("ui")).unwrap();
        let originals = [
            (
                "ui/index.html",
                "<!doctype html><script type=module src=app.js></script>",
                "text/html; charset=utf-8",
            ),
            (
                "ui/app.js",
                "export const verified = true;",
                "text/javascript; charset=utf-8",
            ),
            (
                "ui/style.css",
                "body { color: black; }",
                "text/css; charset=utf-8",
            ),
        ];
        let mut files = Vec::new();
        for (path, text, _) in originals {
            std::fs::write(pack_root.join(path), text).unwrap();
            files.push(serde_json::json!({
                "path":path,
                "sha256":tobkiri_core::Digest::hash(text.as_bytes()).to_string(),
                "size":text.len(),
            }));
        }
        let manifest = serde_json::json!({
            "format":"tobkiri.pack/1", "id":"local.asset-ui", "version":"1.0.0",
            "publisher_key":null, "runtime":{"kind":"data"},
            "shapes":[], "ports":{"provides":[],"consumes":[],"untyped":[]},
            "flows":[], "overlays":[], "stores":[], "permissions":profile.ceiling,
            "ui":{"entry":"ui/index.html","ports_used":[]}, "files":files,
        });
        std::fs::write(
            pack_root.join("pack.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let verified = tobkiri_core::pack::verify_directory(&pack_root, &BTreeMap::new()).unwrap();
        let mut document = serde_json::to_value(&profile).unwrap();
        document["packs"] = serde_json::json!([{
            "id":"local.asset-ui", "version":"1.0.0", "sha256":verified.hash.to_string(),
            "source":format!("file:{}", pack_root.display()),
        }]);
        document["pack_limits"] = serde_json::json!({"local.asset-ui":document["ceiling"]});
        document["startup"]["ui"] = serde_json::json!("local.asset-ui");
        let profile =
            tobkiri_core::profile::parse_profile(&serde_json::to_vec(&document).unwrap()).unwrap();
        launcher
            .core
            .save_profile(profile, Some(head))
            .await
            .unwrap();
        let frames = launcher.start(caller(), profile_id.as_str()).await.unwrap();
        let [frame] = frames.as_slice() else {
            panic!("real UI startup must mint exactly one attachment");
        };
        assert_eq!(frame.pack_hash, verified.hash.to_string());
        // Serving remains on the original verified material, not a new read
        // from the now-mutated source directory.
        std::fs::write(pack_root.join("ui/app.js"), "unverified replacement").unwrap();
        let hash = verified.hash.hex();
        let other_hash = if hash == "a".repeat(64) {
            "b".repeat(64)
        } else {
            "a".repeat(64)
        };
        for prefix in [
            format!("tobkiri-pack://{hash}/"),
            format!("http://tobkiri-pack.localhost/{hash}/"),
        ] {
            for (path, expected, expected_mime) in originals {
                let asset = launcher
                    .asset_with_policy(&format!("{prefix}{path}"))
                    .await
                    .unwrap();
                assert_eq!(asset.bytes, expected.as_bytes());
                assert_eq!(asset.mime, expected_mime);
                for name in ["script-src", "style-src"] {
                    let directive = asset
                        .csp
                        .split(';')
                        .map(str::trim)
                        .find(|directive| directive.starts_with(&format!("{name} ")))
                        .unwrap();
                    assert_eq!(directive, format!("{name} {prefix}"));
                }
                assert!(!asset.csp.contains(&other_hash));
            }
            for missing in ["ui/missing.js", "ui/%2e%2e/pack.json", "ui/a%2fb.js"] {
                assert!(
                    launcher
                        .asset_with_policy(&format!("{prefix}{missing}"))
                        .await
                        .is_err()
                );
            }
        }
        assert!(
            launcher
                .asset_with_policy(&format!("tobkiri-pack://{other_hash}/ui/app.js"))
                .await
                .is_err()
        );
        assert!(
            launcher
                .asset_with_policy(&format!("https://tobkiri-pack.localhost/{hash}/ui/app.js"))
                .await
                .is_err()
        );
        launcher.stop(caller()).await.unwrap();
        for uri in [
            format!("tobkiri-pack://{hash}/ui/index.html"),
            format!("http://tobkiri-pack.localhost/{hash}/ui/app.js"),
        ] {
            assert!(matches!(
                launcher.asset_with_policy(&uri).await,
                Err(HostError::NoSession)
            ));
        }
    }

    fn operation_key(
        namespace: &str,
        generation: u64,
        receiver: &str,
        id: u64,
        kind: UiOperationKind,
        handle: Option<u64>,
    ) -> OperationKey {
        OperationKey::new(
            namespace,
            generation,
            UiSessionId::parse(receiver).unwrap(),
            id,
            kind,
            handle,
        )
    }

    fn expire_registration(registry: &OperationRegistry, key: &OperationKey) {
        let mut state = registry.state.lock().unwrap();
        let record = state.active.get_mut(key).unwrap();
        let OperationPhase::Registered { expires_at, .. } = &mut record.phase else {
            panic!("only an unclaimed registration can expire");
        };
        *expires_at = Instant::now();
    }

    struct ClosedHost;
    #[async_trait]
    impl TrustedPrompt for ClosedHost {
        async fn prompt_approval(&self, _: ApprovalPrompt) -> ApprovalAnswer {
            ApprovalAnswer::Unavailable
        }
    }
    #[async_trait]
    impl HostIo for ClosedHost {
        fn display(&self, _: &str, _: &CanonValue) {}
        async fn terminal_read_line(&self, _: &str) -> Result<String, IoError> {
            Err(IoError("unavailable".into()))
        }
        fn terminal_write(&self, _: &str) {}
        fn embed_ui(&self, _: UiEmbed) -> Result<UiSessionId, IoError> {
            Err(IoError("unavailable".into()))
        }
        async fn pick_directory(&self, _: &str) -> Option<std::path::PathBuf> {
            None
        }
    }

    #[test]
    fn wire_rejects_duplicate_identity_and_authority_fields_before_dispatch() {
        for json in [
            r#"{"id":1,"id":2,"shape":"owner.pack.port@1.0","op":"read","args":{}}"#,
            r#"{"id":1,"shape":"owner.pack.port@1.0","op":"read","args":{},"approved":true}"#,
            r#"{"id":1,"shape":"owner.pack.port@1.0","op":"read","args":{},"ui_session_id":"forged"}"#,
            r#"{"id":1,"shape":"owner.pack.port@1.0","op":"read","args":{"n":9007199254740992}}"#,
        ] {
            assert!(ui_request(json).is_err());
        }
        let valid = ui_request(
            r#"{"id":1,"shape":"owner.pack.port@1.0","op":"read","args":{"float":"-0e0"}}"#,
        )
        .unwrap();
        assert_eq!(valid.id, 1);
        assert_eq!(valid.args.get("float").unwrap().as_str(), Some("-0e0"));
    }

    #[test]
    fn ui_request_checks_host_json_byte_limit_before_parsing() {
        let oversized = " ".repeat(crate::transport::MAX_HOST_RESPONSE_BODY_BYTES + 1);
        assert!(matches!(ui_request(&oversized), Err(HostError::Limit)));

        let at_limit = " ".repeat(crate::transport::MAX_HOST_RESPONSE_BODY_BYTES);
        assert!(matches!(ui_request(&at_limit), Err(HostError::Invalid)));
    }

    #[test]
    fn malformed_request_retires_its_registration_without_a_flow_ticket() {
        let tickets = crate::transport::TransportTickets::default();
        let registry = OperationRegistry::default();
        let key = operation_key(
            tickets.namespace(),
            1,
            "frame_receiver",
            1,
            UiOperationKind::Invoke,
            None,
        );
        registry.register(key.clone(), || true).unwrap();
        registry.claim(&key, || true).unwrap();
        assert!(matches!(ui_request("{}"), Err(HostError::Invalid)));
        assert!(!registry.retire(&key).unwrap());
        assert_eq!(tickets.last_ticket_id().unwrap(), 0);
        assert_eq!(registry.active_len(), 0);
    }

    #[tokio::test]
    async fn missing_exact_session_retires_all_registered_dispatch_kinds() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::open(
            CoreConfig::for_test_data_root(directory.path().canonicalize().unwrap()),
            Arc::new(ClosedHost),
        )
        .unwrap();
        let launcher = LauncherCore::from_core(core);
        launcher.lifecycle.generation.store(1, Ordering::SeqCst);
        launcher
            .lifecycle
            .active_generation
            .store(1, Ordering::SeqCst);
        launcher.lifecycle.lifecycle.store(1, Ordering::SeqCst);
        launcher
            .lifecycle
            .active_lifecycle
            .store(1, Ordering::SeqCst);
        let namespace = launcher.tickets.namespace().to_owned();
        let ui = format!("ui_{}", ulid::Ulid::new());
        for (index, (kind, handle)) in [
            (UiOperationKind::Invoke, None),
            (UiOperationKind::StreamPull, Some(1)),
            (UiOperationKind::StreamCancel, Some(1)),
        ]
        .into_iter()
        .enumerate()
        {
            let id = index as u64 + 1;
            let key = operation_key(&namespace, 1, &ui, id, kind, handle);
            launcher.operations.register(key, || true).unwrap();
            let result = match kind {
                UiOperationKind::Invoke => launcher
                    .invoke(caller(), &namespace, 1, &ui, id, "{}")
                    .await
                    .map(|_| ()),
                UiOperationKind::StreamPull => launcher
                    .stream_pull(
                        caller(),
                        UiRoute {
                            namespace: &namespace,
                            generation: 1,
                            receiver: &ui,
                        },
                        id,
                        1,
                        1,
                    )
                    .await
                    .map(|_| ()),
                UiOperationKind::StreamCancel => launcher
                    .stream_cancel(
                        caller(),
                        UiRoute {
                            namespace: &namespace,
                            generation: 1,
                            receiver: &ui,
                        },
                        id,
                        1,
                        false,
                    )
                    .await
                    .map(|_| ()),
            };
            assert!(matches!(result, Err(HostError::NoSession)));
            assert_eq!(launcher.operations.active_len(), 0);
            assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        }
    }

    #[tokio::test]
    async fn navigation_stops_exact_session_promptly_and_reuses_one_cleanup_slot() {
        let (launcher, profile, _directory) = launcher_fixture().await;
        launcher.start(caller(), profile.as_str()).await.unwrap();
        let old = launcher.active().await.unwrap();
        let generation = launcher.current_generation().unwrap();

        // A current-thread runtime cannot poll cleanup until this synchronous
        // callback returns, so these checks observe request_shutdown itself.
        launcher.retire_active_generation().unwrap();
        assert!(launcher.current_generation().is_none());
        assert!(old.bind_ui_generation(generation).is_err());
        for _ in 0..16 {
            launcher.retire_active_generation().unwrap();
            let state = launcher.operations.state.lock().unwrap();
            assert!(state.sessions.active.is_none());
            let retiring = state.sessions.retiring.as_ref().unwrap();
            assert!(Arc::ptr_eq(&retiring.active.session, &old));
            assert!(retiring.phase == CleanupPhase::Running);
        }

        // Restart must await that exact cleanup before publishing a new Arc.
        launcher.start(caller(), profile.as_str()).await.unwrap();
        let new = launcher.active().await.unwrap();
        assert!(!Arc::ptr_eq(&new, &old));
        assert!(
            launcher
                .operations
                .state
                .lock()
                .unwrap()
                .sessions
                .retiring
                .is_none()
        );
        new.bind_ui_generation(launcher.current_generation().unwrap())
            .unwrap();

        // A delayed observation of the old task cannot clear the new Session.
        let mut stale = CleanupGuard {
            registry: launcher.operations.clone(),
            session: old,
            generation,
            completed: false,
        };
        stale.complete(true);
        assert!(Arc::ptr_eq(&launcher.active().await.unwrap(), &new));
        new.bind_ui_generation(launcher.current_generation().unwrap())
            .unwrap();
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn navigation_between_core_start_and_publication_closes_unpublished_arc() {
        let (launcher, profile, _directory) = launcher_fixture().await;
        let generation = launcher.next_generation().unwrap();
        let lifecycle = launcher.next_lifecycle().unwrap();
        let session = Arc::new(launcher.core.start(&profile).await.unwrap());
        launcher.retire_active_generation().unwrap();
        assert!(matches!(
            launcher.operations.publish_session(
                ActiveSession {
                    session: session.clone(),
                    generation,
                    runtime: tokio::runtime::Handle::current(),
                    activation_observation: None,
                },
                || launcher.startup_is_current(lifecycle, generation),
                || panic!("retired startup must never publish"),
            ),
            Err(HostError::Cancelled)
        ));
        launcher
            .close_unpublished(
                session.clone(),
                generation,
                tokio::runtime::Handle::current(),
            )
            .await
            .unwrap();
        assert!(session.bind_ui_generation(generation).is_err());
        let state = launcher.operations.state.lock().unwrap();
        assert!(state.sessions.active.is_none());
        assert!(state.sessions.retiring.is_none());
    }

    #[tokio::test]
    async fn unknown_cleanup_keeps_exact_arc_and_blocks_new_publication() {
        let (launcher, profile, _directory) = launcher_fixture().await;
        let session = Arc::new(launcher.core.start(&profile).await.unwrap());
        launcher
            .operations
            .retain_unpublished(ActiveSession {
                session: session.clone(),
                generation: 1,
                runtime: tokio::runtime::Handle::current(),
                activation_observation: None,
            })
            .unwrap();
        session.request_shutdown();
        let guard = CleanupGuard {
            registry: launcher.operations.clone(),
            session: session.clone(),
            generation: 1,
            completed: false,
        };
        // This is the same Drop path as a cancelled owning runtime or a
        // panicking cleanup task; unknown completion never releases capacity.
        drop(guard);
        assert!(matches!(
            launcher.operations.drain_retiring().await,
            Err(HostError::Core)
        ));
        assert!(matches!(
            launcher.start(caller(), profile.as_str()).await,
            Err(HostError::Core)
        ));
        let state = launcher.operations.state.lock().unwrap();
        let retiring = state.sessions.retiring.as_ref().unwrap();
        assert!(Arc::ptr_eq(&retiring.active.session, &session));
        assert!(retiring.phase == CleanupPhase::Failed);
        assert!(state.sessions.active.is_none());
    }

    #[tokio::test]
    async fn dropped_ipc_waiter_cancels_but_keeps_native_task_and_ticket_until_terminal() {
        let (launcher, profile, _directory) = launcher_fixture().await;
        launcher.start(caller(), profile.as_str()).await.unwrap();
        let generation = launcher.current_generation().unwrap();
        let namespace = launcher.tickets.namespace().to_owned();
        let key = operation_key(
            &namespace,
            generation,
            "native_task_fixture",
            1,
            UiOperationKind::Invoke,
            None,
        );
        launcher.operations.register(key.clone(), || true).unwrap();
        let (started_send, started) = tokio::sync::oneshot::channel();
        let (cancelled_send, cancelled) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let (finished_send, finished) = tokio::sync::oneshot::channel();
        let tickets = launcher.tickets.clone();
        let receiver = key.scope.receiver.clone();
        let waiter = launcher
            .operations
            .spawn_operation(
                key.clone(),
                || true,
                move |session, cancel, _close_control| async move {
                    let reservation = tickets.reserve(generation, receiver)?;
                    let _ = started_send.send(());
                    cancel.cancelled().await;
                    let _ = cancelled_send.send(());
                    released.await.map_err(|_| HostError::Core)?;
                    session.close().await.map_err(core_error)?;
                    let _ = finished_send.send(());
                    Ok(reservation)
                },
            )
            .unwrap();
        started.await.unwrap();
        drop(waiter);
        cancelled.await.unwrap();
        assert_eq!(launcher.operations.active_len(), 1);
        assert_eq!(launcher.tickets.snapshot().unwrap().0, 1);
        {
            let state = launcher.operations.state.lock().unwrap();
            let record = state.active.get(&key).unwrap();
            assert!(record.session.is_some());
            assert!(
                matches!(&record.phase, OperationPhase::Running { cancel, .. } if cancel.is_cancelled())
            );
        }
        for id in 2..=crate::transport::MAX_HOST_INFLIGHT as u64 {
            launcher
                .operations
                .register(
                    operation_key(
                        &namespace,
                        generation,
                        "native_task_fixture",
                        id,
                        UiOperationKind::Invoke,
                        None,
                    ),
                    || true,
                )
                .unwrap();
        }
        assert!(matches!(
            launcher.operations.register(
                operation_key(
                    &namespace,
                    generation,
                    "native_task_fixture",
                    5,
                    UiOperationKind::Invoke,
                    None
                ),
                || true
            ),
            Err(HostError::RegistrationFull)
        ));
        release.send(()).unwrap();
        finished.await.unwrap();
        assert_eq!(
            launcher.operations.active_len(),
            crate::transport::MAX_HOST_INFLIGHT - 1
        );
        assert_eq!(launcher.tickets.snapshot().unwrap(), (0, 0));
        launcher.stop(caller()).await.unwrap();
    }

    #[tokio::test]
    async fn successful_response_delivery_keeps_transferred_stream_token_active() {
        let cancel = CancellationToken::new();
        let (send, response) = tokio::sync::oneshot::channel();
        let waiter = OperationWaiter {
            cancel: cancel.clone(),
            close_control: None,
            cancel_on_drop: true,
            response,
        };
        send.send(Ok(())).unwrap();
        waiter.wait().await.unwrap();
        assert!(!cancel.is_cancelled());
    }

    #[tokio::test]
    async fn actual_core_adapter_has_no_ambient_ui_session_or_origin_fallback() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::open(
            CoreConfig::for_test_data_root(root.path().canonicalize().unwrap()),
            Arc::new(ClosedHost),
        )
        .unwrap();
        let launcher = LauncherCore::from_core(core);
        let namespace = launcher.tickets.namespace().to_owned();
        let valid = r#"{"id":1,"shape":"owner.pack.port@1.0","op":"read","args":{}}"#;
        assert!(matches!(
            launcher
                .invoke(
                    HostCaller {
                        label: "core-host",
                        url: "http://127.0.0.1:8765/"
                    },
                    &namespace,
                    1,
                    "forged_ui",
                    1,
                    valid
                )
                .await,
            Err(HostError::Caller)
        ));
        assert!(matches!(
            launcher
                .invoke(
                    HostCaller {
                        label: "core-host",
                        url: "tauri://localhost/"
                    },
                    &namespace,
                    1,
                    "forged_ui",
                    1,
                    valid
                )
                .await,
            Err(HostError::Cancelled)
        ));
        assert!(matches!(
            launcher
                .start(
                    HostCaller {
                        label: "core-host",
                        url: "tauri://localhost/"
                    },
                    "../profile"
                )
                .await,
            Err(HostError::Invalid)
        ));
        assert!(
            launcher
                .start(
                    HostCaller {
                        label: "core-host",
                        url: "tauri://localhost/"
                    },
                    "missing-profile"
                )
                .await
                .is_err()
        );
        launcher
            .stop(HostCaller {
                label: "core-host",
                url: "tauri://localhost/",
            })
            .await
            .unwrap();
        assert!(matches!(
            launcher
                .stream_pull(
                    HostCaller {
                        label: "core-host",
                        url: "tauri://localhost/"
                    },
                    UiRoute {
                        namespace: &namespace,
                        generation: 1,
                        receiver: "forged_ui",
                    },
                    1,
                    1,
                    32
                )
                .await,
            Err(HostError::Cancelled)
        ));
    }

    #[test]
    fn registered_pull_cancel_before_claim_creates_no_ack_ticket_or_core_effect() {
        let tickets = crate::transport::TransportTickets::default();
        let registry = OperationRegistry::default();
        let key = operation_key(
            tickets.namespace(),
            12,
            "frame_pending",
            17,
            UiOperationKind::StreamPull,
            Some(99),
        );
        registry.register(key.clone(), || true).unwrap();
        registry.cancel(&key, || true).unwrap();
        assert!(matches!(
            registry.claim(&key, || true),
            Err(HostError::Cancelled)
        ));
        assert_eq!(registry.active_len(), 0);
        assert_eq!(tickets.snapshot().unwrap(), (0, 0));
    }

    #[test]
    fn registration_is_idempotent_bounded_global_and_never_replays_a_claim() {
        let registry = OperationRegistry::default();
        let namespace = format!("sha256:{}", "a".repeat(64));
        let first = operation_key(&namespace, 1, "frame_one", 1, UiOperationKind::Invoke, None);
        let ack = registry.register(first.clone(), || true).unwrap();
        assert_eq!(registry.register(first.clone(), || true).unwrap(), ack);
        assert_eq!(registry.active_len(), 1);
        let cancel = registry.claim(&first, || true).unwrap();
        assert!(matches!(
            registry.claim(&first, || true),
            Err(HostError::Duplicate)
        ));

        for index in 2..=4 {
            let key = operation_key(
                &namespace,
                1,
                &format!("frame_{index}"),
                1,
                UiOperationKind::Invoke,
                None,
            );
            registry.register(key, || true).unwrap();
        }
        let full = operation_key(
            &namespace,
            1,
            "frame_five",
            1,
            UiOperationKind::Invoke,
            None,
        );
        assert!(matches!(
            registry.register(full.clone(), || true),
            Err(HostError::RegistrationFull)
        ));
        assert!(matches!(
            registry.register(full, || true),
            Err(HostError::Duplicate)
        ));
        assert_eq!(registry.active_len(), crate::transport::MAX_HOST_INFLIGHT);

        registry.cancel(&first, || true).unwrap();
        assert!(cancel.is_cancelled());
        assert!(registry.retire(&first).unwrap());
        registry.cancel(&first, || true).unwrap(); // exact late cancel is a no-op
        assert!(matches!(
            registry.register(first, || true),
            Err(HostError::Duplicate)
        ));
    }

    #[test]
    fn lost_registrations_expire_before_admission_but_cancelled_running_keeps_its_slot() {
        let registry = OperationRegistry::default();
        let namespace = format!("sha256:{}", "a".repeat(64));
        let running = operation_key(&namespace, 1, "frame_one", 1, UiOperationKind::Invoke, None);
        registry.register(running.clone(), || true).unwrap();
        let cancel = registry.claim(&running, || true).unwrap();
        registry.cancel(&running, || true).unwrap();

        let max = crate::transport::MAX_HOST_INFLIGHT as u64;
        let mut lost = Vec::new();
        for id in 2..=max {
            let key = operation_key(
                &namespace,
                1,
                "frame_one",
                id,
                UiOperationKind::Invoke,
                None,
            );
            registry.register(key.clone(), || true).unwrap();
            lost.push(key);
        }
        assert_eq!(registry.active_len(), max as usize);
        for key in &lost {
            expire_registration(&registry, key);
        }

        let first_new_id = max + 1;
        registry
            .register(
                operation_key(
                    &namespace,
                    1,
                    "frame_one",
                    first_new_id,
                    UiOperationKind::Invoke,
                    None,
                ),
                || true,
            )
            .unwrap();
        assert_eq!(registry.active_len(), 2);
        assert!(cancel.is_cancelled());
        assert!(matches!(
            &registry
                .state
                .lock()
                .unwrap()
                .active
                .get(&running)
                .unwrap()
                .phase,
            OperationPhase::Running {
                cancel_requested: true,
                ..
            }
        ));
        for key in lost {
            assert!(matches!(
                registry.register(key.clone(), || true),
                Err(HostError::Duplicate)
            ));
            assert!(matches!(
                registry.claim(&key, || true),
                Err(HostError::Duplicate)
            ));
        }

        for id in first_new_id + 1..first_new_id + max - 1 {
            registry
                .register(
                    operation_key(
                        &namespace,
                        1,
                        "frame_one",
                        id,
                        UiOperationKind::Invoke,
                        None,
                    ),
                    || true,
                )
                .unwrap();
        }
        assert_eq!(registry.active_len(), max as usize);
        assert!(matches!(
            registry.register(
                operation_key(
                    &namespace,
                    1,
                    "frame_one",
                    first_new_id + max - 1,
                    UiOperationKind::Invoke,
                    None,
                ),
                || true,
            ),
            Err(HostError::RegistrationFull)
        ));
        assert!(registry.retire(&running).unwrap());
        assert_eq!(registry.active_len(), max as usize - 1);
    }

    #[test]
    fn repeated_ack_does_not_renew_expiry_and_expired_dispatch_never_starts_work() {
        let registry = Arc::new(OperationRegistry::default());
        let namespace = format!("sha256:{}", "b".repeat(64));
        let key = operation_key(&namespace, 1, "frame_one", 1, UiOperationKind::Invoke, None);
        let ack = registry.register(key.clone(), || true).unwrap();
        let expires_at = match &registry
            .state
            .lock()
            .unwrap()
            .active
            .get(&key)
            .unwrap()
            .phase
        {
            OperationPhase::Registered { expires_at, .. } => *expires_at,
            _ => unreachable!(),
        };
        assert_eq!(registry.register(key.clone(), || true).unwrap(), ack);
        assert!(matches!(
            &registry.state.lock().unwrap().active.get(&key).unwrap().phase,
            OperationPhase::Registered { expires_at: actual, .. } if *actual == expires_at
        ));
        expire_registration(&registry, &key);

        let started = AtomicU64::new(0);
        let result = registry.spawn_operation(
            key.clone(),
            || true,
            |_, _, _| {
                started.fetch_add(1, Ordering::SeqCst);
                async { Ok::<(), HostError>(()) }
            },
        );
        assert!(matches!(result, Err(HostError::Duplicate)));
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(registry.active_len(), 0);
        assert!(matches!(
            registry.register(key, || true),
            Err(HostError::Duplicate)
        ));
        registry
            .register(
                operation_key(&namespace, 1, "frame_one", 2, UiOperationKind::Invoke, None),
                || true,
            )
            .unwrap();
    }

    #[test]
    fn cancel_sweeps_expired_unclaimed_records_and_keeps_replay_tombstones() {
        let registry = OperationRegistry::default();
        let namespace = format!("sha256:{}", "c".repeat(64));
        let lost = operation_key(&namespace, 1, "frame_one", 1, UiOperationKind::Invoke, None);
        let running = operation_key(&namespace, 1, "frame_two", 1, UiOperationKind::Invoke, None);
        registry.register(lost.clone(), || true).unwrap();
        registry.register(running.clone(), || true).unwrap();
        let cancel = registry.claim(&running, || true).unwrap();
        expire_registration(&registry, &lost);

        registry.cancel(&lost, || true).unwrap();
        assert_eq!(registry.active_len(), 1);
        assert_eq!(
            registry.state.lock().unwrap().highwater.get(&lost.scope),
            Some(&lost.id)
        );
        assert!(matches!(
            registry.claim(&lost, || true),
            Err(HostError::Duplicate)
        ));
        assert!(!cancel.is_cancelled());
        registry.cancel(&running, || true).unwrap();
        assert!(cancel.is_cancelled());
        assert_eq!(registry.active_len(), 1);
    }

    #[test]
    fn foreign_namespace_generation_receiver_and_kind_cannot_cancel_an_active_record() {
        let registry = OperationRegistry::default();
        let namespace_a = format!("sha256:{}", "a".repeat(64));
        let namespace_b = format!("sha256:{}", "b".repeat(64));
        let key = operation_key(
            &namespace_a,
            7,
            "frame_alpha",
            11,
            UiOperationKind::StreamPull,
            Some(4),
        );
        registry.register(key.clone(), || true).unwrap();
        let cancel = registry.claim(&key, || true).unwrap();
        for foreign in [
            operation_key(
                &namespace_b,
                7,
                "frame_alpha",
                11,
                UiOperationKind::StreamPull,
                Some(4),
            ),
            operation_key(
                &namespace_a,
                8,
                "frame_alpha",
                11,
                UiOperationKind::StreamPull,
                Some(4),
            ),
            operation_key(
                &namespace_a,
                7,
                "frame_beta",
                11,
                UiOperationKind::StreamPull,
                Some(4),
            ),
            operation_key(
                &namespace_a,
                7,
                "frame_alpha",
                11,
                UiOperationKind::StreamPull,
                Some(5),
            ),
            operation_key(
                &namespace_a,
                7,
                "frame_alpha",
                11,
                UiOperationKind::StreamCancel,
                Some(4),
            ),
        ] {
            assert!(registry.cancel(&foreign, || true).is_err());
            assert!(!cancel.is_cancelled());
        }
        registry.cancel(&key, || true).unwrap();
        assert!(cancel.is_cancelled());
        assert!(registry.retire(&key).unwrap());
    }

    #[test]
    fn detach_and_generation_retirement_cancel_running_but_keep_its_custody() {
        let registry = OperationRegistry::default();
        let namespace = format!("sha256:{}", "c".repeat(64));
        let unclaimed = operation_key(
            &namespace,
            3,
            "frame_alpha",
            1,
            UiOperationKind::Invoke,
            None,
        );
        let running = operation_key(
            &namespace,
            3,
            "frame_alpha",
            2,
            UiOperationKind::Invoke,
            None,
        );
        registry.register(unclaimed.clone(), || true).unwrap();
        registry.register(running.clone(), || true).unwrap();
        let cancel = registry.claim(&running, || true).unwrap();
        let scope = running.scope.clone();
        registry.retire_receiver(&scope).unwrap();
        assert!(cancel.is_cancelled());
        assert!(matches!(
            registry.cancel(&running, || true),
            Err(HostError::Cancelled)
        ));
        assert_eq!(registry.active_len(), 1);
        assert!(matches!(
            registry.claim(&unclaimed, || true),
            Err(HostError::Cancelled)
        ));
        assert!(registry.retire(&running).unwrap());
        assert_eq!(registry.active_len(), 0);

        let old_running = operation_key(
            &namespace,
            4,
            "frame_beta",
            1,
            UiOperationKind::Invoke,
            None,
        );
        registry.register(old_running.clone(), || true).unwrap();
        let old_cancel = registry.claim(&old_running, || true).unwrap();
        registry
            .retire_generation(&namespace, 4, || Ok(()))
            .unwrap();
        assert!(old_cancel.is_cancelled());
        assert!(matches!(
            registry.cancel(&old_running, || false),
            Err(HostError::Cancelled)
        ));
        assert_eq!(registry.active_len(), 1);
        assert!(registry.retire(&old_running).unwrap());
    }

    #[test]
    fn lifecycle_retirement_races_start_publication_without_leaving_a_live_generation() {
        let registry = Arc::new(OperationRegistry::default());
        let lifecycle = Arc::new(AtomicU64::new(1));
        let active_generation = Arc::new(AtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let publish_registry = registry.clone();
        let publish_lifecycle = lifecycle.clone();
        let publish_generation = active_generation.clone();
        let publish_barrier = barrier.clone();
        let publish = std::thread::spawn(move || {
            publish_barrier.wait();
            publish_registry.commit_if(
                || publish_lifecycle.load(Ordering::SeqCst) == 1,
                || publish_generation.store(4, Ordering::SeqCst),
            )
        });

        let retire_registry = registry.clone();
        let retire_lifecycle = lifecycle.clone();
        let retire_generation = active_generation.clone();
        let retire_barrier = barrier.clone();
        let retire = std::thread::spawn(move || {
            retire_barrier.wait();
            retire_registry.retire_active_generation(
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                || retire_generation.load(Ordering::SeqCst),
                |generation| {
                    retire_lifecycle.fetch_add(1, Ordering::SeqCst);
                    if retire_generation.load(Ordering::SeqCst) == generation {
                        retire_generation.store(0, Ordering::SeqCst);
                    }
                    Ok(())
                },
            )
        });

        let publish_result = publish.join().unwrap();
        let retired_generation = retire.join().unwrap().unwrap();
        assert!(publish_result.is_ok() || matches!(publish_result, Err(HostError::Cancelled)));
        assert!(retired_generation == 0 || retired_generation == 4);
        assert_eq!(lifecycle.load(Ordering::SeqCst), 2);
        assert_eq!(active_generation.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_claim_race_never_loses_the_registered_cancellation() {
        let registry = Arc::new(OperationRegistry::default());
        let namespace = format!("sha256:{}", "a".repeat(64));
        for id in 1..=32 {
            let key = operation_key(
                &namespace,
                9,
                "frame_race",
                id,
                UiOperationKind::Invoke,
                None,
            );
            registry.register(key.clone(), || true).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let claim_registry = registry.clone();
            let claim_key = key.clone();
            let claim_barrier = barrier.clone();
            let claim = std::thread::spawn(move || {
                claim_barrier.wait();
                claim_registry.claim(&claim_key, || true)
            });
            barrier.wait();
            registry.cancel(&key, || true).unwrap();
            match claim.join().unwrap() {
                Ok(token) => {
                    assert!(token.is_cancelled());
                    assert!(registry.retire(&key).unwrap());
                }
                Err(HostError::Cancelled) => assert_eq!(registry.active_len(), 0),
                other => panic!("unexpected claim result: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn explicit_root_constructor_starts_sessions_only_in_the_private_root() {
        let directory = tempfile::tempdir().unwrap();
        let launcher = LauncherCore::open_with_config_and_tickets(
            Arc::new(ClosedHost),
            CoreConfig::for_test_data_root(directory.path().canonicalize().unwrap()),
            TransportTickets::default(),
        )
        .unwrap();
        let profile = tobkiri_core::profile::parse_profile(
            br#"{
                "format":"tobkiri.profile/1", "id":"prof_explicit_root",
                "name":"Explicit root fixture", "packs":[], "publishers":{},
                "ceiling":{
                    "wasm":{"fuel_per_call":100000,"memory_mib":8,"wall_ms":1000},
                    "loops":{"max_iterations":8,"max_wall_ms":1000,"max_cost_units":100}
                },
                "pack_limits":{}, "bindings":{}, "overlay_order":[], "user_overlays":[],
                "startup":{"inputs":[],"ui":null}
            }"#,
        )
        .unwrap();
        let id = profile.id.clone();
        launcher.core.save_profile(profile, None).await.unwrap();
        launcher.start(caller(), id.as_str()).await.unwrap();
        assert!(launcher.current_generation().is_some());
        launcher.stop(caller()).await.unwrap();
        assert!(launcher.current_generation().is_none());
    }
}

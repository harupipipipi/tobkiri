//! Inactive native Setup Store mechanism; no Profile, Pack or host IO authority.
use crate::WasmEngine;
use crate::aggregate_limits::{AggregateLimits, PhysicalCapacity};
use crate::engine::STORE_STRUCTURE_CONTROL_BYTES;
use crate::execution_epoch::check_epoch;
use crate::instance_capacity::WASM_STACK_BYTES;
use anyhow::{Result, bail, ensure};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
use tobkiri_gate::{
    CapacityKind, ControlKind, ControlReservation, CoreCancellation, GateError,
    NATIVE_SETUP_MEMORY_BYTES, NativeSetupInvocation, NativeSetupReservation,
};
use wasmtime::Store;

const FUEL: u64 = 2_000_000_000;
const TABLE_ELEMENTS: usize = 65_536;
const PHYSICAL_METADATA_BYTES: u64 = 1024;

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "native_sync_reentry_ci.rs"]
mod sync_reentry_ci;
#[cfg(test)]
#[path = "native_setup_store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "native_epoch_observation.rs"]
pub(crate) mod epoch_observation;

#[path = "native_setup_entry.rs"]
mod entry;
#[path = "native_fixed_import.rs"]
mod imports;
#[path = "native_legacy_registry.rs"]
mod legacy_registry;
#[path = "native_read_only_port.rs"]
mod read_only_port;
pub use entry::{
    NativeDataBinding, NativeDataEntry, NativeDataError, NativeDataErrorContract, NativeDataExport,
    NativeDataObservation, NativeDataProgram, NativeDataResultContract, NativeDataResultEntry,
    NativeDataSuccessType, NativeDataValue,
};
pub use imports::{
    NativeImportBinding, NativeImportContext, NativeImportInput, NativeImportOperation,
    NativeImportState,
};
pub use legacy_registry::{
    LegacyProviderRegistryRead, LegacyRegistryError, LegacyRegistryRead,
    verify_legacy_conversation_append_declaration,
    verify_legacy_conversation_confirmation_declaration,
    verify_legacy_conversation_linked_context_declaration,
    verify_legacy_conversation_list_declaration,
    verify_legacy_conversation_list_presentation_declaration,
    verify_legacy_conversation_read_declaration, verify_legacy_conversation_receipt_declaration,
    verify_legacy_conversation_title_update_declaration, verify_legacy_model_resolve_declaration,
    verify_legacy_model_save_declaration, verify_legacy_provider_health_declaration,
    verify_legacy_provider_model_access_declaration,
    verify_legacy_provider_model_access_effect_declaration,
    verify_legacy_provider_model_access_publication_declaration,
    verify_legacy_provider_public_prepare_declaration, verify_legacy_provider_snapshot_declaration,
    verify_legacy_remote_provider_publication_declaration,
};
pub use read_only_port::NativeReadOnlyPort;

struct NativePhysical {
    reservation: NativeSetupReservation,
    charged: Mutex<u64>,
}
impl NativePhysical {
    fn change(&self, bytes: u64, grow: bool) -> Result<u64, GateError> {
        // Reject inherited native accounts BEFORE this object's mutex.
        self.reservation.allocated_bytes()?;
        let mut charged = self.charged.lock().map_err(|_| GateError::Unavailable)?;
        let next = if grow {
            charged.checked_add(bytes)
        } else {
            charged.checked_sub(bytes)
        }
        .ok_or(GateError::Unavailable)?;
        self.reservation.resize(next)?;
        *charged = next;
        Ok(bytes)
    }
}
impl PhysicalCapacity for NativePhysical {
    fn memory_growth(&self, current: usize, desired: usize) -> Result<u64, GateError> {
        let bytes = desired
            .checked_sub(current)
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| GateError::Limit("native Setup memory growth overflow".into()))?;
        self.change(bytes, true)
    }
    fn table_growth(&self, current: usize, desired: usize) -> Result<u64, GateError> {
        let bytes = desired
            .checked_sub(current)
            .and_then(|v| u64::try_from(v).ok())
            .and_then(|v| v.checked_mul(size_of::<usize>() as u64))
            .and_then(|v| v.checked_mul(2))
            .ok_or_else(|| GateError::Limit("native Setup table growth overflow".into()))?;
        self.change(bytes, true)
    }
    fn failed_growth(&self, bytes: u64) -> Result<(), GateError> {
        self.change(bytes, false).map(|_| ())
    }
}

struct PhysicalOwner {
    physical: Option<Arc<NativePhysical>>,
    control: Option<ControlReservation>,
}
impl PhysicalOwner {
    fn new(invocation: &NativeSetupInvocation) -> Result<Self> {
        // This also validates process/root before any local admission mutex.
        let reservation = invocation.reserve(CapacityKind::GuestLinear, WASM_STACK_BYTES)?;
        let control = invocation
            .control()
            .reserve(ControlKind::Frame, PHYSICAL_METADATA_BYTES)?;
        let physical = Arc::new(NativePhysical {
            reservation,
            charged: Mutex::new(WASM_STACK_BYTES),
        });
        Ok(Self {
            physical: Some(physical),
            control: Some(control),
        })
    }
    fn physical(&self) -> Arc<NativePhysical> {
        self.physical.as_ref().expect("live physical owner").clone()
    }
}
impl Drop for PhysicalOwner {
    fn drop(&mut self) {
        // The outer owner drops only AFTER Store/native allocation destruction.
        // No Weak handle to this private allocation is exposed.
        drop(self.physical.take());
        drop(self.control.take());
    }
}

struct NativeState<T: 'static> {
    data: T,
    invocation: NativeSetupInvocation,
    owners: crate::AllocationOwners,
    imports: Option<imports::TableRef<T>>,
    captured: Option<crate::NativeCapturedInputs>,
    capture_claimed: bool,
    io: Option<crate::NativeDataIo>,
    io_claimed: bool,
    component_claimed: bool,
    registry_profile: Option<tobkiri_canon::CoreBuffer>,
    registry_clock_remaining: Option<u8>,
    provider_prepare_reads: Option<legacy_registry::LiveObservations>,
    read_only_call: Option<read_only_port::ActiveCall>,
    #[cfg(test)]
    import_trace: Option<entry::import_trace::NativeImportTrace>,
    #[cfg(test)]
    import_trace_claimed: bool,
    #[cfg(test)]
    epoch_observation: Option<epoch_observation::EpochObservation>,
    #[cfg(test)]
    epoch_observation_claimed: bool,
    clock_observation: NativeDataObservation,
    limits: AggregateLimits,
    deadline: Instant,
    cancel: CoreCancellation,
    cancel_observed: Option<Instant>,
    retirement: tokio_util::sync::CancellationToken,
}

impl<T> NativeState<T> {
    fn claim_component(&mut self) -> Result<()> {
        ensure!(
            !self.component_claimed,
            "native Store component already claimed"
        );
        self.component_claimed = true;
        Ok(())
    }
}

/// Native-only prototype Store custody. It exposes no linker/import surface or
/// raw Store extraction. Codecs, sealed capture and the optional managed IO
/// share the original invocation's owners. The product UI runner still needs
/// connection; construction does not authorize an effect.
pub struct NativeSetupStore<T: 'static> {
    store: Option<Store<NativeState<T>>>,
    physical: Option<PhysicalOwner>,
    component_control: Option<ControlReservation>,
    // Keep the original bounded ticker alive until AFTER actual Store drop.
    _engine: WasmEngine,
}
impl WasmEngine {
    /// Create one bounded native UI Store without a fabricated CallCx/Profile.
    /// Fuel and the original invocation deadline are never renewed between calls.
    pub fn native_setup_store<T: Send + 'static>(
        &self,
        invocation: NativeSetupInvocation,
        data: T,
    ) -> Result<NativeSetupStore<T>> {
        self.native_setup_store_inner(invocation, data, None, None)
    }

    /// Keep a native preparation's cancellation lineage through this Store.
    /// The child is funded by the same actual invocation control; it conveys
    /// no permission and cannot cancel its parent or renew the original budget.
    pub fn native_setup_store_with_cancellation_parent<T: Send + 'static>(
        &self,
        invocation: NativeSetupInvocation,
        data: T,
        parent: &CoreCancellation,
    ) -> Result<NativeSetupStore<T>> {
        self.native_setup_store_inner(invocation, data, None, Some(parent))
    }

    /// Fix native-only signatures and factories BEFORE Store construction.
    /// The caller supplies a typed, deeply funded native binding context tied
    /// to this actual invocation. No frame/Scope creates authority or funding.
    /// IO is bound once; retain its handle for ordinary retire_and_wait cleanup.
    pub fn native_setup_store_with_imports<T: NativeImportState>(
        &self,
        invocation: NativeSetupInvocation,
        data: T,
        bindings: &'static [NativeImportBinding<T>],
    ) -> Result<NativeSetupStore<T>> {
        let table = imports::Table::new(&invocation, &data, bindings)?;
        let mut store = self.native_setup_store_inner(invocation, data, Some(table), None)?;
        store.bind_native_data_io()?;
        Ok(store)
    }

    /// Bind the same fixed native IO table with a preparation cancellation parent.
    pub fn native_setup_store_with_imports_and_cancellation_parent<T: NativeImportState>(
        &self,
        invocation: NativeSetupInvocation,
        data: T,
        bindings: &'static [NativeImportBinding<T>],
        parent: &CoreCancellation,
    ) -> Result<NativeSetupStore<T>> {
        let table = imports::Table::new(&invocation, &data, bindings)?;
        let mut store =
            self.native_setup_store_inner(invocation, data, Some(table), Some(parent))?;
        store.bind_native_data_io()?;
        Ok(store)
    }

    fn native_setup_store_inner<T: Send + 'static>(
        &self,
        invocation: NativeSetupInvocation,
        data: T,
        imports: Option<imports::TableRef<T>>,
        parent: Option<&CoreCancellation>,
    ) -> Result<NativeSetupStore<T>> {
        let deadline = invocation.deadline()?;
        if Instant::now() >= deadline {
            bail!("original native Setup deadline exceeded");
        }
        if !self.shares_control(invocation.control()) {
            bail!("native Setup engine uses another control account");
        }
        invocation.claim_store()?;
        let physical = PhysicalOwner::new(&invocation)?;
        let structure_control = invocation
            .control()
            .reserve(ControlKind::Frame, STORE_STRUCTURE_CONTROL_BYTES)?;
        let cancel = match parent {
            Some(parent) => parent.child_with_control(invocation.control())?,
            None => CoreCancellation::new_with_control(invocation.control())?,
        };
        if cancel.is_cancelled() {
            bail!("native Setup parent cancelled: {:?}", cancel.cause());
        }
        let retirement = tokio_util::sync::CancellationToken::new();
        let owners =
            crate::allocation::native_owners(&invocation, deadline, &cancel, &retirement, FUEL)?;
        let state = NativeState {
            data,
            invocation,
            owners,
            imports,
            captured: None,
            capture_claimed: false,
            io: None,
            io_claimed: false,
            component_claimed: false,
            registry_profile: None,
            registry_clock_remaining: None,
            provider_prepare_reads: None,
            read_only_call: None,
            #[cfg(test)]
            import_trace: None,
            #[cfg(test)]
            import_trace_claimed: false,
            #[cfg(test)]
            epoch_observation: None,
            #[cfg(test)]
            epoch_observation_claimed: false,
            clock_observation: NativeDataObservation::default(),
            limits: AggregateLimits {
                memory_cap: usize::try_from(NATIVE_SETUP_MEMORY_BYTES)?,
                table_cap: TABLE_ELEMENTS,
                memory_used: 0,
                table_used: 0,
                last_memory_growth: 0,
                last_table_growth: 0,
                physical: Some(physical.physical()),
                last_physical_memory: 0,
                last_physical_table: 0,
            },
            deadline,
            cancel,
            cancel_observed: None,
            retirement,
        };
        let mut store = if self.engine().is_pulley() {
            let owner = state.owners.component().clone();
            Store::try_new_with_host_allocation_budget(self.engine(), state, owner)?
        } else {
            Store::try_new(self.engine(), state)?
        };
        let retained = physical.physical();
        store.limiter(move |state| {
            // Pinned Wasmtime drops this closure AFTER native StoreOpaque.
            let _ = (&structure_control, &retained);
            &mut state.limits
        });
        store.set_fuel(FUEL)?;
        store.fuel_async_yield_interval(Some(10_000))?;
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|mut store| {
            #[cfg(test)]
            if store.data().epoch_observation.is_some() {
                let fuel = store.get_fuel().ok();
                let state = store.data();
                if let Some(observation) = &state.epoch_observation {
                    observation.record(fuel, state.deadline);
                }
            }
            // Keep the original lifetime decision AFTER observation, so its
            // elapsed host time also counts against the absolute deadline.
            let state = store.data_mut();
            check_epoch(
                state.deadline,
                &state.cancel,
                Some(&state.retirement),
                &mut state.cancel_observed,
            )
        });
        Ok(NativeSetupStore {
            store: Some(store),
            physical: Some(physical),
            component_control: None,
            _engine: self.clone(),
        })
    }
}
impl<T: 'static> NativeSetupStore<T> {
    /// Bind one funded numerical test observer to this actual Store. Rebinding
    /// cannot replace its retained record or restart the observation interval.
    #[cfg(test)]
    pub(crate) fn enable_epoch_observation(
        &mut self,
    ) -> Result<epoch_observation::EpochObservation> {
        let state = self.store.as_mut().expect("live native Store").data_mut();
        if state.epoch_observation_claimed {
            bail!("test epoch observation binding already claimed");
        }
        state.epoch_observation_claimed = true;
        let observation =
            epoch_observation::EpochObservation::new(state.invocation.control(), state.deadline)?;
        state.epoch_observation = Some(observation.clone());
        Ok(observation)
    }
    fn import_contract(&self) -> Option<&dyn imports::Contract> {
        self.store
            .as_ref()?
            .data()
            .imports
            .as_ref()
            .map(|table| table as &dyn imports::Contract)
    }
    fn diagnostic_trace_bound(&self) -> bool {
        #[cfg(test)]
        {
            self.store
                .as_ref()
                .is_some_and(|store| store.data().import_trace.is_some())
        }
        #[cfg(not(test))]
        {
            false
        }
    }
    #[cfg(test)]
    fn enable_import_trace(&mut self) -> Result<entry::import_trace::NativeImportTrace> {
        let state = self.store.as_mut().expect("live native Store").data_mut();
        if state.import_trace_claimed {
            bail!("test diagnostic binding already claimed");
        }
        state.import_trace_claimed = true;
        let trace = entry::import_trace::NativeImportTrace::new(
            state.invocation.clone(),
            state.owners.clone(),
        )?;
        state.import_trace = Some(trace.clone());
        Ok(trace)
    }
    /// Seal one fixed ordinal inventory before entry execution. Failure also
    /// consumes this binding attempt; neither files nor funding can be replaced.
    pub fn seal_captured_inputs(
        &mut self,
        files: &[crate::NativeCapturedFile<'_>],
    ) -> Result<crate::NativeCapturedInputs> {
        let state = self.store.as_mut().expect("live native Store").data_mut();
        if state.capture_claimed {
            bail!("native capture inventory already claimed");
        }
        state.capture_claimed = true;
        let capture = crate::NativeCapturedInputs::seal(&state.invocation, &state.owners, files)?;
        if let Some(io) = &state.io {
            io.bind_captured_inputs(capture.clone())?;
        }
        state.captured = Some(capture.clone());
        Ok(capture)
    }
    pub fn captured_inputs(&self) -> Option<&crate::NativeCapturedInputs> {
        self.store
            .as_ref()
            .expect("live native Store")
            .data()
            .captured
            .as_ref()
    }

    /// Bind the existing funded execution kernel to this actual invocation.
    /// NativeKit retains the returned handle independently, and drives
    /// `retire_and_wait` from Core cleanup after retiring/dropping the Store.
    /// Capture paths remain trusted native Rust inputs; guest reads can use
    /// only the immutable same-invocation inventory sealed above.
    pub fn bind_native_data_io(&mut self) -> Result<crate::NativeDataIo> {
        let state = self.store.as_mut().expect("live native Store").data_mut();
        if state.io_claimed {
            bail!("native DATA IO binding already claimed");
        }
        state.io_claimed = true;
        let io = crate::NativeDataIo::new(
            state.invocation.clone(),
            state.owners.clone(),
            state.cancel.clone(),
            state.retirement.clone(),
        )?;
        if let Some(capture) = &state.captured {
            io.bind_captured_inputs(capture.clone())?;
        }
        state.io = Some(io.clone());
        Ok(io)
    }

    /// Borrow the already-bound native IO custody without exposing raw Store
    /// or descriptors. Clones retain the same original single admission slot.
    pub fn native_data_io(&self) -> Option<&crate::NativeDataIo> {
        self.store
            .as_ref()
            .expect("live native Store")
            .data()
            .io
            .as_ref()
    }
    /// Freeze native-selected source DATA using the original account, deadline
    /// and host-work budget. Call this synchronous IO primitive on a funded
    /// managed worker; cancellation does not complete an in-flight OS operation.
    pub fn capture_file_snapshot(
        &self,
        root: &tobkiri_store::NativeSetupOwnerLease,
        source: tobkiri_store::NativeSnapshotSource<'_>,
    ) -> Result<tobkiri_store::NativeFileSnapshot> {
        let state = self.store.as_ref().expect("live native Store").data();
        let mut check_work = |work| {
            state
                .owners
                .graph()
                .reserve(tobkiri_canon::AllocationRequest {
                    kind: tobkiri_canon::AllocationKind::Temporary,
                    bytes: 0,
                    elements: 0,
                    depth: 0,
                    work,
                })
                .map_err(|error| match error {
                    tobkiri_canon::AllocationError::Limit => {
                        GateError::Limit("native capture host work exceeded".into())
                    }
                    _ => GateError::Unavailable,
                })
        };
        Ok(root.capture_file_snapshot(&state.invocation, source, &state.cancel, &mut check_work)?)
    }

    /// Borrow the single original codec owner; clones share its work/capacity.
    pub fn allocation_owners(&self) -> &crate::AllocationOwners {
        &self
            .store
            .as_ref()
            .expect("live native Store")
            .data()
            .owners
    }
    pub fn data(&self) -> &T {
        &self.store.as_ref().expect("live native Store").data().data
    }
    pub fn original_deadline(&self) -> Instant {
        self.store
            .as_ref()
            .expect("live native Store")
            .data()
            .deadline
    }
    pub fn fuel_remaining(&self) -> Result<u64> {
        Ok(self.store.as_ref().expect("live native Store").get_fuel()?)
    }
    pub fn cancellation(&self) -> &CoreCancellation {
        &self
            .store
            .as_ref()
            .expect("live native Store")
            .data()
            .cancel
    }
    /// Begin immediate retirement; physical capacity remains until actual drop.
    pub fn retire(&self) {
        let state = self.store.as_ref().expect("live native Store").data();
        if let Some(io) = &state.io {
            io.retire();
        }
        state.retirement.cancel();
        state.cancel.cancel();
    }
}
impl<T: 'static> Drop for NativeSetupStore<T> {
    fn drop(&mut self) {
        self.retire();
        drop(self.store.take());
        drop(self.component_control.take());
        drop(self.physical.take());
        let _ = crate::allocation::reap_custody();
    }
}

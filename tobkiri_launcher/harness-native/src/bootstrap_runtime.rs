//! The actual native-only component runner and original source metadata seam.
//!
//! Only initialization, the original first Profile-id method and reviewed DATA
//! description and fixed denied factory are exposed, with the two opaque root getters
//! only when composition explicitly admits their fixed module operation.
//! Initialization permits bounded failure observations, never filesystem IO.
use crate::bootstrap_metadata::{
    self, BootstrapInputOwner, BootstrapModule, BootstrapModuleIndex, Scope, SetupCatalog,
};
use crate::init_trace::{InitTrace, InitializationRejection, checkpoint_sequence};
use anyhow::{Context, Result, bail};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU8, AtomicU64, Ordering},
};
use tobkiri_canon::{AllocationBudget, ControlHandle, CoreBuffer, CoreValue, MAX_BYTES};
use tobkiri_gate::{
    CapacityKind, ControlKind, ControlReservation, CoreCancellation, NativeSetupInvocation,
    NativeSetupReservation,
};
use tobkiri_wasm::{
    NativeDataBinding, NativeDataError, NativeDataErrorContract, NativeDataExport, NativeDataIo,
    NativeDataIoError, NativeDataProgram, NativeDataResultContract, NativeDataSuccessType,
    NativeDataValue, NativeImportBinding, NativeImportContext, NativeImportInput,
    NativeImportOperation, NativeImportState, WasmEngine,
};
use wasmtime::component::Component;

const CONSTRUCTING: u8 = 0;
const INITIALIZING: u8 = 1;
const READY: u8 = 2;
const HOST_ROOT: u8 = 3;
const BUNDLE_ROOT: u8 = 4;
const CLOSED: u8 = 5;
const REVIEW: u8 = 6;
const DENIED: u8 = 7;
const IDENTITY: u8 = 8;
const REVIEW_HOST_ROOT: u8 = 9;
const REVIEW_BUNDLE_ROOT: u8 = 10;
const CATALOG_LOAD: u8 = 11;
const CATALOG_PARSE: u8 = 12;
const RESOLVER_SOURCE_LOOKUP: u8 = 13;
const RESOLVER_STATIC_EDGES: u8 = 14;
const RESOLVER_DYNAMIC_EDGES: u8 = 15;
const RESOLVER_VERIFIED_ARTIFACTS: u8 = 16;
const RESOLVE_PROFILE: u8 = 17;
const BOOTSTRAP_PREDECESSOR_SOURCE: u8 = 18;
const BOOTSTRAP_INACTIVE_SOURCE: u8 = 19;
const BOOTSTRAP_CONFIRMATION: u8 = 20;
const BOOTSTRAP_PREVIEW: u8 = 21;
const BOOTSTRAP_LISTING: u8 = 22;
const BOOTSTRAP_INACTIVE_EQUALITY: u8 = 23;
const BOOTSTRAP_ACTIVATION_PREFLIGHT: u8 = 24;
const BOOTSTRAP_ACTIVATION_MATCH: u8 = 25;
const BOOTSTRAP_TEMPLATE_LOOKUP: u8 = 26;
const BOOTSTRAP_RECOVERY_CATALOG: u8 = 27;
const BOOTSTRAP_ADMITTED_CLOSURE_STEP: u8 = 28;
const BOOTSTRAP_RECOVERY_FINISHED: u8 = 29;
const RESOLVE_LEGACY_PROFILE: u8 = 30;
const BOOTSTRAP_PUBLICATION_HOST_START: u8 = 31;
const BOOTSTRAP_PUBLICATION_REREAD: u8 = 32;
const BOOTSTRAP_PUBLICATION_SOURCE: u8 = 33;
const BOOTSTRAP_REGISTERED_CATALOG: u8 = 34;
const BOOTSTRAP_REGISTERED_PACKS: u8 = 35;
const CATALOG_LOAD_SLOT: usize = 7;
const RESOLVE_PROFILE_SLOT: usize = 8;
const BOOTSTRAP_CONFIRMATION_SLOT: usize = 9;
const BOOTSTRAP_PREVIEW_SLOT: usize = 10;
const BOOTSTRAP_LISTING_SLOT: usize = 11;
const BOOTSTRAP_ACTIVATION_DECISION_SLOT: usize = 12;
const SOURCE_UNUSED: u8 = 0;
const SOURCE_ENTERED: u8 = 1;
const SOURCE_COMPLETED: u8 = 2;
const INTERFACE: &str = "tobkiri-native:harness/bindings@1.0.0";
const RUNTIME: &str = "tobkiri-ui:harness-native/runtime@1.0.0";
const TRANSPORT: &str = "tobkiri-ui:harness-native/transport@1.0.0";

#[path = "bootstrap_activation_decision.rs"]
mod activation_decision;
#[path = "bootstrap_denied.rs"]
mod denied;
pub use activation_decision::{BootstrapActivationCandidate, BootstrapActivationDecision};
pub use denied::{
    BootstrapDenied, BootstrapDeniedFailure, BootstrapDeniedRaise, BootstrapDeniedStage,
};
#[path = "bootstrap_identity_observation.rs"]
mod identity_observation;
pub use identity_observation::{
    BootstrapBuiltinKind, BootstrapGetterError, BootstrapIdentityFailure, BootstrapIdentityOutcome,
    BootstrapIdentityStage, BootstrapIdentityValue, BootstrapRecoveryCatch,
};
#[path = "bootstrap_catalog.rs"]
mod catalog;
#[path = "bootstrap_listing.rs"]
mod listing;
pub(crate) use resolver_edges::ResolvedProfileIdentity;
#[path = "bootstrap_predecessor.rs"]
mod predecessor;
#[path = "bootstrap_resolver_edges.rs"]
mod resolver_edges;
#[path = "bootstrap_review_continuation.rs"]
mod review_continuation;
#[cfg(all(
    test,
    feature = "catalog-diagnostics-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_schema_diagnostic_ci.rs"]
mod schema_diagnostic_ci;

/// Preserve both the original execution failure and failed physical cleanup.
/// This is native diagnostic data, never a replacement guest/domain outcome.
#[derive(Debug)]
pub struct BootstrapCleanupFailure {
    pub original: anyhow::Error,
    pub cleanup: anyhow::Error,
}
impl std::fmt::Display for BootstrapCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("native execution failed and physical cleanup was not confirmed")
    }
}
impl std::error::Error for BootstrapCleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.original.as_ref())
    }
}

/// The original domain DATA remains DATA when physical cleanup also fails.
/// Neither this envelope nor a domain spelling grants any native operation.
#[derive(Debug)]
pub struct BootstrapDomainCleanupFailure {
    pub domain: NativeDataError,
    pub cleanup: anyhow::Error,
}
impl std::fmt::Display for BootstrapDomainCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("native domain refusal was followed by unverified physical cleanup")
    }
}
impl std::error::Error for BootstrapDomainCleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cleanup.as_ref())
    }
}

fn initialization_domain_after_cleanup(
    domain: NativeDataError,
    cleanup: Result<()>,
) -> Result<NativeDataError> {
    match cleanup {
        Ok(()) => Ok(domain),
        Err(cleanup) => Err(BootstrapDomainCleanupFailure { domain, cleanup }.into()),
    }
}

/// Copy-only CI metadata from the already sampled real call. It is neither
/// a Store/source handle nor an IO Join/journal-close receipt.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[derive(Clone, Copy)]
pub(crate) struct CiRetiredCall {
    pub(crate) fuel_remaining: Option<u64>,
    pub(crate) post_return: bool,
    pub(crate) store_retired: bool,
    pub(crate) deadline_exceeded: bool,
    pub(crate) phase_at_retire_failure: &'static str,
}
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
impl CiRetiredCall {
    fn capture(phase: u8, observation: tobkiri_wasm::NativeDataObservation) -> Self {
        Self {
            fuel_remaining: observation.fuel_remaining,
            post_return: observation.post_return,
            store_retired: observation.store_retired,
            deadline_exceeded: observation.deadline_exceeded,
            phase_at_retire_failure: Self::phase_name(phase),
        }
    }
    fn phase_name(phase: u8) -> &'static str {
        match phase {
            CONSTRUCTING => "constructing",
            INITIALIZING => "initializing",
            READY => "ready",
            HOST_ROOT => "host-root",
            BUNDLE_ROOT => "bundle-root",
            CLOSED => "closed",
            REVIEW => "review",
            DENIED => "denied",
            IDENTITY => "identity",
            REVIEW_HOST_ROOT => "review-host-root",
            REVIEW_BUNDLE_ROOT => "review-bundle-root",
            CATALOG_LOAD => "catalog-load",
            CATALOG_PARSE => "catalog-manifest-parse",
            RESOLVER_SOURCE_LOOKUP => "resolver-source-lookup",
            RESOLVER_STATIC_EDGES => "resolver-static-edges",
            RESOLVER_DYNAMIC_EDGES => "resolver-dynamic-edges",
            RESOLVER_VERIFIED_ARTIFACTS => "resolver-verified-artifacts",
            RESOLVE_PROFILE => "resolve-profile",
            RESOLVE_LEGACY_PROFILE => "resolve-legacy-profile",
            BOOTSTRAP_PREDECESSOR_SOURCE => "bootstrap-predecessor-source",
            BOOTSTRAP_INACTIVE_SOURCE => "bootstrap-inactive-source",
            BOOTSTRAP_INACTIVE_EQUALITY => "bootstrap-inactive-equality",
            BOOTSTRAP_CONFIRMATION => "bootstrap-confirmation",
            BOOTSTRAP_PREVIEW => "bootstrap-preview",
            BOOTSTRAP_LISTING => "bootstrap-listing",
            BOOTSTRAP_ACTIVATION_PREFLIGHT => "bootstrap-activation-preflight",
            BOOTSTRAP_ACTIVATION_MATCH => "bootstrap-activation-match",
            BOOTSTRAP_TEMPLATE_LOOKUP => "bootstrap-template-lookup",
            BOOTSTRAP_RECOVERY_CATALOG => "bootstrap-recovery-catalog",
            BOOTSTRAP_ADMITTED_CLOSURE_STEP => "bootstrap-admitted-closure-step",
            BOOTSTRAP_RECOVERY_FINISHED => "bootstrap-recovery-finished",
            BOOTSTRAP_PUBLICATION_HOST_START => "bootstrap-publication-host-start",
            BOOTSTRAP_PUBLICATION_REREAD => "bootstrap-publication-reread",
            BOOTSTRAP_PUBLICATION_SOURCE => "bootstrap-publication-source",
            BOOTSTRAP_REGISTERED_CATALOG => "bootstrap-registered-catalog",
            BOOTSTRAP_REGISTERED_PACKS => "bootstrap-registered-packs",
            _ => "unknown",
        }
    }
}

struct Work<S> {
    source: S,
    invocation: NativeSetupInvocation,
    inventory: OnceLock<CoreBuffer>,
    phase: AtomicU8,
    inspections: AtomicU64,
    index: &'static BootstrapModuleIndex,
    profile_schemas: Option<bootstrap_metadata::BoundProfileSchemas>,
    #[cfg(unix)]
    catalog_delivery: crate::BootstrapCatalogDelivery,
    metadata_policy: Option<&'static crate::ModuleMetadataPolicy>,
    source_occurrence: AtomicU8,
    result_identity: AtomicU64,
    first_host_resolution: OnceLock<CoreBuffer>,
    first_bundle_resolution: OnceLock<CoreBuffer>,
    init_diagnostic: OnceLock<CoreBuffer>,
    init_trace: InitTrace,
    catalog: std::sync::Mutex<Option<crate::original_authority::catalog::CatalogIo>>,
    catalog_dispatch: OnceLock<catalog::Dispatch<S>>,
    review_root: std::sync::Mutex<Option<catalog::RootResolution>>,
    manifest_delivery: std::sync::Mutex<Option<catalog::manifest::ManifestDelivery>>,
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    ci_retired_call: OnceLock<CiRetiredCall>,
    #[cfg(all(
        test,
        feature = "bootstrap-ci",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    ci_fuel: fuel_ci::Samples,
    #[cfg(all(
        test,
        feature = "catalog-diagnostics-ci",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    ci_schema_trace: schema_diagnostic_ci::Trace,
}
struct Funding {
    _native: NativeSetupReservation,
    _control: ControlReservation,
}
struct State<S> {
    work: ControlHandle<Work<S>>,
}

// Dropping a suspended invocation already destroys NativeDataProgram's active
// Store. Also close this adapter's admission and the SAME physical IO owner;
// restoring READY could re-authorize an old, still-joining worker.
struct RootCallGuard<S> {
    work: ControlHandle<Work<S>>,
    io: NativeDataIo,
    completed: bool,
}
impl<S> Drop for RootCallGuard<S> {
    fn drop(&mut self) {
        if !self.completed {
            self.work.get().phase.store(CLOSED, Ordering::Release);
            self.io.retire();
        }
    }
}
impl<S: BootstrapInputOwner> NativeImportState for State<S> {
    fn native_import_invocation(&self) -> &NativeSetupInvocation {
        &self.work.get().invocation
    }
}
impl<S: BootstrapInputOwner> State<S> {
    const BINDINGS: [NativeImportBinding<Self>; 2] = [
        NativeImportBinding {
            interface: INTERFACE,
            function: "inventory",
            input: NativeImportInput::None,
            prepare: inventory::<S>,
        },
        NativeImportBinding {
            interface: INTERFACE,
            function: "inspect",
            input: NativeImportInput::String,
            prepare: inspect::<S>,
        },
    ];
}

fn inventory<S: BootstrapInputOwner>(
    context: NativeImportContext<'_, State<S>>,
) -> Result<NativeImportOperation> {
    let work = context.state().work.clone();
    let trace = &work.get().init_trace;
    trace.inventory_entries.fetch_add(1, Ordering::Relaxed);
    if !context.same_invocation(&work.get().invocation) {
        trace.reject(InitializationRejection::Invocation);
        bail!("native bootstrap inventory is not active");
    }
    if work.get().phase.load(Ordering::Acquire) != INITIALIZING {
        trace.reject(InitializationRejection::Phase);
        bail!("native bootstrap inventory is not active");
    }
    trace.inventory_validated.fetch_add(1, Ordering::Relaxed);
    #[cfg(all(
        test,
        feature = "bootstrap-ci",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    let _ = work
        .get()
        .ci_fuel
        .inventory_import_entry
        .set(fuel_ci::Boundary::sample(
            &work.get().invocation,
            context.ci_fuel_at_import_entry(),
        ));
    let custody = work.project(|value| value as &(dyn std::any::Any + Send + Sync));
    context.inspect_retaining(custody, move |output| {
        let state = work.get();
        if !state.invocation.same_invocation(output.invocation())
            || state.phase.load(Ordering::Acquire) != INITIALIZING
        {
            return Err(NativeDataIoError::Retired);
        }
        state.source.check_live()?;
        output.append(
            state
                .inventory
                .get()
                .ok_or(NativeDataIoError::Unavailable)?
                .as_bytes(),
        )?;
        state.source.check_live()?;
        if state.phase.load(Ordering::Acquire) != INITIALIZING {
            return Err(NativeDataIoError::Retired);
        }
        Ok(())
    })
}

fn inspect<S: BootstrapInputOwner>(
    context: NativeImportContext<'_, State<S>>,
) -> Result<NativeImportOperation> {
    let work = context.state().work.clone();
    let state = work.get();
    state.inspections.fetch_add(1, Ordering::Relaxed);
    state
        .init_trace
        .inspect_entries
        .fetch_add(1, Ordering::Relaxed);
    let phase = state.phase.load(Ordering::Acquire);
    if !context.same_invocation(&state.invocation) {
        state.init_trace.reject(InitializationRejection::Invocation);
        bail!("native inspection is unavailable in the metadata-only bootstrap phase");
    }
    if context.same_invocation(&state.invocation) && phase == INITIALIZING {
        let request = context
            .input()
            .context("native init observation is missing")?;
        if request.len() <= 4096 {
            let frame =
                CoreValue::parse_guest(request.as_bytes(), context.allocation_owners().graph())
                    .inspect_err(|_| {
                        state.init_trace.reject(InitializationRejection::Frame);
                    })?;
            if let Some(sequence) = checkpoint_sequence(&frame) {
                #[cfg(all(
                    test,
                    feature = "bootstrap-ci",
                    target_os = "macos",
                    target_arch = "aarch64"
                ))]
                let fuel =
                    fuel_ci::Boundary::sample(&state.invocation, context.ci_fuel_at_import_entry());
                state
                    .init_trace
                    .inspect_validated
                    .fetch_add(1, Ordering::Relaxed);
                let custody = work.project(|value| value as &(dyn std::any::Any + Send + Sync));
                return context.inspect_retaining(custody, move |output| {
                    let state = work.get();
                    if !state.invocation.same_invocation(output.invocation())
                        || state.phase.load(Ordering::Acquire) != INITIALIZING
                    {
                        state.init_trace.reject(InitializationRejection::Phase);
                        return Err(NativeDataIoError::Retired);
                    }
                    state.source.check_live()?;
                    if !state.init_trace.checkpoint(sequence) {
                        return Err(NativeDataIoError::Unavailable);
                    }
                    #[cfg(all(
                        test,
                        feature = "bootstrap-ci",
                        target_os = "macos",
                        target_arch = "aarch64"
                    ))]
                    let _ = state.ci_fuel.init_import_entries[usize::from(sequence - 1)].set(fuel);
                    // Fixed progress DATA carries no authority or init success.
                    output.append(b"{}")
                });
            }
            if crate::init_diagnostic::valid(&frame, &state.invocation) {
                state
                    .init_trace
                    .inspect_validated
                    .fetch_add(1, Ordering::Relaxed);
                let request = request.clone();
                let custody = work.project(|value| value as &(dyn std::any::Any + Send + Sync));
                return context.inspect_retaining(custody, move |output| {
                    let state = work.get();
                    if !state.invocation.same_invocation(output.invocation())
                        || state.phase.load(Ordering::Acquire) != INITIALIZING
                    {
                        return Err(NativeDataIoError::Retired);
                    }
                    state.source.check_live()?;
                    state
                        .init_diagnostic
                        .set(request)
                        .map_err(|_| NativeDataIoError::Unavailable)?;
                    // This acknowledgement carries no success or permission.
                    output.append(b"{}")
                });
            }
        }
    }
    if phase == CATALOG_PARSE {
        return catalog::manifest::inspect(context, work.clone());
    }
    if phase == BOOTSTRAP_PUBLICATION_REREAD {
        return catalog::inspect(context, work.clone(), phase);
    }
    if phase == CATALOG_LOAD {
        #[cfg(all(
            test,
            feature = "catalog-diagnostics-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        {
            let marker = (|| -> Result<_> {
                let request = context.input().context("catalog request is missing")?;
                let frame = CoreValue::parse_guest(
                    request.as_bytes(),
                    context.allocation_owners().graph(),
                )?;
                context
                    .allocation_owners()
                    .graph()
                    .reserve(tobkiri_canon::AllocationRequest {
                        kind: tobkiri_canon::AllocationKind::Temporary,
                        bytes: 0,
                        elements: 0,
                        depth: 0,
                        work: 128,
                    })?;
                Ok(schema_diagnostic_ci::marker(&frame))
            })()
            .inspect_err(|_| {
                if let Ok(mut log) = state.ci_schema_trace.try_lock() {
                    log.reject(schema_diagnostic_ci::FrameFailure::Invalid);
                }
            })?;
            match marker {
                Ok(Some(marker)) => {
                    return schema_diagnostic_ci::prepare(context, work.clone(), marker);
                }
                Ok(None) => {}
                Err(schema_diagnostic_ci::FrameFailure::Overflow) => {
                    return schema_diagnostic_ci::prepare_overflow(context, work.clone());
                }
                Err(failure) => {
                    state
                        .ci_schema_trace
                        .try_lock()
                        .map_err(|_| anyhow::anyhow!("schema checkpoint trace is unavailable"))?
                        .reject(failure);
                    bail!("schema checkpoint frame was refused");
                }
            }
        }
        return catalog::inspect(context, work.clone(), phase);
    }
    if matches!(phase, RESOLVE_PROFILE | RESOLVE_LEGACY_PROFILE) {
        return catalog::inspect(context, work.clone(), phase);
    }
    if !context.same_invocation(&state.invocation)
        || !matches!(
            phase,
            HOST_ROOT | BUNDLE_ROOT | REVIEW_HOST_ROOT | REVIEW_BUNDLE_ROOT
        )
    {
        state.init_trace.reject(if phase == INITIALIZING {
            InitializationRejection::Frame
        } else {
            InitializationRejection::Phase
        });
        bail!("native inspection is unavailable in the metadata-only bootstrap phase");
    }
    let policy = state
        .metadata_policy
        .context("original module metadata policy is unavailable")?;
    if state
        .source_occurrence
        .compare_exchange(
            SOURCE_UNUSED,
            SOURCE_ENTERED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        bail!("original getter metadata occurrence was already consumed");
    }
    let request = context
        .input()
        .context("original metadata request is missing")?;
    let frame = CoreValue::parse_guest(request.as_bytes(), context.allocation_owners().graph())?;
    let module = crate::source_metadata::selected(&frame, &state.invocation, state.index, policy)
        .context("metadata request is outside the original source operation")?;
    inspect_source_metadata(context, work, phase, module)
}

fn inspect_source_metadata<S: BootstrapInputOwner>(
    context: NativeImportContext<'_, State<S>>,
    work: ControlHandle<Work<S>>,
    phase: u8,
    module: &'static BootstrapModule,
) -> Result<NativeImportOperation> {
    let custody = work.project(|value| value as &(dyn std::any::Any + Send + Sync));
    context.inspect_retaining(custody, move |output| {
        let state = work.get();
        if !state.invocation.same_invocation(output.invocation())
            || state.phase.load(Ordering::Acquire) != phase
        {
            return Err(NativeDataIoError::Retired);
        }
        state.source.check_live()?;
        if matches!(phase, RESOLVE_PROFILE | RESOLVE_LEGACY_PROFILE) {
            use crate::original_authority::catalog::CatalogIo;

            let shell_verified = state
                .catalog
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .is_some_and(CatalogIo::pack_resolve_shell_artifact_completed);
            if !shell_verified
                || state
                    .source_occurrence
                    .compare_exchange(
                        SOURCE_UNUSED,
                        SOURCE_ENTERED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
            {
                return Err(output.reject_execution(NativeDataIoError::Unavailable));
            }
        }
        let resolved = state
            .source
            .with_roots(|roots| crate::source_metadata::resolve(output, roots.runtime, module))??;
        state.source.check_live()?;
        let identity = state
            .result_identity
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| NativeDataIoError::Capacity)?;
        let mut identifier = [0_u8; 48];
        let mut cursor = std::io::Cursor::new(identifier.as_mut_slice());
        use std::io::Write;
        write!(cursor, "resolved_module_{identity:x}").map_err(|_| NativeDataIoError::Capacity)?;
        let length = cursor.position() as usize;
        let binding = std::str::from_utf8(&identifier[..length])
            .map_err(|_| NativeDataIoError::Unavailable)?;
        let mut response = CoreBuffer::builder(output.allocation_owners().graph(), MAX_BYTES);
        response
            .append(b"{\"format\":\"io.tobkiri.native-inspection-response.v1\",\"scope\":")
            .map_err(|_| NativeDataIoError::Capacity)?;
        Scope::original(&state.invocation)
            .write(&mut response)
            .map_err(|_| NativeDataIoError::Capacity)?;
        response
            .append(b",\"result\":{\"kind\":\"path\",\"binding\":")
            .map_err(|_| NativeDataIoError::Capacity)?;
        bootstrap_metadata::string_parts(&mut response, [binding])
            .map_err(|_| NativeDataIoError::Capacity)?;
        response
            .append(b",\"value\":")
            .map_err(|_| NativeDataIoError::Capacity)?;
        bootstrap_metadata::string_parts(
            &mut response,
            [resolved
                .as_str()
                .map_err(|_| NativeDataIoError::Unavailable)?],
        )
        .map_err(|_| NativeDataIoError::Capacity)?;
        response
            .append(b"}}")
            .map_err(|_| NativeDataIoError::Capacity)?;
        output.append(
            response
                .finish()
                .map_err(|_| NativeDataIoError::Capacity)?
                .as_bytes(),
        )?;
        // Native-only observation of the real module resolution, not a guest
        // path disclosure or a capability for subsequent resource operations.
        if matches!(phase, REVIEW_HOST_ROOT | REVIEW_BUNDLE_ROOT) {
            *state.review_root.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(catalog::RootResolution {
                    resolved: resolved.clone(),
                    binding: CoreBuffer::copy_from(
                        binding.as_bytes(),
                        output.allocation_owners().graph(),
                    )
                    .map_err(|_| NativeDataIoError::Capacity)?,
                });
        }
        match phase {
            HOST_ROOT | REVIEW_HOST_ROOT => {
                let _ = state.first_host_resolution.set(resolved);
            }
            BUNDLE_ROOT | REVIEW_BUNDLE_ROOT => {
                let _ = state.first_bundle_resolution.set(resolved);
            }
            RESOLVE_PROFILE | RESOLVE_LEGACY_PROFILE => {
                if state.phase.load(Ordering::Acquire) != phase {
                    return Err(NativeDataIoError::Retired);
                }
                state
                    .source_occurrence
                    .store(SOURCE_COMPLETED, Ordering::Release);
            }
            _ => return Err(NativeDataIoError::Retired),
        }
        if state.phase.load(Ordering::Acquire) != phase {
            return Err(NativeDataIoError::Retired);
        }
        Ok(())
    })
}

fn contract(success: NativeDataSuccessType) -> NativeDataResultContract<'static> {
    NativeDataResultContract {
        success,
        error: NativeDataErrorContract {
            code_field: "code",
            message_field: "message",
            details_field: Some("details"),
            cases: &[
                "not-initialized",
                "already-initialized",
                "invalid-frame",
                "invalid-reference",
                "unsupported-value",
                "method-raised",
            ],
        },
    }
}

/// One real component/Store and original invocation, initialized exactly once.
///
/// This deliberately cannot execute catalog/FS/activation/effectful methods yet.
/// Their actual source policies and adapters must exist before exposing them.
pub struct NativeBootstrap<S: BootstrapInputOwner> {
    program: Option<NativeDataProgram<State<S>>>,
    work: ControlHandle<Work<S>>,
    io: NativeDataIo,
    call: CoreBuffer,
    input_budget: Arc<dyn AllocationBudget>,
    cancellation: CoreCancellation,
    review: Option<crate::bootstrap_review::Review>,
    // CoreBuffer/cause DATA only; no extra source or IO capability. Keep it
    // outside caught/dropped child futures until actual retire/finish.
    denied_pending: Option<denied::DeniedCallCustody>,
    identity_pending: Option<identity_observation::IdentityCallCustody>,
    call_pending: Option<std::result::Result<NativeDataValue, NativeDataError>>,
}

// A private field split, not another Store/owner or a resumable guest token.
// Review and its actual journal remain in the outer runner while this finite
// Pack borrow awaits calls on the same immutable program and funding.
struct ReviewPackBorrow<'a, S: BootstrapInputOwner> {
    program: &'a mut Option<NativeDataProgram<State<S>>>,
    work: &'a ControlHandle<Work<S>>,
    io: &'a NativeDataIo,
    call: &'a CoreBuffer,
    input_budget: &'a Arc<dyn AllocationBudget>,
    cancellation: &'a CoreCancellation,
    denied_pending: &'a mut Option<denied::DeniedCallCustody>,
    identity_pending: &'a mut Option<identity_observation::IdentityCallCustody>,
    call_pending: &'a mut Option<std::result::Result<NativeDataValue, NativeDataError>>,
    defer_pending_drop: bool,
}

impl<S: BootstrapInputOwner> NativeBootstrap<S> {
    fn pack_borrow(&mut self) -> ReviewPackBorrow<'_, S> {
        ReviewPackBorrow {
            program: &mut self.program,
            work: &self.work,
            io: &self.io,
            call: &self.call,
            input_budget: &self.input_budget,
            cancellation: &self.cancellation,
            denied_pending: &mut self.denied_pending,
            identity_pending: &mut self.identity_pending,
            call_pending: &mut self.call_pending,
            defer_pending_drop: false,
        }
    }
    /// Bind actual native metadata before instantiation and explicit Runtime.init.
    /// Source ownership and the real invocation come from trusted composition;
    /// a serialized identity or source digest cannot construct either here.
    pub async fn prepare(
        engine: &WasmEngine,
        component: &Component,
        invocation: NativeSetupInvocation,
        source: S,
        index: &'static BootstrapModuleIndex,
    ) -> Result<std::result::Result<Self, NativeDataError>> {
        Self::prepare_inner(
            engine,
            component,
            invocation,
            source,
            index,
            SetupCatalog::original_reads(None).with_legacy_ci_delivery(),
            None,
        )
        .await
    }

    /// Retain the actual preparation lineage; cancellation conveys no IO rights.
    pub(crate) async fn prepare_with_cancellation_parent(
        engine: &WasmEngine,
        component: &Component,
        invocation: NativeSetupInvocation,
        source: S,
        index: &'static BootstrapModuleIndex,
        setup_catalog: SetupCatalog,
        parent: &CoreCancellation,
    ) -> Result<std::result::Result<Self, NativeDataError>> {
        Self::prepare_inner(
            engine,
            component,
            invocation,
            source,
            index,
            setup_catalog,
            Some(parent),
        )
        .await
    }

    async fn prepare_inner(
        engine: &WasmEngine,
        component: &Component,
        invocation: NativeSetupInvocation,
        source: S,
        index: &'static BootstrapModuleIndex,
        setup_catalog: SetupCatalog,
        parent: Option<&CoreCancellation>,
    ) -> Result<std::result::Result<Self, NativeDataError>> {
        source.check_live()?;
        let bytes = u64::try_from(ControlHandle::<Work<S>>::storage_bytes::<Funding>())?;
        let native = invocation.reserve(CapacityKind::VfsBuffer, bytes)?;
        let control = invocation.control().reserve(ControlKind::Frame, bytes)?;
        let metadata_policy = source.original_module_metadata_policy();
        let work = ControlHandle::try_new_precharged(
            Work {
                source,
                invocation: invocation.clone(),
                inventory: OnceLock::new(),
                phase: AtomicU8::new(CONSTRUCTING),
                inspections: AtomicU64::new(0),
                index,
                profile_schemas: setup_catalog.profile_schemas,
                #[cfg(unix)]
                catalog_delivery: setup_catalog.delivery,
                metadata_policy,
                source_occurrence: AtomicU8::new(SOURCE_UNUSED),
                result_identity: AtomicU64::new(1),
                first_host_resolution: OnceLock::new(),
                first_bundle_resolution: OnceLock::new(),
                init_diagnostic: OnceLock::new(),
                init_trace: InitTrace::new(),
                catalog: std::sync::Mutex::new(None),
                catalog_dispatch: OnceLock::new(),
                review_root: std::sync::Mutex::new(None),
                manifest_delivery: std::sync::Mutex::new(None),
                #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
                ci_retired_call: OnceLock::new(),
                #[cfg(all(
                    test,
                    feature = "bootstrap-ci",
                    target_os = "macos",
                    target_arch = "aarch64"
                ))]
                ci_fuel: fuel_ci::Samples::default(),
                #[cfg(all(
                    test,
                    feature = "catalog-diagnostics-ci",
                    target_os = "macos",
                    target_arch = "aarch64"
                ))]
                ci_schema_trace: schema_diagnostic_ci::Trace::new(),
            },
            Funding {
                _native: native,
                _control: control,
            },
        )?;
        let store = match parent {
            Some(parent) => engine.native_setup_store_with_imports_and_cancellation_parent(
                invocation.clone(),
                State { work: work.clone() },
                &State::<S>::BINDINGS,
                parent,
            ),
            None => engine.native_setup_store_with_imports(
                invocation.clone(),
                State { work: work.clone() },
                &State::<S>::BINDINGS,
            ),
        }
        .map_err(|original| initialization_failure(work.get(), None, original))?;
        let io = store
            .native_data_io()
            .context("native bootstrap IO was not bound")?
            .clone();
        let cancellation = store.cancellation().clone();
        let scope = Scope::original(&invocation);
        let budget = store.allocation_owners().graph().clone();
        let selected = work
            .get()
            .source
            .with_roots(|roots| bootstrap_metadata::inventory(roots, index, scope, &budget))??;
        if work.get().inventory.set(selected).is_err() {
            bail!("native bootstrap inventory was already bound");
        }
        let init = scope.frame(&budget, true)?;
        let call = scope.frame(&budget, false)?;
        let bindings = [
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "init"),
                result: Some(contract(NativeDataSuccessType::Unit)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "bootstrap-profile-id"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(TRANSPORT), "describe-value"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "host-resource-root"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "bundled-profile-root"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "denied"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(TRANSPORT), "import-values"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "load-catalog"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "resolve-profile"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "bootstrap-confirmation"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "catalog-with-profiles"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "setup-listing"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
            NativeDataBinding {
                export: NativeDataExport::new(Some(RUNTIME), "setup-activation-decision"),
                result: Some(contract(NativeDataSuccessType::String)),
            },
        ];
        work.get().init_trace.phase(1);
        #[cfg(all(
            test,
            feature = "bootstrap-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        let _ = work
            .get()
            .ci_fuel
            .before_instantiation
            .set(fuel_ci::Boundary::sample(
                &invocation,
                store.fuel_remaining().ok(),
            ));
        let program = match store.prepare_data_program(component, &bindings).await {
            Ok(program) => program,
            Err(original) => {
                let original = initialization_failure(work.get(), None, original);
                work.get().phase.store(CLOSED, Ordering::Release);
                if let Err(cleanup) = io.retire_and_wait().await {
                    return Err(BootstrapCleanupFailure {
                        original,
                        cleanup: cleanup.into(),
                    }
                    .into());
                }
                return Err(original);
            }
        };
        #[cfg(all(
            test,
            feature = "bootstrap-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        let _ = work
            .get()
            .ci_fuel
            .after_instantiation
            .set(fuel_ci::Boundary::sample(
                &invocation,
                program.fuel_remaining().ok(),
            ));
        let mut runner = Self {
            program: Some(program),
            work,
            io,
            call,
            input_budget: budget,
            cancellation,
            review: None,
            denied_pending: None,
            identity_pending: None,
            call_pending: None,
        };
        runner
            .work
            .get()
            .phase
            .store(INITIALIZING, Ordering::Release);
        runner.work.get().init_trace.phase(2);
        let program = runner
            .program
            .as_mut()
            .context("native program was retired")?;
        let result = program.invoke(0, Some(&init)).await;
        #[cfg(all(
            test,
            feature = "bootstrap-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        let _ = runner
            .work
            .get()
            .ci_fuel
            .after_runtime_init
            .set(fuel_ci::CallReturn::sample(
                &invocation,
                program.observation(),
            ));
        runner
            .work
            .get()
            .init_trace
            .phase(if result.is_err() { 4 } else { 3 });
        drop(init);
        match result {
            Ok(Ok(NativeDataValue::Unit)) => {
                if runner.work.get().init_diagnostic.get().is_some() {
                    let error = runner.initialization_failure(anyhow::anyhow!(
                        "init returned success after reporting an original failure"
                    ));
                    return Err(runner.retire_failure(error).await);
                }
                if let Err(original) = runner.work.get().source.check_live() {
                    return Err(runner.retire_failure(original.into()).await);
                }
                runner.work.get().phase.store(READY, Ordering::Release);
                Ok(Ok(runner))
            }
            Ok(Err(domain)) => {
                let domain = initialization_domain_after_cleanup(domain, runner.finish().await)?;
                Ok(Err(domain))
            }
            Ok(Ok(NativeDataValue::String(_))) => {
                runner.finish().await?;
                bail!("native bootstrap initialization returned a non-unit value")
            }
            Err(original) => {
                let original = runner.initialization_failure(original);
                if let Err(cleanup) = runner.finish().await {
                    return Err(BootstrapCleanupFailure { original, cleanup }.into());
                }
                Err(original)
            }
        }
    }

    /// Execute the original method, returning its owned typed value envelope.
    /// The reference belongs to this Store; the envelope is not itself a grant.
    pub async fn bootstrap_profile_id(
        &mut self,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        let input = self.call.clone();
        self.string_call(1, &input).await
    }

    /// Describe only an actually issued DATA reference using the original codec.
    pub async fn describe_value(
        &mut self,
        request: &CoreBuffer,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        self.string_call(2, request).await
    }

    /// Call the original HostPort getter, retaining its actual opaque Path.
    pub async fn host_resource_root(
        &mut self,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        self.root_call(3, HOST_ROOT).await
    }

    /// Call the original packaged-root getter. Production must still preserve
    /// its development branch and binding validation before consuming this ref.
    pub async fn bundled_profile_root(
        &mut self,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        self.root_call(4, BUNDLE_ROOT).await
    }

    async fn root_call(
        &mut self,
        slot: usize,
        phase: u8,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        if self.work.get().phase.load(Ordering::Acquire) != READY
            || self.work.get().metadata_policy.is_none()
        {
            bail!("original source metadata is not admitted");
        }
        self.work.get().source.check_live()?;
        let mut guard = RootCallGuard {
            work: self.work.clone(),
            io: self.io.clone(),
            completed: false,
        };
        self.work
            .get()
            .source_occurrence
            .store(SOURCE_UNUSED, Ordering::Release);
        self.work.get().phase.store(phase, Ordering::Release);
        let input = self.call.clone();
        let result = self.string_call_in_phase(slot, &input, phase).await;
        if self.work.get().phase.load(Ordering::Acquire) == phase {
            self.work.get().phase.store(READY, Ordering::Release);
        }
        guard.completed = true;
        result
    }

    /// Copy DATA into this original codec account without issuing a reference,
    /// source capability, permission or renewed budget.
    pub fn copy_input(&self, bytes: &[u8]) -> Result<CoreBuffer> {
        if self.work.get().phase.load(Ordering::Acquire) != READY || bytes.len() > MAX_BYTES {
            bail!("native bootstrap input is unavailable or exceeds the envelope");
        }
        self.work.get().source.check_live()?;
        Ok(CoreBuffer::copy_from(bytes, &self.input_budget)?)
    }

    async fn string_call(
        &mut self,
        slot: usize,
        input: &CoreBuffer,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        self.string_call_in_phase(slot, input, READY).await
    }

    async fn string_call_in_phase(
        &mut self,
        slot: usize,
        input: &CoreBuffer,
        phase: u8,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        self.pack_borrow()
            .string_call_in_phase(slot, input, phase)
            .await
    }
    async fn retire_failure(&mut self, original: anyhow::Error) -> anyhow::Error {
        self.pack_borrow().retire_failure(original).await
    }

    fn initialization_failure(&self, original: anyhow::Error) -> anyhow::Error {
        initialization_failure(
            self.work.get(),
            self.program.as_ref().map(|p| p.observation()),
            original,
        )
    }

    /// Actual import observations, separate from guest-reported progress DATA.
    pub fn initialization_trace(&self) -> crate::InitializationTrace {
        self.work.get().init_trace.snapshot()
    }

    /// Actual inspection import entries, including fixed init checkpoints and
    /// failure DATA. This count does not imply filesystem IO or grant rights.
    pub fn inspection_attempts(&self) -> u64 {
        self.work.get().inspections.load(Ordering::Acquire)
    }

    /// Actual module metadata observations for trusted native diagnostics. These
    /// do not prove the opaque getter's parents calculation or resource reads.
    pub fn first_source_resolutions(&self) -> (Option<&CoreBuffer>, Option<&CoreBuffer>) {
        (
            self.work.get().first_host_resolution.get(),
            self.work.get().first_bundle_resolution.get(),
        )
    }

    /// Sample fuel from this same Store; no execution allowance is replaced.
    pub fn fuel_remaining(&self) -> Result<u64> {
        self.program
            .as_ref()
            .context("native bootstrap was retired")?
            .fuel_remaining()
    }

    /// Already sampled, Copy-only CI metadata; not a live Store query or an
    /// IO/journal cleanup receipt. None means no available program sample.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn ci_retired_call(&self) -> Option<CiRetiredCall> {
        self.work.get().ci_retired_call.get().copied()
    }

    /// Owned bounded DATA/report funding; None means no prepaid attempt,
    /// busy or poisoned. Copying uses only work prepaid before retirement.
    /// This never selects a source/schema or supplies a cleanup receipt.
    #[cfg(all(
        test,
        feature = "catalog-diagnostics-ci",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    pub(crate) fn ci_schema_trace(&self) -> Option<schema_diagnostic_ci::Snapshot> {
        schema_diagnostic_ci::snapshot(&self.work.get().ci_schema_trace)
    }

    #[cfg(all(
        test,
        feature = "catalog-diagnostics-ci",
        target_os = "macos",
        target_arch = "aarch64"
    ))]
    pub(crate) fn ci_schema_status(&self) -> Option<schema_diagnostic_ci::Status> {
        self.work.get().ci_schema_trace.status()
    }

    /// Borrow the original DATA codec account for native frame codecs. Cloning
    /// its handle retains these same limits, deadline and physical accounting.
    pub fn data_budget(&self) -> &Arc<dyn AllocationBudget> {
        &self.input_budget
    }

    /// Enter the actual original review continuation on this same Store.
    /// Supported fresh candidates return the original validated listing DATA.
    /// Unconnected branches refuse at their next original reachpoint.
    /// No guest inspection import or independent begin/prefetch is involved.
    pub async fn setup_review_listing(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<CoreBuffer, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, false, false, None, false, false)
            .await?
        {
            Ok(SetupOutput::Listing(listing)) => Ok(Ok(listing)),
            Ok(_) => bail!("unexpected Setup listing result"),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Return only the listing, retaining the paired publication recovery checks.
    #[cfg(unix)]
    pub async fn setup_paired_review_listing(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<PairedSetupListing<CoreBuffer>, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, false, false, None, false, true)
            .await?
        {
            Ok(SetupOutput::Listing(listing)) => {
                let source = &self.work.get().source;
                if options.include_source_additions && source.existing_setup_capture().is_some() {
                    let review = self
                        .review
                        .as_ref()
                        .context("paired Setup review is absent")?;
                    match review.read.has_setup_core_pair(source, &self.cancellation) {
                        Ok(false) => {
                            return Ok(Ok(PairedSetupListing::UnpairedRegistered(listing)));
                        }
                        Err(error) => {
                            return Ok(Err(crate::bootstrap_review::original_failure(error)));
                        }
                        Ok(true) => {}
                    }
                }
                Ok(Ok(PairedSetupListing::Listing(listing)))
            }
            Ok(SetupOutput::RecoveredRegisteredListing { source_additions }) => {
                Ok(Ok(PairedSetupListing::RecoveredRegistered {
                    source_additions,
                }))
            }
            Ok(_) => bail!("unexpected paired Setup listing result"),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Return the actual review-required listing and its publication candidate
    /// from this same validated confirmation and resolver identity.
    pub async fn setup_review_listing_with_candidate(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<(CoreBuffer, CoreBuffer), crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, false, false, None, true, false)
            .await?
        {
            Ok(SetupOutput::ListingWithCandidate(listing, candidate)) => {
                Ok(Ok((listing, candidate)))
            }
            Ok(SetupOutput::Listing(_)) => bail!("Setup candidate listing omitted candidate"),
            Ok(SetupOutput::Decision(_) | SetupOutput::RecoveredRegisteredListing { .. }) => {
                bail!("unexpected Setup decision")
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Return a candidate listing whose recovery requires its saved Core pair.
    #[cfg(unix)]
    pub async fn setup_paired_review_listing_with_candidate(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<
        std::result::Result<
            PairedSetupListing<(CoreBuffer, CoreBuffer)>,
            crate::BootstrapReviewFailure,
        >,
    >
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, false, false, None, true, true)
            .await?
        {
            Ok(SetupOutput::ListingWithCandidate(listing, candidate)) => {
                Ok(Ok(PairedSetupListing::Listing((listing, candidate))))
            }
            Ok(SetupOutput::RecoveredRegisteredListing { source_additions }) => {
                Ok(Ok(PairedSetupListing::RecoveredRegistered {
                    source_additions,
                }))
            }
            Ok(_) => bail!("unexpected paired Setup candidate result"),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Run both original activation decision calls around a fresh Setup review.
    /// The result is DATA. A Host must still establish actual approval and
    /// revalidate the candidate under the original publication locks.
    pub async fn setup_activation_decision(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        request: &[u8],
    ) -> Result<std::result::Result<BootstrapActivationDecision, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        self.admit_activation_input(request)?;
        let body = CoreValue::parse_guest(request, &self.input_budget)?;
        self.run_activation_decision(
            options,
            ActivationInput {
                body,
                confirmed: false,
                expected_candidate: None,
                expected_core: None,
            },
        )
        .await
    }

    /// Resume Setup from the entire worker-issued listing and its confirmed
    /// digest. This recovers or publishes the activation under the original
    /// lock. The caller must own the UI receipt.
    pub async fn setup_activation_decision_for_listing(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        listing: &[u8],
        confirmation_digest: &str,
    ) -> Result<std::result::Result<BootstrapActivationDecision, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        self.admit_activation_input(listing)?;
        let body = activation_decision::body_from_listing(
            listing,
            confirmation_digest,
            &self.input_budget,
        )?;
        self.run_activation_decision(
            options,
            ActivationInput {
                body,
                confirmed: true,
                expected_candidate: None,
                expected_core: None,
            },
        )
        .await
    }

    /// Confirm Setup using the worker candidate and exact expected signed Core pair.
    #[cfg(unix)]
    pub async fn setup_activation_decision_for_listing_candidate_and_core(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        listing: &[u8],
        confirmation_digest: &str,
        candidate: &[u8],
        expected: crate::CoreSetupSave,
    ) -> Result<std::result::Result<BootstrapActivationDecision, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        self.admit_activation_input(listing)?;
        let candidate =
            crate::original_authority::parse_activation_candidate(candidate, &self.input_budget)?;
        let expected_core = expected.data(&self.input_budget)?;
        let body = activation_decision::body_from_listing(
            listing,
            confirmation_digest,
            &self.input_budget,
        )?;
        self.run_activation_decision(
            options,
            ActivationInput {
                body,
                confirmed: true,
                expected_candidate: Some(candidate),
                expected_core: Some(expected_core),
            },
        )
        .await
    }

    /// Resume Setup using the worker-issued listing and exact publication
    /// candidate retained while the listing was displayed.
    pub async fn setup_activation_decision_for_listing_and_candidate(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        listing: &[u8],
        confirmation_digest: &str,
        candidate: &[u8],
    ) -> Result<std::result::Result<BootstrapActivationDecision, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        self.admit_activation_input(listing)?;
        #[cfg(unix)]
        {
            let candidate = crate::original_authority::parse_activation_candidate(
                candidate,
                &self.input_budget,
            )?;
            let body = activation_decision::body_from_listing(
                listing,
                confirmation_digest,
                &self.input_budget,
            )?;
            self.run_activation_decision(
                options,
                ActivationInput {
                    body,
                    confirmed: true,
                    expected_candidate: Some(candidate),
                    expected_core: None,
                },
            )
            .await
        }
        #[cfg(not(unix))]
        {
            let _ = (options, confirmation_digest, candidate);
            bail!("native Setup candidate handoff is unavailable on this platform")
        }
    }

    fn admit_activation_input(&self, input: &[u8]) -> Result<()> {
        if self.work.get().phase.load(Ordering::Acquire) != READY || input.len() > MAX_BYTES {
            bail!("native bootstrap activation input is unavailable or exceeds the envelope");
        }
        self.work.get().source.check_live()?;
        Ok(())
    }

    async fn run_activation_decision(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        input: ActivationInput,
    ) -> Result<std::result::Result<BootstrapActivationDecision, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        if input.body.object().is_none() {
            bail!("bootstrap activation body must be a mapping");
        }
        match self
            .setup_review_inner(options, false, false, false, Some(input), false, false)
            .await?
        {
            Ok(SetupOutput::Decision(decision)) => Ok(Ok(decision)),
            Ok(
                SetupOutput::Listing(_)
                | SetupOutput::ListingWithCandidate(..)
                | SetupOutput::RecoveredRegisteredListing { .. },
            ) => {
                bail!("unexpected Setup listing")
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Historical same-guard identity boundary only; not the product candidate.
    #[cfg(test)]
    pub async fn setup_review_identity_prefix(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<CoreBuffer, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, true, false, false, None, false, false)
            .await?
        {
            Ok(SetupOutput::Listing(listing)) => Ok(Ok(listing)),
            Ok(SetupOutput::ListingWithCandidate(..)) => {
                bail!("unexpected Setup candidate listing")
            }
            Ok(SetupOutput::Decision(_) | SetupOutput::RecoveredRegisteredListing { .. }) => {
                bail!("unexpected Setup decision")
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Historical constructor-entry catalog proof, before registry adoption.
    #[cfg(test)]
    pub async fn setup_review_catalog_prefix(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<CoreBuffer, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, true, false, None, false, false)
            .await?
        {
            Ok(SetupOutput::Listing(listing)) => Ok(Ok(listing)),
            Ok(SetupOutput::ListingWithCandidate(..)) => {
                bail!("unexpected Setup candidate listing")
            }
            Ok(SetupOutput::Decision(_) | SetupOutput::RecoveredRegisteredListing { .. }) => {
                bail!("unexpected Setup decision")
            }
            Err(error) => Ok(Err(error)),
        }
    }

    #[cfg(all(test, feature = "bootstrap-ci", target_os = "macos"))]
    async fn setup_review_recovery_fixture(
        &mut self,
        options: &crate::BootstrapReviewOptions,
    ) -> Result<std::result::Result<CoreBuffer, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        match self
            .setup_review_inner(options, false, false, true, None, false, false)
            .await?
        {
            Ok(SetupOutput::Listing(listing)) => Ok(Ok(listing)),
            Ok(SetupOutput::ListingWithCandidate(..)) => {
                bail!("unexpected Setup candidate listing")
            }
            Ok(SetupOutput::Decision(_) | SetupOutput::RecoveredRegisteredListing { .. }) => {
                bail!("unexpected Setup decision")
            }
            Err(error) => Ok(Err(error)),
        }
    }

    async fn setup_review_inner(
        &mut self,
        options: &crate::BootstrapReviewOptions,
        identity_prefix: bool,
        catalog_prefix: bool,
        recovery_only: bool,
        activation: Option<ActivationInput>,
        with_candidate: bool,
        require_paired_recovery: bool,
    ) -> Result<std::result::Result<SetupOutput, crate::BootstrapReviewFailure>>
    where
        S: crate::BootstrapReviewOwner,
    {
        if self.work.get().phase.load(Ordering::Acquire) != READY {
            bail!("native bootstrap review is not initialized");
        }
        if self.review.is_some() {
            return Ok(Err(crate::BootstrapReviewFailure::Admission(
                crate::OriginalAuthorityAdmission::AlreadyAttempted,
            )));
        }
        let diagnostic = options
            .denial_diagnostic
            .as_ref()
            .map(|text| self.copy_input(text.as_bytes()))
            .transpose()?;
        let mut review = match crate::bootstrap_review::Review::new(
            &self.work.get().invocation,
            options,
            diagnostic,
        ) {
            Ok(review) => review,
            Err(error) => return Ok(Err(crate::BootstrapReviewFailure::Admission(error))),
        };
        review.identity_prefix = identity_prefix;
        review.catalog_prefix = catalog_prefix;
        #[cfg(test)]
        {
            review.recovery_only = recovery_only;
        }
        #[cfg(not(test))]
        debug_assert!(!recovery_only);
        // The carrier remains in self, outside dispatch's caught future, even
        // if a source callback panics during its real persistence operation.
        self.review = Some(review);
        let mut guard = RootCallGuard {
            work: self.work.clone(),
            io: self.io.clone(),
            completed: false,
        };
        self.work.get().phase.store(REVIEW, Ordering::Release);
        let result = {
            // Explicit field split: the actual journal/intent stays outside
            // this child future in runner.review, throughout every Pack await.
            let Self {
                program,
                work,
                io,
                call,
                input_budget,
                cancellation,
                review,
                denied_pending,
                identity_pending,
                call_pending,
            } = &mut *self;
            let mut pack = ReviewPackBorrow {
                program,
                work,
                io,
                call,
                input_budget,
                cancellation,
                denied_pending,
                identity_pending,
                call_pending,
                defer_pending_drop: true,
            };
            match run_setup_review(
                review.as_mut().expect("admitted review"),
                &mut pack,
                activation,
                with_candidate,
                require_paired_recovery,
            )
            .await
            {
                Err(error) => Err(pack.retire_failure(error).await),
                outcome => outcome,
            }
        };
        // The one review attempt is complete, but its exceptional lexical
        // journal scope may still await actual finish. Do not reopen public
        // READY calls outside that private continuation while it is held.
        self.work.get().phase.store(CLOSED, Ordering::Release);
        guard.completed = true;
        result
    }

    /// Only physically uncertain original IO may retain source custody in the
    /// native coordinator. This contains no success DATA or source permission.
    pub fn original_review_uncertain_cleanup(&self) -> Option<crate::OriginalAuthorityCleanup> {
        self.review
            .as_ref()
            .and_then(|review| review.uncertain_cleanup())
    }

    /// Retire the actual Store and await original native physical cleanup.
    pub async fn finish(mut self) -> Result<()> {
        self.work.get().phase.store(CLOSED, Ordering::Release);
        if let Some(mut program) = self.program.take() {
            program.retire();
        }
        let joined = self.io.retire_and_wait().await;
        // The actual IO worker has finished; completed catalog scratch carries
        // no source/FD. Uncertain descriptors remain in the original ledger.
        if joined.is_ok() {
            drop(
                self.work
                    .get()
                    .catalog
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take(),
            );
        } else if let Ok(mut current) = self.work.get().catalog.try_lock() {
            // Never wait on an unknown IO body's mutex after a failed Join.
            // An active body keeps the real Work/controller/FD custody itself.
            drop(current.take());
        }
        if joined.is_ok() {
            drop(
                self.work
                    .get()
                    .manifest_delivery
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take(),
            );
        } else if let Ok(mut pending) = self.work.get().manifest_delivery.try_lock() {
            drop(pending.take());
        }
        // Even a failed Join attempt cannot skip the actual native journal
        // close. It remains a failed cleanup; no successful receipt is forged.
        let closed = self
            .review
            .as_mut()
            .is_none_or(crate::bootstrap_review::Review::close_continuation);
        drop(self.denied_pending.take());
        drop(self.identity_pending.take());
        drop(self.call_pending.take());
        if let Some(review) = &mut self.review {
            review.release_actual_data();
        }
        let receipt_failure = self.review.as_ref().and_then(|review| {
            let receipt = review.receipt();
            if !closed || !receipt.verified() {
                Some(crate::BootstrapReviewCleanupFailure { receipt })
            } else {
                None
            }
        });
        match (joined, receipt_failure) {
            (Err(cleanup), Some(original)) => Err(BootstrapCleanupFailure {
                original: original.into(),
                cleanup: cleanup.into(),
            }
            .into()),
            (Err(error), None) => Err(error.into()),
            (Ok(()), Some(error)) => Err(error.into()),
            (Ok(()), None) => Ok(()),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "Keep the decision inline: boxing it would add an unbudgeted heap allocation"
)]
enum SetupOutput {
    Listing(CoreBuffer),
    ListingWithCandidate(CoreBuffer, CoreBuffer),
    Decision(BootstrapActivationDecision),
    RecoveredRegisteredListing { source_additions: bool },
}

/// A paired Setup read can finish a previously approved registered publication.
pub enum PairedSetupListing<T> {
    /// The requested listing from a current runtime capture.
    Listing(T),
    /// This registered installation still uses the original compatibility review.
    UnpairedRegistered(T),
    /// A durable registered publication was recovered. Reconcile the runtime
    /// capture before displaying or accepting a new review.
    RecoveredRegistered { source_additions: bool },
}

struct ActivationInput {
    body: CoreValue,
    confirmed: bool,
    expected_candidate: Option<CoreValue>,
    expected_core: Option<CoreValue>,
}

async fn run_setup_review<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut crate::bootstrap_review::Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    activation: Option<ActivationInput>,
    with_candidate: bool,
    require_paired_recovery: bool,
) -> Result<std::result::Result<SetupOutput, crate::BootstrapReviewFailure>> {
    use activation_decision::Decision;
    let decide = activation.is_some();
    let confirmation = activation
        .as_ref()
        .filter(|input| input.confirmed)
        .map(|input| denied::field(&input.body, "confirmation"))
        .transpose()?;
    let confirmed = confirmation.is_some();
    let expected_candidate = activation
        .as_ref()
        .and_then(|input| input.expected_candidate.as_ref());
    let expected_core = activation
        .as_ref()
        .and_then(|input| input.expected_core.as_ref());
    if let Some(input) = activation.as_ref() {
        match activation_decision::run(pack, Some(&input.body), None).await? {
            Ok(Decision::Continue) => {}
            Ok(Decision::Rejected(response)) => {
                return Ok(Ok(SetupOutput::Decision(
                    BootstrapActivationDecision::Rejected(response),
                )));
            }
            Ok(Decision::Matched(..)) => bail!("activation preflight returned a match"),
            Err(error) => return Ok(Err(error)),
        }
    }
    let listing = match review_continuation::run(
        review,
        pack,
        confirmation,
        expected_candidate,
        expected_core,
        require_paired_recovery,
    )
    .await?
    {
        Ok(review_continuation::SetupReview::Listing(listing)) => listing,
        Ok(review_continuation::SetupReview::RecoveredPublication) => {
            return Ok(Ok(SetupOutput::Decision(
                BootstrapActivationDecision::RecoveredPublication,
            )));
        }
        Ok(review_continuation::SetupReview::RecoveredRegisteredListing { source_additions }) => {
            return Ok(Ok(SetupOutput::RecoveredRegisteredListing {
                source_additions,
            }));
        }
        Err(error) => return Ok(Err(error)),
    };
    if !decide {
        let listing_bytes = listing.encode_guest(pack.input_budget)?;
        if !with_candidate {
            return Ok(Ok(SetupOutput::Listing(listing_bytes)));
        }
        #[cfg(unix)]
        {
            let confirmation = listing::review_required_confirmation(&listing)?;
            let identity = review
                .actual
                .resolver_identity
                .as_ref()
                .context("Setup candidate resolver identity missing")?;
            let construct = if is_registered_publication(review, &confirmation)? {
                crate::original_authority::registered_activation_candidate_from_confirmation
            } else {
                crate::original_authority::activation_candidate_from_confirmation
            };
            let candidate = construct(
                &confirmation,
                &identity.lock,
                &identity.definition,
                pack.input_budget,
            )?;
            let candidate = candidate.encode_guest(pack.input_budget)?;
            return Ok(Ok(SetupOutput::ListingWithCandidate(
                listing_bytes,
                candidate,
            )));
        }
        #[cfg(not(unix))]
        {
            bail!("native Setup candidate handoff is unavailable on this platform");
        }
    }
    let recommended = denied::field(&listing, "recommended_default_profile")?;
    let confirmation = denied::field(&recommended, "confirmation")?;
    drop((recommended, listing));
    let authority = review
        .actual
        .resolver_authority
        .as_ref()
        .context("activation candidate Authority snapshot missing")?;
    let reviewed = activation_decision::Reviewed {
        confirmation: &confirmation,
        bundle_digest: authority.bundle_lock_digest(),
        identity: review
            .actual
            .resolver_identity
            .as_ref()
            .context("activation candidate resolver identity missing")?,
    };
    match activation_decision::run(pack, None, Some(reviewed)).await? {
        Ok(Decision::Continue) => bail!("activation match requested another listing"),
        Ok(Decision::Rejected(response)) => Ok(Ok(SetupOutput::Decision(
            BootstrapActivationDecision::Rejected(response),
        ))),
        Ok(Decision::Matched(candidate, resolved)) => {
            if confirmed {
                #[cfg(unix)]
                {
                    let registered = is_registered_publication(review, candidate.confirmation())?;
                    if let Some(expected) = expected_candidate {
                        let actual = if registered {
                            crate::original_authority::registered_activation_candidate_from_confirmation(
                                candidate.confirmation(),
                                candidate.lock_digest(),
                                candidate.definition_digest(),
                                pack.input_budget,
                            )?
                        } else {
                            crate::original_authority::activation_candidate(
                                &candidate,
                                pack.input_budget,
                            )?
                        };
                        if !actual.eq_guest(expected, pack.input_budget)? {
                            bail!("Setup publication candidate changed after display");
                        }
                    }
                    if registered
                        && let Err(error) = review
                            .read
                            .verify_confirmed(&pack.work.get().source, pack.cancellation)
                    {
                        return Ok(Err(crate::bootstrap_review::original_failure(error)));
                    }
                    if !registered
                        && candidate
                            .confirmation()
                            .get_key("pack_pin_predecessor")
                            .is_some()
                    {
                        return Ok(Err(crate::BootstrapReviewFailure::NotBound(
                            crate::BootstrapReviewReachpoint::ActiveCandidateAuthorityNotBound,
                        )));
                    }
                    let source = if registered {
                        catalog::publication::verify_registered(review, pack, &candidate).await?
                    } else {
                        catalog::publication::verify(review, pack, &candidate).await?
                    };
                    let source_profile = match source {
                        Ok(source) => source,
                        Err(error) => return Ok(Err(error)),
                    };
                    let work = pack.work.get();
                    let schemas = work
                        .profile_schemas
                        .context("confirmed Setup record schemas are missing")?;
                    let activation = crate::original_authority::SetupPublication {
                        candidate: &candidate,
                        expected_core,
                        resolved: &resolved,
                        source_profile: &source_profile,
                        loader: &work.catalog,
                        schemas,
                    };
                    let outcome = if registered {
                        review
                            .read
                            .activate_registered(
                                &work.source,
                                pack.cancellation,
                                pack.input_budget,
                                crate::original_authority::RegisteredPublication {
                                    activation,
                                    include_source_additions: review.include_source_additions,
                                },
                            )
                            .await
                    } else {
                        review
                            .read
                            .activate_initial(
                                &work.source,
                                pack.cancellation,
                                pack.input_budget,
                                activation,
                            )
                            .await
                    };
                    return Ok(outcome
                        .map(|()| SetupOutput::Decision(BootstrapActivationDecision::Published))
                        .map_err(crate::bootstrap_review::original_failure));
                }
                #[cfg(not(unix))]
                bail!("confirmed Setup has no native publication lock");
            }
            Ok(Ok(SetupOutput::Decision(
                BootstrapActivationDecision::Matched(candidate, resolved),
            )))
        }
        Err(error) => Ok(Err(error)),
    }
}

#[cfg(unix)]
fn is_registered_publication(
    review: &crate::bootstrap_review::Review,
    confirmation: &CoreValue,
) -> Result<bool> {
    let Some((candidate, _)) = review.actual.registered_candidate.as_ref() else {
        return Ok(false);
    };
    let registered = denied::field(candidate, "profile_id")?;
    let presented = denied::field(confirmation, "profile_id")?;
    if registered.as_str().is_none() || registered.as_str() != presented.as_str() {
        bail!("registered Setup publication Profile differs from the resolved candidate");
    }
    Ok(true)
}

impl<S: BootstrapInputOwner> ReviewPackBorrow<'_, S> {
    async fn string_call_in_phase(
        &mut self,
        slot: usize,
        input: &CoreBuffer,
        phase: u8,
    ) -> Result<std::result::Result<CoreBuffer, NativeDataError>> {
        // These private frames are constructed by their own Review caller.
        // The ordinary DATA describe API cannot select these operations.
        if slot == CATALOG_LOAD_SLOT {
            let frame = CoreValue::parse_guest(input.as_bytes(), self.input_budget)?;
            let format = frame.get_key("format");
            if !matches!(
                (phase, format.as_ref().and_then(CoreValue::as_str)),
                (CATALOG_LOAD, Some("io.tobkiri.native-call.v1"))
                    | (
                        BOOTSTRAP_PUBLICATION_REREAD,
                        Some(catalog::PUBLICATION_REREAD_REQUEST)
                    )
            ) {
                bail!("catalog load is outside the fixed Review reachpoint");
            }
        }
        if slot == RESOLVE_PROFILE_SLOT {
            let frame = CoreValue::parse_guest(input.as_bytes(), self.input_budget)?;
            let format = frame.get_key("format");
            if !matches!(
                (phase, format.as_ref().and_then(CoreValue::as_str)),
                (RESOLVE_PROFILE, Some(resolver_edges::RESOLVE_REQUEST))
                    | (
                        RESOLVE_LEGACY_PROFILE,
                        Some(catalog::LEGACY_RESOLVE_REQUEST)
                    )
            ) {
                bail!("Profile resolution is outside the fixed Review reachpoint");
            }
        }
        if slot == BOOTSTRAP_PREVIEW_SLOT
            && matches!(
                phase,
                BOOTSTRAP_REGISTERED_CATALOG | BOOTSTRAP_REGISTERED_PACKS
            )
        {
            let frame = CoreValue::parse_guest(input.as_bytes(), self.input_budget)?;
            let expected = if phase == BOOTSTRAP_REGISTERED_PACKS {
                catalog::REGISTERED_PACKS_REQUEST
            } else {
                catalog::REGISTERED_CATALOG_REQUEST
            };
            if frame.get_key("format").as_ref().and_then(CoreValue::as_str) != Some(expected) {
                bail!("registered catalog is outside the fixed Review reachpoint");
            }
        }
        if slot == 2 {
            match CoreValue::parse_guest(input.as_bytes(), self.input_budget) {
                Ok(frame) => match frame.get_key("format").as_ref().and_then(CoreValue::as_str) {
                    Some(
                        "io.tobkiri.native-catalog-manifest-parse.v1"
                        | "io.tobkiri.native-catalog-manifest-stream.v1",
                    ) if phase != CATALOG_PARSE => {
                        bail!("manifest parse is outside the fixed Review reachpoint");
                    }
                    Some("io.tobkiri.native-resolver-source-lookup.v1")
                        if phase != RESOLVER_SOURCE_LOOKUP =>
                    {
                        bail!("source Profile lookup is outside the fixed Review reachpoint");
                    }
                    Some(catalog::BOOTSTRAP_TEMPLATE_REQUEST)
                        if phase != BOOTSTRAP_TEMPLATE_LOOKUP =>
                    {
                        bail!("bootstrap template lookup is outside the fixed Review reachpoint");
                    }
                    Some(catalog::ADMITTED_CLOSURE_REQUEST)
                        if phase != BOOTSTRAP_ADMITTED_CLOSURE_STEP =>
                    {
                        bail!(
                            "admitted Pack closure lookup is outside the fixed Review reachpoint"
                        );
                    }
                    Some(catalog::RECOVERY_FINISHED_REQUEST)
                        if phase != BOOTSTRAP_RECOVERY_FINISHED =>
                    {
                        bail!("recovery completion is outside the fixed Review reachpoint");
                    }
                    Some(catalog::PUBLICATION_HOST_START_REQUEST)
                        if phase != BOOTSTRAP_PUBLICATION_HOST_START =>
                    {
                        bail!("publication Host catalog is outside the fixed Review reachpoint");
                    }
                    Some(catalog::PUBLICATION_SOURCE_REQUEST)
                        if phase != BOOTSTRAP_PUBLICATION_SOURCE =>
                    {
                        bail!("publication source lookup is outside the fixed Review reachpoint");
                    }
                    Some(resolver_edges::STATIC_REQUEST) if phase != RESOLVER_STATIC_EDGES => {
                        bail!("static Profile edges are outside the fixed Review reachpoint");
                    }
                    Some(resolver_edges::DYNAMIC_REQUEST) if phase != RESOLVER_DYNAMIC_EDGES => {
                        bail!("dynamic Profile edges are outside the fixed Review reachpoint");
                    }
                    Some(resolver_edges::VERIFIED_ARTIFACTS_REQUEST)
                        if phase != RESOLVER_VERIFIED_ARTIFACTS =>
                    {
                        bail!("verified Profile artifacts are outside the fixed Review reachpoint");
                    }
                    Some(predecessor::SOURCE_REQUEST) if phase != BOOTSTRAP_PREDECESSOR_SOURCE => {
                        bail!("predecessor source lookup is outside the fixed Review reachpoint");
                    }
                    Some(predecessor::INACTIVE_REQUEST) if phase != BOOTSTRAP_INACTIVE_SOURCE => {
                        bail!("inactive predecessor source is outside the fixed Review reachpoint");
                    }
                    Some(predecessor::EQUALITY_REQUEST) if phase != BOOTSTRAP_INACTIVE_EQUALITY => {
                        bail!(
                            "inactive definition equality is outside the fixed Review reachpoint"
                        );
                    }
                    _ => {}
                },
                Err(tobkiri_canon::AllocationError::Invalid) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if matches!(
            slot,
            BOOTSTRAP_CONFIRMATION_SLOT
                | BOOTSTRAP_PREVIEW_SLOT
                | BOOTSTRAP_LISTING_SLOT
                | BOOTSTRAP_ACTIVATION_DECISION_SLOT
        ) && !matches!(
            (slot, phase),
            (BOOTSTRAP_CONFIRMATION_SLOT, BOOTSTRAP_CONFIRMATION)
                | (
                    BOOTSTRAP_PREVIEW_SLOT,
                    BOOTSTRAP_PREVIEW
                        | BOOTSTRAP_RECOVERY_CATALOG
                        | BOOTSTRAP_REGISTERED_CATALOG
                        | BOOTSTRAP_REGISTERED_PACKS
                )
                | (BOOTSTRAP_LISTING_SLOT, BOOTSTRAP_LISTING)
                | (
                    BOOTSTRAP_ACTIVATION_DECISION_SLOT,
                    BOOTSTRAP_ACTIVATION_PREFLIGHT | BOOTSTRAP_ACTIVATION_MATCH
                )
        ) {
            bail!("bootstrap presentation is outside the fixed Review reachpoint");
        }
        if self.work.get().phase.load(Ordering::Acquire) != phase {
            bail!("native bootstrap is not initialized");
        }
        if self.call_pending.is_some() {
            bail!("prior actual call result is still pending cleanup");
        }
        if let Err(original) = self.work.get().source.check_live() {
            return Err(self.retire_failure(original.into()).await);
        }
        let program = self
            .program
            .as_mut()
            .context("native bootstrap was retired")?;
        #[cfg(all(
            test,
            feature = "bootstrap-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        let first_catalog = (slot, phase) == (CATALOG_LOAD_SLOT, CATALOG_LOAD)
            && self
                .work
                .get()
                .ci_fuel
                .before_first_catalog_export
                .set(fuel_ci::Boundary::sample(
                    &self.work.get().invocation,
                    program.fuel_remaining().ok(),
                ))
                .is_ok();
        let result = program.invoke(slot, Some(input)).await;
        #[cfg(all(
            test,
            feature = "bootstrap-ci",
            target_os = "macos",
            target_arch = "aarch64"
        ))]
        if first_catalog {
            // Copy the invocation's observation before the outer adapter retires
            // its program. This remains valid after a trap destroys the Store.
            let _ = self.work.get().ci_fuel.after_first_catalog_export.set(
                fuel_ci::CallReturn::sample(&self.work.get().invocation, program.observation()),
            );
        }
        match result {
            Ok(result) => *self.call_pending = Some(result),
            Err(original) => return Err(self.retire_failure(original).await),
        }
        if let Err(original) = self.work.get().source.check_live() {
            return Err(self.retire_failure(original.into()).await);
        }
        match self.call_pending.take().expect("actual completed call") {
            Ok(NativeDataValue::String(value)) => Ok(Ok(value)),
            Err(error) => Ok(Err(error)),
            Ok(NativeDataValue::Unit) => Err(self
                .retire_failure(anyhow::anyhow!(
                    "native method returned a non-string envelope"
                ))
                .await),
        }
    }

    async fn retire_failure(&mut self, original: anyhow::Error) -> anyhow::Error {
        #[cfg(debug_assertions)]
        let rejected_identity_view = self
            .identity_pending
            .as_ref()
            .is_some_and(identity_observation::IdentityCallCustody::view_rejected);
        #[cfg(debug_assertions)]
        if rejected_identity_view {
            self.identity_pending
                .as_ref()
                .expect("rejected getter custody")
                .assert_rejected_outputs_live();
        }
        #[cfg(debug_assertions)]
        let rejected_factory_view = self
            .denied_pending
            .as_ref()
            .is_some_and(denied::DeniedCallCustody::view_rejected);
        #[cfg(debug_assertions)]
        if rejected_factory_view {
            self.denied_pending
                .as_ref()
                .expect("rejected factory custody")
                .assert_rejected_outputs_live();
        }
        #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
        if let Some(program) = self.program.as_ref() {
            // NativeDataEntry has already sampled the real call before its
            // own retirement. Copy that sample before losing this program;
            // never query dead Store fuel or execute another guest call.
            let sample = CiRetiredCall::capture(
                self.work.get().phase.load(Ordering::Acquire),
                program.observation(),
            );
            // Nested error propagation must not replace the first available
            // sample with a closed phase or an invented unavailable/zero fuel.
            let _ = self.work.get().ci_retired_call.set(sample);
        }
        self.work.get().phase.store(CLOSED, Ordering::Release);
        if let Some(mut program) = self.program.take() {
            program.retire();
            #[cfg(debug_assertions)]
            if rejected_factory_view {
                assert!(
                    program.observation().store_retired,
                    "rejected factory Store was not physically retired"
                );
            }
            #[cfg(debug_assertions)]
            if rejected_identity_view {
                assert!(
                    program.observation().store_retired,
                    "rejected getter Store was not physically retired"
                );
            }
        }
        let outcome = match self.io.retire_and_wait().await {
            Ok(()) => original,
            Err(cleanup) => BootstrapCleanupFailure {
                original,
                cleanup: cleanup.into(),
            }
            .into(),
        };
        #[cfg(debug_assertions)]
        if rejected_factory_view {
            self.denied_pending
                .as_ref()
                .expect("rejected factory custody survived IO wait")
                .assert_rejected_outputs_live();
        }
        if !self.defer_pending_drop {
            drop(self.denied_pending.take());
        }
        #[cfg(debug_assertions)]
        if rejected_identity_view {
            self.identity_pending
                .as_ref()
                .expect("rejected getter custody survived IO wait")
                .assert_rejected_outputs_live();
        }
        if !self.defer_pending_drop {
            drop(self.identity_pending.take());
            drop(self.call_pending.take());
        }
        outcome
    }
}

fn initialization_failure<S>(
    work: &Work<S>,
    observation: Option<tobkiri_wasm::NativeDataObservation>,
    original: anyhow::Error,
) -> anyhow::Error {
    crate::OriginalInitializationFailure {
        original,
        diagnostic: work.init_diagnostic.get().cloned(),
        trace: work.init_trace.snapshot(),
        observation,
        capacity: work.invocation.capacity_snapshot().ok(),
        elapsed_micros: work.invocation.started_at().elapsed().as_micros(),
        deadline: work.invocation.deadline().ok(),
    }
    .into()
}

#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_actual_ci.rs"]
mod actual_ci;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_catalog_actual_ci.rs"]
mod catalog_actual_ci;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_catalog_parity_actual_ci.rs"]
mod catalog_parity_actual_ci;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_denied_actual_ci.rs"]
mod denied_actual_ci;
#[cfg(all(test, target_os = "macos"))]
#[path = "bootstrap_domain_cleanup_tests.rs"]
mod domain_cleanup_tests;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_fuel_ci.rs"]
mod fuel_ci;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_identity_actual_ci.rs"]
mod identity_actual_ci;
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "bootstrap_policy_tests.rs"]
mod policy_tests;
#[cfg(all(
    test,
    feature = "bootstrap-ci",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "bootstrap_review_identity_actual_ci.rs"]
mod review_identity_actual_ci;
impl<S: BootstrapInputOwner> Drop for NativeBootstrap<S> {
    fn drop(&mut self) {
        self.work.get().phase.store(CLOSED, Ordering::Release);
        if let Some(mut program) = self.program.take() {
            program.retire();
        }
        self.io.retire();
        // Any actual worker/monitor retains source and funding via inspect_retaining.
    }
}

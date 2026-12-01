//! Startup-only registration derived from one frozen compiler result.
//! Registration pins descriptors and endpoints, and carries no FlowRun permit.
//! Local registration tokens retire on failure before the factory publishes.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
};
use tobkiri_canon::{ControlHandle, Digest};
use tobkiri_gate::{
    ActiveFrameVerifier, CompiledCallDescriptor, CompiledCodeOwner, CompiledNodeKind, ControlKind,
    ControlReservation, FlowEndpointRegistration, FrozenFlowTarget, GateEngine, GateError,
};
use tobkiri_profile::{CallNodeKind, CodeOwner, CompiledProfile};

use super::{
    CoreProviderAuthority, CoreVerifier, FactoryAuth, FactoryRegistrations, MAX_FLOW_KEY, denied,
    funded_handle, try_owned_string,
};
use crate::{CoreError, funded_arc::FundedWeak};

fn descriptor_build_bytes(compiled: &CompiledProfile) -> Result<usize, GateError> {
    let count = compiled
        .flows
        .values()
        .try_fold(0usize, |total, flow| {
            total.checked_add(flow.call_witnesses.len())
        })
        .ok_or(GateError::Unavailable)?;
    if count > 65_536 {
        return Err(GateError::Limit("compiled descriptor count".into()));
    }
    let mut bytes = std::mem::size_of::<BTreeMap<Digest, CompiledCallDescriptor>>()
        .checked_add(count.checked_mul(256).ok_or(GateError::Unavailable)?)
        .ok_or(GateError::Unavailable)?;
    for (flow_key, flow) in &compiled.flows {
        for witness in flow.call_witnesses.values() {
            let owner_bytes = match witness.owner() {
                CodeOwner::Pack { id, .. } => id.clone_storage_bytes(),
                CodeOwner::User => 0,
            };
            let mut item = std::mem::size_of::<(Digest, CompiledCallDescriptor)>()
                .checked_add(owner_bytes)
                .and_then(|n| n.checked_add(flow_key.len()))
                .and_then(|n| n.checked_add(witness.key().node.len()))
                .and_then(|n| n.checked_add(witness.shape().clone_storage_bytes()))
                .and_then(|n| n.checked_add(witness.op().clone_storage_bytes()))
                .and_then(|n| n.checked_add(128))
                .ok_or(GateError::Unavailable)?;
            for target in witness.targets() {
                item = item
                    .checked_add(std::mem::size_of::<tobkiri_gate::FrozenPortTarget>())
                    .and_then(|n| n.checked_add(target.pack.clone_storage_bytes()))
                    .and_then(|n| n.checked_add(target.provided.clone_storage_bytes()))
                    .and_then(|n| n.checked_add(64))
                    .ok_or(GateError::Unavailable)?;
            }
            bytes = bytes.checked_add(item).ok_or(GateError::Unavailable)?;
        }
    }
    Ok(bytes)
}

fn build_compiled_descriptors(
    compiled: &CompiledProfile,
) -> Result<BTreeMap<Digest, CompiledCallDescriptor>, GateError> {
    let mut descriptors = BTreeMap::new();
    for (flow_key, flow) in &compiled.flows {
        for (key, witness) in &flow.call_witnesses {
            let owner = match witness.owner() {
                CodeOwner::Pack { id, hash } => CompiledCodeOwner::Pack {
                    pack: id.clone(),
                    hash: hash.clone(),
                },
                CodeOwner::User => CompiledCodeOwner::User {
                    profile_ast: witness.ast_hash().clone(),
                },
            };
            let kind = match key.kind {
                CallNodeKind::Call => CompiledNodeKind::StepCall,
                CallNodeKind::StreamEmit => CompiledNodeKind::FixedStreamEmit,
            };
            let targets = witness
                .targets()
                .iter()
                .map(|target| tobkiri_gate::FrozenPortTarget {
                    pack: target.pack.clone(),
                    hash: target.hash.clone(),
                    provided: target.provided.clone(),
                })
                .collect::<BTreeSet<_>>();
            let descriptor = CompiledCallDescriptor {
                id: witness.id().clone(),
                ast_hash: witness.ast_hash().clone(),
                owner,
                revision: witness.profile_revision().clone(),
                flow: flow_key.clone(),
                node: key.node.clone(),
                kind,
                shape: witness.shape().clone(),
                op: witness.op().clone(),
                targets,
            };
            if descriptors
                .insert(witness.id().clone(), descriptor)
                .is_some()
            {
                return Err(denied("duplicate compiled witness identity"));
            }
        }
    }
    Ok(descriptors)
}

/// Register the exact manifest Flow catalog before input routes or execution
/// admission can refer to it. Endpoints come only from the one canonical
/// compiler result; they are independent of ordinary `ports.provides` and
/// carry no FlowRun authority.
pub(crate) fn register_flow_endpoints(
    compiled: &CompiledProfile,
    gate: &GateEngine,
) -> Result<FlowEndpointRegistration, CoreError> {
    if compiled.flows.len() > 65_536 {
        return Err(CoreError::Gate(GateError::Limit(
            "frozen Flow endpoint count".into(),
        )));
    }
    let temporary_bytes = flow_endpoint_build_bytes(compiled)?;
    let _temporary = gate.control().reserve(
        ControlKind::Catalog,
        u64::try_from(temporary_bytes).map_err(|_| GateError::Unavailable)?,
    )?;
    let mut endpoints = Vec::new();
    endpoints
        .try_reserve_exact(compiled.flows.len())
        .map_err(|_| GateError::Unavailable)?;
    for (key, flow) in &compiled.flows {
        let implements = flow
            .document
            .implements
            .as_ref()
            .ok_or_else(|| CoreError::Gate(denied("frozen Flow has no implements endpoint")))?;
        let input_view = &flow.document.trigger.input;
        let view = compiled.views.get(input_view).ok_or_else(|| {
            CoreError::Gate(denied("Flow trigger input has no exact verified ShapeDef"))
        })?;
        if key.is_empty()
            || key.len() > MAX_FLOW_KEY
            || !compiled
                .profile
                .packs
                .iter()
                .any(|pin| pin.id == flow.owner && pin.sha256 == flow.hash)
        {
            return Err(CoreError::Gate(denied(
                "Flow endpoint differs from its canonical pinned catalog entry",
            )));
        }
        let ast = crate::profiles::strict_bytes(&flow.document)?;
        let flow_ast = Digest::hash(&ast);
        let signature = crate::profiles::strict_bytes(&(
            "tobkiri-flow-entry-signature-v1",
            input_view,
            &view.wit,
        ))?;
        endpoints.push(FrozenFlowTarget {
            profile: compiled
                .profile
                .id
                .try_clone_precharged()
                .map_err(|_| GateError::Unavailable)?,
            revision: compiled.plan_digest.clone(),
            owner: flow
                .owner
                .try_clone_precharged()
                .map_err(|_| GateError::Unavailable)?,
            owner_hash: flow.hash.clone(),
            flow_key: try_owned_string(key).map_err(|_| GateError::Unavailable)?,
            flow_ast,
            plan_digest: flow.plan_digest.clone(),
            implements: implements
                .try_clone_precharged()
                .map_err(|_| GateError::Unavailable)?,
            input_view: input_view
                .try_clone_precharged()
                .map_err(|_| GateError::Unavailable)?,
            entry_signature: Digest::hash(&signature),
        });
    }
    Ok(gate.register_flow_endpoints(&compiled.profile.id, &compiled.plan_digest, endpoints)?)
}

/// Count serialized source without materializing it, then reserve a generous
/// bound before strict canonicalization builds the temporary tree and bytes.
/// This is native Core catalog bookkeeping, not guest allocation authority.
pub(super) fn flow_endpoint_build_bytes(compiled: &CompiledProfile) -> Result<usize, CoreError> {
    // An empty Flow catalog is valid for a utility-only Profile. Its
    // temporary Vec still has fixed native control metadata; do not submit a
    // zero-byte reservation (which CoreControl correctly rejects).
    let mut total = std::mem::size_of::<FrozenFlowTarget>()
        .checked_mul(compiled.flows.len())
        .and_then(|bytes| bytes.checked_add(std::mem::size_of::<Vec<FrozenFlowTarget>>()))
        .ok_or(GateError::Unavailable)?;
    for (key, flow) in &compiled.flows {
        let mut flow_count = JsonByteCount::default();
        serde_json::to_writer(&mut flow_count, &flow.document)?;
        let view = compiled
            .views
            .get(&flow.document.trigger.input)
            .ok_or_else(|| CoreError::Gate(denied("Flow input view is not verified")))?;
        let mut signature_count = JsonByteCount::default();
        serde_json::to_writer(
            &mut signature_count,
            &(
                "tobkiri-flow-entry-signature-v1",
                &flow.document.trigger.input,
                &view.wit,
            ),
        )?;
        let source_bytes = flow_count
            .0
            .checked_add(signature_count.0)
            .and_then(|bytes| bytes.checked_add(key.len()))
            .and_then(|bytes| bytes.checked_add(flow.owner.clone_storage_bytes()))
            .and_then(|bytes| bytes.checked_add(flow.document.trigger.input.clone_storage_bytes()))
            .and_then(|bytes| {
                bytes.checked_add(flow.document.implements.as_ref()?.clone_storage_bytes())
            })
            .ok_or(GateError::Unavailable)?;
        total = total
            .checked_add(source_bytes.checked_mul(32).ok_or(GateError::Unavailable)?)
            .ok_or(GateError::Unavailable)?;
    }
    Ok(total)
}

#[derive(Default)]
struct JsonByteCount(usize);
impl std::io::Write for JsonByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("JSON size overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn build_provider_authority(
    compiled: Arc<CompiledProfile>,
    gate: Arc<GateEngine>,
    identity: Digest,
    notifications: FundedWeak<crate::ui_operation_delivery::UiDeliveryAnchor>,
) -> Result<ControlHandle<CoreProviderAuthority>, GateError> {
    let control = gate.control().clone();
    let catalog = funded_handle(&control, ControlKind::Catalog, 0, compiled.clone())?;
    let auth = funded_handle(
        &control,
        ControlKind::Registration,
        // The bounded Weak index can retain one empty leaf after its last
        // entry releases its reservation. Fund that leaf for Auth's lifetime.
        // Rust 1.94's 11-KV leaf for these key/value types is <=512 bytes.
        512,
        FactoryAuth {
            identity: identity.clone(),
            compiled: catalog,
            closing: AtomicBool::new(false),
            activation: AtomicU64::new(1),
            admission: Mutex::new(()),
            native_preparations: Mutex::new(BTreeMap::new()),
            ui_preparations: Mutex::new(BTreeMap::new()),
            user_preparations: Mutex::new(BTreeMap::new()),
            live_provider_frames: Mutex::new(BTreeMap::new()),
            cleanup_operations: Mutex::new(BTreeMap::new()),
            cleanup_request: Mutex::new(None),
            notifications,
        },
    )?;

    // Temporary descriptor storage is bounded before constructing the map.
    // Gate takes its own retained reservation when publishing the exact
    // factory-bound authority; this temporary reservation covers preparation.
    let build_reservation = control.reserve(
        ControlKind::Catalog,
        u64::try_from(descriptor_build_bytes(compiled.as_ref())?)
            .map_err(|_| GateError::Unavailable)?,
    )?;
    let descriptors = build_compiled_descriptors(compiled.as_ref())?;
    let calls = gate.register_compiled_calls(
        &identity,
        &compiled.profile.id,
        &compiled.plan_digest,
        descriptors,
    )?;
    drop(build_reservation);
    let flow_endpoints =
        register_flow_endpoints(compiled.as_ref(), &gate).map_err(|error| match error {
            CoreError::Gate(error) => error,
            _ => GateError::Unavailable,
        })?;

    let verifier = funded_handle(
        &control,
        ControlKind::Registration,
        0,
        CoreVerifier { auth: auth.clone() },
    )?;
    let verifier = verifier.project(|verifier| verifier as &dyn ActiveFrameVerifier);
    let registration_bytes = GateEngine::frame_verifier_registration_storage_bytes::<
        ControlReservation,
    >(&compiled.profile.id)
    .map_err(|_| GateError::Unavailable)?;
    let registration = gate.register_frame_verifier_precharged(
        &compiled.profile.id,
        &compiled.plan_digest,
        verifier,
        control.reserve(
            ControlKind::Registration,
            u64::try_from(registration_bytes).map_err(|_| GateError::Unavailable)?,
        )?,
    )?;

    funded_handle(
        &control,
        ControlKind::Registration,
        0,
        CoreProviderAuthority {
            auth,
            gate,
            control: control.clone(),
            registrations: FactoryRegistrations {
                frame: Mutex::new(Some(registration)),
                calls: Mutex::new(Some(calls)),
                flow_endpoints: Mutex::new(Some(flow_endpoints)),
            },
        },
    )
}

use super::{
    registration::{flow_endpoint_build_bytes, register_flow_endpoints},
    *,
};

use tobkiri_canon::ids::ProfileId;
use tobkiri_gate::{CoreControlError, CoreControlLimits, PermissionSet};

struct NoPrompt;
#[async_trait::async_trait]
impl tobkiri_gate::TrustedPrompt for NoPrompt {
    async fn prompt_approval(
        &self,
        _: tobkiri_gate::ApprovalPrompt,
    ) -> tobkiri_gate::ApprovalAnswer {
        panic!("catalog registration must not request execution approval")
    }
}

fn utility_only_profile() -> CompiledProfile {
    let profile = tobkiri_profile::Profile {
        format: "tobkiri.profile/1".into(),
        id: ProfileId::parse("utility-only-catalog").unwrap(),
        name: "utility only".into(),
        packs: Vec::new(),
        publishers: BTreeMap::new(),
        ceiling: PermissionSet {
            wasm: tobkiri_gate::ResourceLimits {
                fuel_per_call: 100_000,
                memory_mib: 16,
                wall_ms: 1000,
                table_elements: 1024,
                output_bytes: 1024,
            },
            loops: tobkiri_gate::LoopLimits {
                max_iterations: 1,
                max_wall_ms: 1000,
                max_cost_units: 1,
            },
            ..Default::default()
        },
        user_permissions: None,
        pack_limits: BTreeMap::new(),
        bindings: BTreeMap::new(),
        provider_bindings: BTreeMap::new(),
        overlay_order: Vec::new(),
        user_overlays: Vec::new(),
        startup: tobkiri_profile::Startup {
            inputs: Vec::new(),
            ui: None,
        },
    };
    tobkiri_profile::compile(&profile, &[]).unwrap()
}

#[test]
fn frozen_flow_lookup_requires_exact_key_and_compiler_value() {
    let mut compiled = utility_only_profile();
    let owner = PackId::parse("local.fixture").unwrap();
    let flow = ResolvedFlow {
        owner,
        hash: PackHash::new(Digest::hash(b"fixture-pack")),
        document: tobkiri_profile::FlowDocument {
            format: "tobkiri.flow.v1".into(),
            id: "fixture".into(),
            implements: None,
            trigger: tobkiri_profile::Trigger {
                input: ShapeRef::parse("local.fixture.input@1.0").unwrap(),
            },
            loop_limits: "default".into(),
            steps: Vec::new(),
            on_error: Default::default(),
        },
        ordered_overlays: BTreeMap::new(),
        plan_digest: compiled.plan_digest.clone(),
        call_witnesses: BTreeMap::new(),
    };
    for key in ["fixture:primary", "fixture:secondary"] {
        compiled.flows.insert(key.into(), flow.clone());
    }
    let frozen = &compiled.flows["fixture:primary"];
    assert!(is_frozen_flow(&compiled, "fixture:primary", frozen));
    assert!(!is_frozen_flow(&compiled, "fixture:secondary", frozen));
    assert!(!is_frozen_flow(&compiled, "fixture:missing", frozen));
    assert!(!is_frozen_flow(&compiled, "fixture:primary", &flow));
}

#[test]
fn utility_only_compiled_profile_registers_empty_flow_catalog_with_bounded_control() {
    let compiled = utility_only_profile();
    assert!(compiled.flows.is_empty());
    let directory = tempfile::tempdir().unwrap();
    let root = tobkiri_store::DataRoot::open(directory.path().canonicalize().unwrap()).unwrap();
    let approvals = Arc::new(tobkiri_store::Approvals::open(&root, &compiled.profile.id).unwrap());
    let audit = Arc::new(
        tobkiri_store::AuditLog::open(
            &root,
            &compiled.profile.id,
            tobkiri_store::AuditQuota::default(),
        )
        .unwrap(),
    );
    let control = CoreControl::default();
    let gate = GateEngine::new_with_control(
        approvals,
        audit,
        Arc::new(NoPrompt),
        Default::default(),
        control.clone(),
    );
    gate.register_operation_views(&compiled.profile.id, &compiled.plan_digest, BTreeMap::new())
        .unwrap();
    let baseline = control.usage();
    let registration = register_flow_endpoints(&compiled, &gate).unwrap();
    assert!(registration.endpoints().is_empty());
    assert_eq!(registration.profile(), &compiled.profile.id);
    assert_eq!(registration.revision(), &compiled.plan_digest);
    assert_eq!(
        control.usage().count(ControlKind::Catalog),
        baseline.count(ControlKind::Catalog) + 1,
        "the temporary build reservation must retire, leaving only the retained catalog"
    );
    drop(registration);
    assert_eq!(control.usage().bytes, baseline.bytes);
    assert_eq!(
        control.usage().count(ControlKind::Catalog),
        baseline.count(ControlKind::Catalog)
    );
}

#[test]
fn empty_catalog_reservation_still_obeys_byte_cap_and_rejects_raw_zero() {
    let bytes = u64::try_from(flow_endpoint_build_bytes(&utility_only_profile()).unwrap()).unwrap();
    assert_eq!(bytes, std::mem::size_of::<Vec<FrozenFlowTarget>>() as u64);
    let control = CoreControl::new(CoreControlLimits {
        total_bytes: bytes - 1,
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        control.reserve(ControlKind::Catalog, bytes),
        Err(CoreControlError::Limit)
    ));
    assert!(matches!(
        control.reserve(ControlKind::Catalog, 0),
        Err(CoreControlError::Invalid)
    ));
    assert_eq!(control.usage().bytes, 0);
    assert_eq!(control.usage().count(ControlKind::Catalog), 0);
}

// Included inside the existing selector tests to share their synthetic records.

fn select_model_access_publication(fixture: &Value) -> Result<Option<[OriginalRoutePin; 3]>> {
    let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
    let [profile, lock, plan] = parse_records(fixture, &budget);
    select_model_access_publication_records((&profile, &lock, &plan), &budget)
}

fn model_access_publication_fixture() -> (Value, [usize; 2]) {
    let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
    let mut fixture = records();
    let release: Value = serde_json::from_str(include_str!(
        "../../../tobkiri_runtime/ecosystem/rumi_provider_registry_pack/executables.v4.json"
    ))
    .unwrap();
    let mut rows = [0; 2];
    for (index, route) in [&MODEL_ACCESS_PREPARE, &MODEL_ACCESS_EXECUTE]
        .into_iter()
        .enumerate()
    {
        let variants: Vec<_> = release["variants"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|variant| variant["variant_id"] == route.variant)
            .collect();
        assert_eq!(variants.len(), 1);
        let variant = variants[0];
        assert_eq!(variant["function_id"], route.function);
        assert_eq!(variant["backend"], route.execution.backend);
        assert_eq!(variant["execution_kind"], route.execution.kind);
        assert_eq!(variant["runtime_abi"], RUNTIME_ABI);
        let operations = variant["operations"].as_array().unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0]["operation_id"], route.operation);
        assert_eq!(operations[0]["contract_id"], route.contract);
        add_fixture_grant_with_revision(
            &mut fixture,
            COORDINATOR.function,
            route,
            operations[0]["revision_digest"].as_str().unwrap(),
            &budget,
        );
        let row = fixture["plan"]["bindings"].as_array().unwrap().len() - 1;
        rows[index] = row;
        fixture["plan"]["bindings"][row]["function_principal"]["function_implementation_digest"] =
            variant["implementation_digest"].clone();
        fixture["plan"]["bindings"][row]["executable_catalog_digest"] =
            release["catalog_digest"].clone();
        let pin = fixture["lock"]["variant_pins"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|pin| pin["variant_id"] == route.variant)
            .unwrap();
        pin["executable_catalog_digest"] = release["catalog_digest"].clone();
    }
    set_grant_interactive_only(&mut fixture, rows[1]);
    (fixture, rows)
}

fn remove_model_access_publication_route(fixture: &mut Value, row: usize) {
    fixture["profile"]["requested_edges"]
        .as_array_mut()
        .unwrap()
        .remove(row);
    fixture["plan"]["bindings"]
        .as_array_mut()
        .unwrap()
        .remove(row);
}

#[test]
fn model_access_publication_selects_exact_release_prepare_and_interactive_execute() {
    let (fixture, _) = model_access_publication_fixture();
    let [coordinator, prepare, execute] =
        select_model_access_publication(&fixture).unwrap().unwrap();
    assert_eq!(coordinator.caller_function_id(), "shell.tauri.default");
    assert_eq!(coordinator.function_id(), COORDINATOR.function);
    for (pin, route) in [
        (&prepare, &MODEL_ACCESS_PREPARE),
        (&execute, &MODEL_ACCESS_EXECUTE),
    ] {
        assert_eq!(pin.caller_function_id(), coordinator.function_id());
        assert_eq!(pin.function_id(), route.function);
        assert_eq!(pin.operation_id(), route.operation);
        assert_eq!(pin.contract_id(), route.contract);
        assert_eq!(pin.variant_id(), route.variant);
        assert_eq!(pin.backend(), PYTHON_HOST.backend);
        assert_eq!(pin.execution_kind(), PYTHON_HOST.kind);
        assert_eq!(pin.domain_kind(), PYTHON_HOST.domain);
        assert_eq!(
            pin.function_implementation_digest(),
            "sha256:521a0295196a204d1b016924b08ee3602d1979efe092ceba8fb24157d7de5662"
        );
        assert_eq!(
            pin.contract_revision_digest(),
            "sha256:f4d8e87f748eee562a010984e56839084ac012ad6bd7ceec5f55f2e30bf6adb9"
        );
    }
    // This synthetic coherence fixture uses actual release function/catalog
    // pins; it does not replace independent signed Bundle verification.
    assert_eq!(prepare.artifact_digest(), execute.artifact_digest());
    assert_eq!(
        prepare.executable_catalog_digest(),
        execute.executable_catalog_digest()
    );
}

#[test]
fn model_access_publication_requires_prepare_and_execute_independently_of_read_grants() {
    assert!(select_model_access_publication(&records())
        .unwrap()
        .is_none());
    let (fixture, [prepare_row, execute_row]) = model_access_publication_fixture();
    let mut prepare_only = fixture.clone();
    remove_model_access_publication_route(&mut prepare_only, execute_row);
    assert!(select_model_access_effect(&prepare_only).unwrap().is_some());
    assert!(select_model_access_publication(&prepare_only)
        .unwrap()
        .is_none());
    let mut execute_only = fixture;
    remove_model_access_publication_route(&mut execute_only, prepare_row);
    assert!(select_model_access_publication(&execute_only)
        .unwrap()
        .is_none());
    let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
    for route in [&MODEL_ACCESS_READ, &MODEL_ACCESS_CATALOG] {
        add_fixture_grant(&mut execute_only, "shell.tauri.default", route, &budget);
    }
    assert!(select_model_access_publication(&execute_only)
        .unwrap()
        .is_none());
    let (remote, _) = remote_provider_publication_fixture();
    assert!(select_remote_provider_publication(&remote)
        .unwrap()
        .is_some());
    assert!(select_model_access_publication(&remote).unwrap().is_none());
}

#[test]
fn model_access_publication_rejects_missing_or_noninteractive_execute_modes() {
    let (fixture, [prepare_row, execute_row]) = model_access_publication_fixture();
    for mode in [Some("profile_grant"), None] {
        let mut changed = fixture.clone();
        for (document, rows) in [("profile", "requested_edges"), ("plan", "bindings")] {
            let binding = changed[document][rows][execute_row]
                .as_object_mut()
                .unwrap();
            if let Some(mode) = mode {
                binding.insert("authority_mode".into(), json!(mode));
            } else {
                binding.remove("authority_mode");
            }
        }
        assert!(select_model_access_publication(&changed).unwrap().is_none());
    }
    for row in [0, prepare_row] {
        let mut changed = fixture.clone();
        set_grant_interactive_only(&mut changed, row);
        assert!(select_model_access_publication(&changed).unwrap().is_none());
    }
    let mut inconsistent = fixture;
    inconsistent["plan"]["bindings"][execute_row]
        .as_object_mut()
        .unwrap()
        .remove("authority_mode");
    assert!(matches!(
        select_model_access_publication(&inconsistent),
        Err(Inconsistent(_))
    ));
}

#[test]
fn model_access_publication_rejects_changed_execute_target_variant_caller_and_scope() {
    let (fixture, [_, execute_row]) = model_access_publication_fixture();
    let mut target = fixture.clone();
    target["profile"]["requested_edges"][execute_row]["target_provider_id"] =
        json!(PROVIDER_EXECUTE.function);
    target["plan"]["bindings"][execute_row]["function_principal"]["function_id"] =
        json!(PROVIDER_EXECUTE.function);
    assert!(select_model_access_publication(&target).unwrap().is_none());
    let mut variant = fixture.clone();
    variant["plan"]["bindings"][execute_row]["variant_id"] = json!(MODEL_ACCESS_PREPARE.variant);
    assert!(select_model_access_publication(&variant).unwrap().is_none());
    variant["plan"]["bindings"][execute_row]["variant_id"] =
        json!("other.model-access.execute.python");
    assert!(matches!(
        select_model_access_publication(&variant),
        Err(Inconsistent(_))
    ));
    let mut caller = fixture.clone();
    caller["profile"]["requested_edges"][execute_row]["caller_function_id"] =
        json!("shell.tauri.default");
    caller["plan"]["bindings"][execute_row]["caller_function_id"] = json!("shell.tauri.default");
    assert!(select_model_access_publication(&caller).unwrap().is_none());
    let mut scope = fixture;
    scope["profile"]["requested_edges"][execute_row]["requested_scope_template"]["dimensions"]
        ["operation"] = json!([MODEL_ACCESS_PREPARE.operation]);
    let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
    sync_fixture_scope_digest(&mut scope, execute_row, &budget);
    assert!(select_model_access_publication(&scope).unwrap().is_none());
}

#[test]
fn model_access_publication_rejects_inconsistent_edges_and_non_desktop_shell() {
    let (fixture, [_, execute_row]) = model_access_publication_fixture();
    let mut missing = fixture.clone();
    missing["plan"]["bindings"]
        .as_array_mut()
        .unwrap()
        .remove(execute_row);
    assert!(matches!(
        select_model_access_publication(&missing),
        Err(Inconsistent(_))
    ));
    let mut duplicate = fixture.clone();
    duplicate["profile"]["requested_edges"]
        .as_array_mut()
        .unwrap()
        .push(fixture["profile"]["requested_edges"][execute_row].clone());
    assert!(matches!(
        select_model_access_publication(&duplicate),
        Err(Inconsistent(_))
    ));
    let mut shell = fixture;
    for document in ["profile", "lock", "plan"] {
        shell[document]["shell"]["pack_id"] = json!("other.shell");
    }
    assert!(select_model_access_publication(&shell).unwrap().is_none());
}

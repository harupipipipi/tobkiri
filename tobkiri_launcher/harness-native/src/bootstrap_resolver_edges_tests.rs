use super::*;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
struct Meter {
    live: AtomicU64,
    work: AtomicU64,
}
impl AllocationBudget for Meter {
    fn reserve(
        &self,
        request: AllocationRequest,
    ) -> std::result::Result<(), tobkiri_canon::AllocationError> {
        self.work
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value
                    .checked_add(request.work.max(request.elements))
                    .filter(|value| *value <= 4 * 1024 * 1024)
            })
            .map_err(|_| tobkiri_canon::AllocationError::Limit)?;
        self.live
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value
                    .checked_add(request.bytes)
                    .filter(|value| *value <= 1024 * 1024)
            })
            .map_err(|_| tobkiri_canon::AllocationError::Limit)?;
        Ok(())
    }
    fn release(&self, bytes: u64) {
        assert!(self.live.fetch_sub(bytes, Ordering::Relaxed) >= bytes);
    }
}

#[test]
fn original_static_edge_bindings_keep_python_order_duplicates_and_canonical_bytes() -> Result<()> {
    let meter = Arc::new(Meter::default());
    let budget: Arc<dyn AllocationBudget> = meter.clone();
    let snapshot =
        Digest::parse("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;
    // Frozen Python json.dumps + SHA-256 results for the source preimage;
    // joined duplicate keys keep their first insertion positions.
    let input = CoreValue::parse_guest(
        br#"[
        ["z","p","c.v1","op"],
        ["a","p","c.v1","op"],
        ["z","p","c.v1","op"],
        ["q\"\\\b\f\n\r\t\u00e9","p","c.v1","op"],
        ["x|","p","y","z"],
        ["x","|p","y","z"]
    ]"#,
        &budget,
    )?;
    let actual = derive_bindings(&input, None, &snapshot, &budget)?;
    let expected = CoreValue::parse_guest(br#"[
        ["z|p|c.v1|op","authority-ref:13f1bbf010df2ed08582e4d6639a77a1c2cdf00451a4d8eeb925483982860ecc"],
        ["a|p|c.v1|op","authority-ref:a545a772a2a7651f96c16b0b7616e27e87e434ed289d4a20b09db5ce1fe63584"],
        ["q\"\\\b\f\n\r\t\u00e9|p|c.v1|op","authority-ref:bdc193a689a6bcefe989ddfd7244e38f38bb398d78de0b3be53f1664aa92efee"],
        ["x||p|y|z","authority-ref:93ad4965b7d8130e68385f34a88c1918d215effd6396f5f98b015f42ed351a65"]
    ]"#, &budget)?;
    assert!(actual.eq_guest(&expected, &budget)?);
    drop((actual, expected, input));
    assert_eq!(meter.live.load(Ordering::Relaxed), 0);

    let invalid = CoreValue::parse_guest(
        br#"[["z","p","c.v1","op"],["invalid",2,"c.v1","op"]]"#,
        &budget,
    )?;
    let held = meter.live.load(Ordering::Relaxed);
    assert!(derive_bindings(&invalid, None, &snapshot, &budget).is_err());
    assert_eq!(meter.live.load(Ordering::Relaxed), held);
    drop(invalid);
    assert_eq!(meter.live.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn fresh_bundled_dynamic_edges_require_empty_rows_and_all_original_refs() -> Result<()> {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Meter::default());
    let accepted = serde_json::json!({
        "format": DYNAMIC_RESPONSE,
        "scope": ["1", "2", "3", "4"],
        "catalog": {"scope": ["1", "2", "3", "4"], "object": "a"},
        "profile_id": {"scope": ["1", "2", "3", "4"], "object": "b"},
        "source_profile": {"scope": ["1", "2", "3", "4"], "object": "c"},
        "rows": [],
    });
    let value = CoreValue::parse_guest(&serde_json::to_vec(&accepted)?, &budget)?;
    let scope = denied::field(&value, "scope")?;
    let refs = [
        ("catalog", denied::field(&value, "catalog")?),
        ("profile_id", denied::field(&value, "profile_id")?),
        ("source_profile", denied::field(&value, "source_profile")?),
    ];
    validate_dynamic_rows(&value, &scope, &refs, false)?;
    for (pointer, invalid) in [
        ("/format", serde_json::json!(STATIC_RESPONSE)),
        ("/scope/3", serde_json::json!("5")),
        ("/catalog/object", serde_json::json!("b")),
        ("/profile_id/object", serde_json::json!("a")),
        ("/source_profile/scope/3", serde_json::json!("5")),
        ("/rows", serde_json::json!({})),
        (
            "/rows",
            serde_json::json!([["c", "p", "contract.v1", "op"]]),
        ),
    ] {
        let mut candidate = accepted.clone();
        *candidate
            .pointer_mut(pointer)
            .context("fixture pointer missing")? = invalid;
        let candidate = CoreValue::parse_guest(&serde_json::to_vec(&candidate)?, &budget)?;
        assert!(validate_dynamic_rows(&candidate, &scope, &refs, false).is_err());
    }
    Ok(())
}

#[test]
fn registered_dynamic_edges_append_to_the_original_static_bindings() -> Result<()> {
    let meter = Arc::new(Meter::default());
    let budget: Arc<dyn AllocationBudget> = meter.clone();
    let snapshot =
        Digest::parse("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;
    let accepted = serde_json::json!({
        "format": DYNAMIC_RESPONSE,
        "scope": ["1", "2", "3", "4"],
        "catalog": {"scope": ["1", "2", "3", "4"], "object": "a"},
        "profile_id": {"scope": ["1", "2", "3", "4"], "object": "b"},
        "source_profile": {"scope": ["1", "2", "3", "4"], "object": "c"},
        "rows": [["a","p","c.v1","op"],["z","p","c.v1","op"]],
    });
    let value = CoreValue::parse_guest(&serde_json::to_vec(&accepted)?, &budget)?;
    let scope = denied::field(&value, "scope")?;
    let refs = [
        ("catalog", denied::field(&value, "catalog")?),
        ("profile_id", denied::field(&value, "profile_id")?),
        ("source_profile", denied::field(&value, "source_profile")?),
    ];
    let static_rows = CoreValue::parse_guest(br#"[["z","p","c.v1","op"]]"#, &budget)?;
    let dynamic = validate_dynamic_rows(&value, &scope, &refs, true)?;
    let actual = derive_bindings(&static_rows, Some(&dynamic), &snapshot, &budget)?;
    let expected = CoreValue::parse_guest(br#"[
        ["z|p|c.v1|op","authority-ref:13f1bbf010df2ed08582e4d6639a77a1c2cdf00451a4d8eeb925483982860ecc"],
        ["a|p|c.v1|op","authority-ref:a545a772a2a7651f96c16b0b7616e27e87e434ed289d4a20b09db5ce1fe63584"]
    ]"#, &budget)?;
    assert!(actual.eq_guest(&expected, &budget)?);
    let invalid = CoreValue::parse_guest(br#"[["a","p",null,"op"]]"#, &budget)?;
    let held = meter.live.load(Ordering::Relaxed);
    assert!(derive_bindings(&static_rows, Some(&invalid), &snapshot, &budget).is_err());
    assert_eq!(meter.live.load(Ordering::Relaxed), held);
    drop((
        actual,
        dynamic,
        invalid,
        expected,
        static_rows,
        value,
        refs,
        scope,
    ));
    assert_eq!(meter.live.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn resolved_profile_requires_completed_shell_and_distinct_scoped_references() -> Result<()> {
    let meter = Arc::new(Meter::default());
    let budget: Arc<dyn AllocationBudget> = meter.clone();
    let accepted = serde_json::json!({
        "format": RESOLVE_RESPONSE,
        "scope": ["1", "2", "3", "4"],
        "resolved": {"scope": ["1", "2", "3", "4"], "object": "a"},
        "profile": {"scope": ["1", "2", "3", "4"], "object": "b"},
        "lock": {"scope": ["1", "2", "3", "4"], "object": "c"},
        "plan": {"scope": ["1", "2", "3", "4"], "object": "d"},
        "profile_definition_digest": Digest::hash(b"source definition").as_str(),
        "plan_digest": Digest::hash(b"plan").as_str(),
        "lock_digest": Digest::hash(b"lock").as_str(),
        "owned": ["a", "b", "c", "d"],
    });
    let response = CoreValue::parse_guest(&serde_json::to_vec(&accepted)?, &budget)?;
    let scope = denied::field(&response, "scope")?;
    let identity = validate_resolved_profile(&response, &scope, true, false, false)?;
    assert_eq!(identity.definition, Digest::hash(b"source definition"));
    assert_eq!(identity.plan, Digest::hash(b"plan"));
    assert_eq!(identity.lock, Digest::hash(b"lock"));
    assert!(validate_resolved_profile(&response, &scope, false, false, false).is_err());
    assert!(validate_resolved_profile(&response, &scope, true, true, false).is_err());
    assert!(validate_resolved_profile(&response, &scope, true, false, true).is_err());
    for (pointer, invalid) in [
        ("/format", serde_json::json!(STATIC_RESPONSE)),
        ("/scope/3", serde_json::json!("5")),
        ("/lock/scope/0", serde_json::json!("0")),
        ("/plan/object", serde_json::json!("b")),
        ("/resolved/object", serde_json::json!("0a")),
        ("/profile", serde_json::json!({"data": "unscoped"})),
        (
            "/profile_definition_digest",
            serde_json::json!("bad digest"),
        ),
        ("/plan_digest", serde_json::json!(1)),
        ("/lock_digest", serde_json::json!(null)),
        ("/owned", serde_json::json!(["a", "c", "b"])),
        ("/owned", serde_json::json!(["a", "a"])),
        ("/owned", serde_json::json!(["e"])),
        ("/owned", serde_json::json!(["a", null])),
    ] {
        let mut candidate = accepted.clone();
        *candidate
            .pointer_mut(pointer)
            .context("fixture pointer missing")? = invalid;
        let candidate = CoreValue::parse_guest(&serde_json::to_vec(&candidate)?, &budget)?;
        assert!(
            validate_resolved_profile(&candidate, &scope, true, false, false).is_err(),
            "{pointer}"
        );
    }
    for owned in [serde_json::json!([]), serde_json::json!(["b", "d"])] {
        let mut candidate = accepted.clone();
        candidate["owned"] = owned;
        let candidate = CoreValue::parse_guest(&serde_json::to_vec(&candidate)?, &budget)?;
        validate_resolved_profile(&candidate, &scope, true, false, false)?;
    }
    let mut optional = accepted.clone();
    optional["resolved_packs"] = serde_json::json!([["optional", Digest::hash(b"Pack").as_str()]]);
    let optional = CoreValue::parse_guest(&serde_json::to_vec(&optional)?, &budget)?;
    validate_resolved_profile(&optional, &scope, true, true, false)?;
    assert!(validate_resolved_profile(&optional, &scope, true, false, false).is_err());
    let mut projections = accepted;
    projections["resolved_projections"] = serde_json::json!([]);
    let projections = CoreValue::parse_guest(&serde_json::to_vec(&projections)?, &budget)?;
    validate_resolved_profile(&projections, &scope, true, false, true)?;
    assert!(validate_resolved_profile(&projections, &scope, true, false, false).is_err());
    drop((response, scope, optional, projections));
    assert_eq!(meter.live.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
#[ignore = "requires a fresh CI execution of the pinned original Setup"]
fn original_static_edge_reference_driver() -> Result<()> {
    anyhow::ensure!(std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true"));
    let path = PathBuf::from(
        std::env::var_os("TOBKIRI_ORIGINAL_STATIC_EDGES_REFERENCE")
            .context("missing pinned original Setup summary")?,
    );
    anyhow::ensure!(path.is_absolute() && path.canonicalize()? == path);
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 1024 * 1024);
    let reference: serde_json::Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        reference["format"] == "io.tobkiri.original-setup-resolver-prefix-reference.v1"
            && reference["original_head"] == "1cf025f1eeab31a3daa2861b1f26a025c6954b6e"
            && reference["case_count"] == 17
            && reference["native_comparison"] == false
            && reference["qualification"] == false
    );
    let cases = reference["cases"]
        .as_array()
        .context("original cases missing")?;
    let mut matched = cases
        .iter()
        .filter(|case| case["case"] == "source-profile-requested-bindings");
    let case = matched
        .next()
        .context("original requested edge case missing")?;
    anyhow::ensure!(
        matched.next().is_none() && case["expected"]["outcome"] == "static-edges-bound"
    );
    let facts = &case["facts"];
    let snapshot = Digest::parse(
        facts["authority_snapshot_digest"]
            .as_str()
            .context("original snapshot missing")?,
    )?;
    let observed = &facts["requested_bindings"];
    anyhow::ensure!(observed["source_edge_count"] == 310);
    let meter = Arc::new(Meter::default());
    let budget: Arc<dyn AllocationBudget> = meter.clone();
    let rows = CoreValue::parse_guest(
        &serde_json::to_vec(&observed["source_edge_fields"])?,
        &budget,
    )?;
    let bindings = derive_bindings(&rows, None, &snapshot, &budget)?;
    let expected =
        CoreValue::parse_guest(&serde_json::to_vec(&observed["ordered_bindings"])?, &budget)?;
    anyhow::ensure!(rows.array().context("original ordered rows missing")?.len() == 310);
    anyhow::ensure!(
        expected
            .array()
            .context("original ordered bindings missing")?
            .len()
            == 310
    );
    anyhow::ensure!(bindings.eq_guest(&expected, &budget)?);
    let mut dynamic_cases = cases
        .iter()
        .filter(|case| case["case"] == "fresh-bundled-dynamic-edges");
    let dynamic = dynamic_cases
        .next()
        .context("original dynamic Pack call missing")?;
    let facts = &dynamic["facts"];
    let observed = &facts["dynamic_edges"];
    anyhow::ensure!(
        dynamic_cases.next().is_none()
            && dynamic["expected"]["outcome"] == "before-verified-artifacts"
            && facts["authority_snapshot_digest"] == snapshot.as_str()
            && observed["additional_pack_count"] == 0
            && observed["returned_type"] == "tuple"
            && observed["returned_edge_count"] == 0
            && observed["binding_count"] == 310
            && observed["ordered_bindings_digest"] == bindings.digest_guest(&budget)?.as_str()
    );
    drop((rows, bindings, expected));
    anyhow::ensure!(meter.live.load(Ordering::Relaxed) == 0);
    Ok(())
}

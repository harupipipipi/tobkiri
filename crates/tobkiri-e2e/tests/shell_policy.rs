//! Run the published stateless Shell classifier through the Rust Wasm owner.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, sync::Arc};
use tobkiri_canon::{
    Digest, Variant, encode,
    ids::{OpName, ProfileId, ShapeRef},
    parse,
};
use tobkiri_core::pack::verify_tpk;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;
use wasmtime::component::{BudgetedString, Val};

struct ShellPolicyOwner;

impl NativeSetupLease for ShellPolicyOwner {
    fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"Shell policy comparison")
    }
}

#[tokio::test]
#[ignore = "requires the staged Shell policy archive"]
async fn shell_policy_replays_guarded_registry_component() -> Result<()> {
    let archive = std::env::var_os("TOBKIRI_SHELL_POLICY_TPK")
        .context("set TOBKIRI_SHELL_POLICY_TPK to the verified staged archive")?;
    let pack = verify_tpk(&fs::read(archive)?, &BTreeMap::new())?;
    ensure!(pack.manifest.id.as_str() == "local.shell-policy");
    ensure!(pack.manifest.version == "0.1.0");
    ensure!(pack.manifest.permissions.wasm.memory_mib == 32);
    ensure!(pack.manifest.permissions.wasm.fuel_per_call == 500_000_000);

    let oracle = include_bytes!("../../../packs/local.shell-policy-python/tests/inspection.json");
    ensure!(
        Digest::hash(oracle).as_str()
            == "sha256:504e542a6e4cec983e402753db7a3bf93a96f394b69400249d353d1e7442edd5"
    );
    let oracle: Value = serde_json::from_slice(oracle)?;
    let mut cases = Vec::new();
    for case in oracle["cases"]
        .as_array()
        .context("missing CPython cases")?
    {
        if case["input"]["operation"] == "classify" {
            let mut input = case["input"]["payload"].clone();
            input["operation"] = json!("classify");
            cases.push((input.to_string(), case["expect"]["ok"].clone(), "invalid"));
        }
    }
    ensure!(cases.len() == 87);
    let escaped = "\u{1}".repeat(64 * 1024 - 3);
    let input = json!({
        "operation": "classify", "command": ["cat", escaped], "cwd": ".", "shell": false,
        "timeout": 30, "env": {"LANG": "\u{1}".repeat(64 * 1024 - 64)},
    })
    .to_string();
    ensure!((760 * 1024..1024 * 1024).contains(&input.len()));
    cases.push((
        input,
        json!({
            "normalized_command": format!("cat {escaped}"),
            "command_hash": "d8748ae2c486092c86b195d38b196e6f0e3fb5421926a03b6ce5374e750efe51",
            "classification": "low", "risk_level": "low", "risk_reasons": ["read_only"],
            "reason": "read_only", "read_only": true, "approval_required": false,
            "shell_syntax": false, "executed": false,
        }),
        "",
    ));
    cases.push((
        r#"{"operation":"tokenize","command":"pwd"}"#.into(),
        Value::Null,
        "invalid",
    ));

    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(ShellPolicyOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let profile = ProfileId::parse("defaults")?;
    let shape = ShapeRef::parse("local.shell-policy.data@1.0")?;
    let operation = OpName::parse("classify")?;
    for (index, (input, expected, error_code)) in cases.into_iter().enumerate() {
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let port = wasm
            .prepare_declared_read_only_port(&pack, &shape, &operation, &profile, deadline, 0)
            .await?;
        let input = BudgetedString::copy_from(&input, port.allocation_owners().component(), 1)?;
        let result = port
            .invoke_with_document_limit(&[Val::String(input)])
            .await?;
        match result.as_slice() {
            [Val::Result(Ok(Some(value)))] => {
                let Val::String(text) = &**value else {
                    bail!("Shell policy case {index} did not return its declared JSON document");
                };
                let actual: Value = serde_json::from_str(text.as_str())?;
                let bytes = text.as_str().as_bytes();
                ensure!(
                    encode(&parse(bytes, Variant::StrictV1)?, Variant::StrictV1)? == bytes,
                    "Shell policy case {index} did not use the canonical wire encoding"
                );
                ensure!(
                    actual == expected,
                    "Shell policy case {index} differs from CPython"
                );
            }
            [Val::Result(Err(Some(error)))] => {
                let Val::Record(fields) = &**error else {
                    bail!("Shell policy case {index} returned the wrong error type");
                };
                ensure!(
                    expected.is_null()
                        && matches!(fields.as_slice(),
                    [(code, Val::Enum(kind)), (message, Val::String(_))]
                        if code.as_str() == "code" && kind.as_str() == error_code
                        && message.as_str() == "message"),
                    "Shell policy case {index} returned a different error"
                );
            }
            _ => bail!("Shell policy case {index} did not return a declared result"),
        }
        drop(result);
        drop(wasm);
        ensure!(
            account.snapshot()?.charged_bytes == 0,
            "case {index} retained capacity"
        );
    }
    Ok(())
}

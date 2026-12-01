//! Compare the Calculator's actual Wasm component with the original CPython operation.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, sync::Arc};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_core::pack::verify_tpk;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;
use wasmtime::component::{BudgetedString, Val};

struct CalculatorOwner;

impl NativeSetupLease for CalculatorOwner {
    fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"Calculator operation comparison")
    }
}

#[tokio::test]
#[ignore = "requires a staged Calculator archive and original CPython reference"]
async fn calculator_wasm_replays_original_arithmetic_and_validation() -> Result<()> {
    let archive =
        std::env::var_os("TOBKIRI_CALCULATOR_TPK").context("set TOBKIRI_CALCULATOR_TPK")?;
    let reference = std::env::var_os("TOBKIRI_CALCULATOR_REFERENCE")
        .context("set TOBKIRI_CALCULATOR_REFERENCE")?;
    let pack = verify_tpk(&fs::read(archive)?, &BTreeMap::new())?;
    ensure!(pack.manifest.id.as_str() == "local.calculator");
    ensure!(pack.manifest.version == "0.1.0");
    let cases: Vec<Value> = serde_json::from_slice(&fs::read(reference)?)?;
    ensure!(cases.len() >= 250, "Calculator reference omitted cases");

    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(CalculatorOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let profile = ProfileId::parse("defaults")?;
    let shape = ShapeRef::parse("local.calculator.calculator@1.0")?;
    let evaluate = OpName::parse("evaluate")?;
    let validate = OpName::parse("validate")?;
    let platform = ShapeRef::parse("local.calculator.platform@1.0")?;
    let power = OpName::parse("power")?;

    let invocation = account.begin()?;
    let deadline = invocation.deadline()?;
    let mut wasm = engine.native_setup_store(invocation, ())?;
    let denied = wasm
        .prepare_declared_read_only_port(&pack, &shape, &evaluate, &profile, deadline, 0)
        .await;
    ensure!(
        denied.is_err(),
        "Calculator linked an unadmitted platform import"
    );
    drop(denied);
    drop(wasm);
    ensure!(account.snapshot()?.charged_bytes == 0);

    let mut differences = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let expression = case["expression"].as_str().context("expression")?;
        let error = case["error"].as_str();
        let expected = match (case["value"].as_str(), error) {
            (Some(value), None) => json!({
                "result": format!("Calculated: {expression} = {value}"),
                "is_error": false, "widget": null,
            }),
            (None, Some(error)) => json!({"result": error, "is_error": true, "widget": null}),
            _ => bail!("invalid Calculator reference at index {index}"),
        };
        let payload = json!({
            "tool_id": "calculator", "tool_call_id": "test/calculator",
            "arguments": {"expression": expression},
        })
        .to_string();

        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let port = wasm
            .prepare_declared_platform_power_port(
                &pack,
                ((&shape, &evaluate), Some((&shape, &validate))),
                (&platform, &power),
                &profile,
                deadline,
            )
            .await
            .with_context(|| format!("prepare the Calculator ports for case {index}"))?;
        let input = BudgetedString::copy_from(&payload, port.allocation_owners().component(), 1)?;
        let (result, port) = port
            .invoke_with_document_limit_then(&[Val::String(input)])
            .await?;
        let [Val::Result(Ok(Some(document)))] = result.as_slice() else {
            bail!("Calculator case {index} omitted its result document");
        };
        let Val::String(document) = &**document else {
            bail!("Calculator case {index} returned the wrong document type");
        };
        let actual: Value = serde_json::from_str(document.as_str())?;
        if actual != expected {
            differences.push(format!(
                "case {index} {expression:?}: expected {expected}, got {actual}"
            ));
        }
        drop(result);
        let input = BudgetedString::copy_from(expression, port.allocation_owners().component(), 1)?;
        let validation = port.invoke(&[Val::String(input)]).await?;
        check_validation(validation.as_slice(), error)
            .with_context(|| format!("validate Calculator case {index}"))?;
        drop(validation);
        drop(wasm);
        ensure!(
            account.snapshot()?.charged_bytes == 0,
            "case {index} retained capacity"
        );
    }
    ensure!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

fn check_validation(values: &[Val], expected_error: Option<&str>) -> Result<()> {
    match (values, expected_error) {
        ([Val::Result(Ok(None))], None) => Ok(()),
        ([Val::Result(Err(Some(error)))], Some(expected)) => {
            let Val::Record(fields) = &**error else {
                bail!("validation returned the wrong error type");
            };
            ensure!(
                matches!(
                    fields.as_slice(),
                    [(code, Val::Enum(kind)), (message, Val::String(text))]
                    if code.as_str() == "code" && kind.as_str() == "invalid"
                        && message.as_str() == "message" && text.as_str() == expected
                ),
                "validation returned a different failure",
            );
            Ok(())
        }
        _ => bail!("validation changed the reference outcome"),
    }
}

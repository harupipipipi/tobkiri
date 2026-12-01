//! Run the pure MCP Gateway Pack through Core's bounded Wasm data port.

#[path = "support/read_only_data.rs"]
mod read_only_data;

use anyhow::{Context, Result, ensure};
use read_only_data::{DataCase, Expected, replay};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

fn boundary_input(operation: &str, bytes: usize) -> String {
    let fields = (0..64)
        .map(|index| (format!("k{index:02}"), ""))
        .collect::<BTreeMap<_, _>>();
    let (mut payload, field) = match operation {
        "prepare-call" => (
            json!({
                "arguments": fields,
                "connection_id": "mcp_fixture",
                "tool": "fixture:probe/v1",
            }),
            "arguments",
        ),
        "project-result" => (json!({"status": "ok", "value": fields}), "value"),
        _ => panic!("unknown MCP Gateway data operation"),
    };
    let mut remaining = bytes - payload.to_string().len();
    for value in payload[field].as_object_mut().unwrap().values_mut() {
        let count = remaining.min(16 * 1024);
        *value = Value::String("q".repeat(count));
        remaining -= count;
    }
    let document = payload.to_string();
    assert_eq!(document.len(), bytes);
    document
}

#[tokio::test]
#[ignore = "requires the staged MCP Gateway archive"]
async fn mcp_gateway_replays_original_data_through_declared_wasm_ports() -> Result<()> {
    let archive = std::env::var_os("TOBKIRI_MCP_GATEWAY_TPK")
        .context("set TOBKIRI_MCP_GATEWAY_TPK to the verified staged archive")?;
    let frozen: Value = serde_json::from_str(include_str!(
        "../../../packs/local.mcp-gateway-rust/tests/legacy-cases.json"
    ))?;
    ensure!(frozen["format"] == "tobkiri.mcp-gateway-python-oracle/1");

    let cases = frozen["cases"].as_array().context("missing legacy cases")?;
    let boundaries = frozen["boundaries"]
        .as_array()
        .context("missing size limits")?;
    let replay_cases = cases.iter().chain(boundaries).map(|case| {
        let operation = case["operation"].as_str().context("missing operation")?;
        let input = if let Some(bytes) = case["input_bytes"].as_u64() {
            boundary_input(operation, usize::try_from(bytes)?)
        } else {
            case["input"].as_str().context("missing input")?.to_owned()
        };
        let expected = match (case["expected"].as_str(), case["expected_sha256"].as_str()) {
            (Some(text), _) => Expected::Document(text),
            (None, Some(digest)) => Expected::Sha256(digest),
            (None, None) => Expected::Rejected,
        };
        Ok(DataCase {
            label: case["name"].as_str().unwrap_or("bridge size boundary"),
            operation,
            input,
            expected,
        })
    });
    replay(
        Path::new(&archive),
        "local.mcp-gateway",
        "local.mcp-gateway.data@1.0",
        32,
        None,
        replay_cases,
    )
    .await
}

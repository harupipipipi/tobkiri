//! Compare the real Media Inspect component to the original Python service.

#[path = "support/read_only_data.rs"]
mod read_only_data;

use anyhow::{Context, Result, ensure};
use read_only_data::{DataCase, Expected, replay};
use serde_json::{Value, json};
use std::path::Path;
use tobkiri_canon::Digest;

#[tokio::test]
#[ignore = "requires the staged Media Inspect archive"]
async fn media_inspect_replays_original_file_requests_and_results() -> Result<()> {
    let archive = std::env::var_os("TOBKIRI_MEDIA_INSPECT_TPK")
        .context("set TOBKIRI_MEDIA_INSPECT_TPK to the staged archive")?;
    let frozen: Value = serde_json::from_str(include_str!("media_inspect/legacy-cases.json"))?;
    ensure!(frozen["format"] == "tobkiri.media-inspect-python-oracle/1");
    let source = include_bytes!(
        "../../../tobkiri_runtime/ecosystem/rumi_media_inspect_service_pack/runtime/inspect.py"
    );
    ensure!(
        Digest::hash(source).hex()
            == frozen["source_sha256"]
                .as_str()
                .context("missing source hash")?,
        "the original Media Inspect source changed"
    );
    let cases = frozen["cases"].as_array().context("missing legacy cases")?;
    let replay_cases = cases.iter().map(|case| {
        let (input, expected) = if let Some(bytes) = case["document_bytes"].as_u64() {
            let content = "x".repeat(usize::try_from(bytes)?);
            let request = json!({
                "name": "document.parse",
                "path": "full.txt",
                "workspace_id": "workspace",
            });
            let file = json!({"content": content, "size": bytes});
            let digest = case["expected_sha256"].as_str().context("missing digest")?;
            (
                json!({"request": request, "file": file}).to_string(),
                Expected::Sha256(digest),
            )
        } else {
            let input = case["input"].as_str().context("missing input")?;
            let expected = case["expected"]
                .as_str()
                .map_or(Expected::Rejected, Expected::Document);
            (input.to_owned(), expected)
        };
        Ok(DataCase {
            label: case["name"].as_str().context("missing case name")?,
            operation: case["operation"].as_str().context("missing operation")?,
            input,
            expected,
        })
    });
    replay(
        Path::new(&archive),
        "local.media-inspect",
        "local.media-inspect.data@1.0",
        64,
        Some(6 * 4 * 1024 * 1024 + 64 * 1024),
        replay_cases,
    )
    .await
}

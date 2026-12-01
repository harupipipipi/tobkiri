//! Compare the real Core/Wasm projection and mutation preparation with the Python owner.
mod support;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::sync::Arc;
use support::{Host, canon, physical_temp, registry, within_session};
use tobkiri_core::{Core, CoreConfig, Session};

const PORT: &str = "local.ui-model-state.source@1.0";
const ORIGINAL_OWNER: &str =
    include_str!("../../../packs/local.ui-model-state-rust/evidence/original-owner.json");

async fn call(session: &Session, operation: &str, arguments: Value) -> Result<Value> {
    let reply = session
        .call_user_port(PORT.parse()?, operation.parse()?, &canon(&arguments)?)
        .await
        .with_context(|| format!("model state port {operation}"))?;
    Ok(serde_json::from_slice(reply.as_bytes())?)
}

#[tokio::test]
#[ignore = "requires the source-built UI Model State Pack archive"]
async fn model_state_wasm_matches_the_original_owner_documents_and_receipts() -> Result<()> {
    let fixture: Value = serde_json::from_str(ORIGINAL_OWNER)?;
    let mut document = fixture["initial_document"]
        .as_str()
        .context("initial document")?;
    let steps = fixture["steps"]
        .as_array()
        .context("original owner steps")?;

    let root = physical_temp()?;
    let pack = registry::pack("local.ui-model-state")?;
    let mut profile = registry::profile("prof_ui_model_state", &[pack], &[PORT])?;
    let permissions = &profile.pack_limits[&profile.packs[0].id];
    ensure!(
        *permissions
            == tobkiri_gate::PermissionSet {
                wasm: permissions.wasm.clone(),
                loops: permissions.loops.clone(),
                ..Default::default()
            }
    );
    profile.ceiling.wasm = permissions.wasm.clone();
    profile.user_permissions.as_mut().unwrap().wasm = permissions.wasm.clone();
    let host = Arc::new(Host::default());
    host.utility_ports.lock().unwrap().extend([
        (PORT.into(), "read-state".into()),
        (PORT.into(), "stage-state".into()),
    ]);
    host.approve_literal_user(&profile)?;
    let core = Core::open(
        CoreConfig::for_test_data_root(root.path().join("data")),
        host.clone(),
    )?;
    core.save_profile(profile.clone(), None).await?;
    let session = core.start(&profile.id).await?;
    let result = within_session(&session, "native UI Model State parity", async {
        for step in steps {
            let staged = call(
                &session,
                "stage-state",
                json!({
                    "profile":fixture["profile_id"],
                    "principal":fixture["principal"],
                    "document":document,
                    "request":step["request"],
                    "strategy-catalog":step["catalog"],
                }),
            )
            .await?;
            ensure!(
                staged["result"] == step["result"],
                "mutation receipt differs"
            );
            ensure!(
                staged["document"] == step["document"],
                "replacement document differs"
            );
            if let Some(replacement) = step["document"].as_str() {
                document = replacement;
            }
            let read = call(
                &session,
                "read-state",
                json!({
                    "profile":fixture["profile_id"],
                    "principal":fixture["principal"],
                    "document":document,
                }),
            )
            .await?;
            ensure!(read == step["read"], "settings projection differs");
        }
        Ok(())
    })
    .await;
    session.close().await?;
    result
}

#[cfg(unix)]
#[path = "ui_model_state/native_storage.rs"]
mod native_storage;

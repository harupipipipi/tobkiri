//! Exercise the application presentation port in the packaged Wasm archive.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_core::pack::verify_tpk;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;
use wasmtime::component::{BudgetedString, Val};

struct PresentationOwner;

impl NativeSetupLease for PresentationOwner {
    fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"application presentation")
    }
}

#[tokio::test]
#[ignore = "requires the staged application presentation and saved conversation archives"]
async fn application_presentation_uses_verified_wasm_port() -> Result<()> {
    let archive = PathBuf::from(
        std::env::var_os("TOBKIRI_APPLICATION_PRESENTATION_TPK")
            .context("set TOBKIRI_APPLICATION_PRESENTATION_TPK")?,
    );
    let pack = verify_tpk(&fs::read(&archive)?, &BTreeMap::new())?;
    let conversation_archive = archive.with_file_name("local.saved-conversation.tpk");
    let conversation_pack = verify_tpk(&fs::read(conversation_archive)?, &BTreeMap::new())?;
    tobkiri_wasm::verify_legacy_conversation_list_declaration(&conversation_pack)?;
    tobkiri_wasm::verify_legacy_conversation_list_presentation_declaration(&conversation_pack)?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(PresentationOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let profile = ProfileId::parse("defaults")?;
    let shape = ShapeRef::parse("local.application-presentation.presentation@1.0")?;
    let operation = OpName::parse("read")?;
    let invoke = async |input: &str| -> Result<Option<Value>> {
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut wasm = engine.native_setup_store(invocation, ())?;
        let port = wasm
            .prepare_declared_read_only_port(&pack, &shape, &operation, &profile, deadline, 0)
            .await?;
        let input = BudgetedString::copy_from(input, port.allocation_owners().component(), 1)?;
        let result = port
            .invoke_with_document_limit(&[Val::String(input)])
            .await?;
        let reply = match result.as_slice() {
            [Val::Result(Ok(Some(value)))] => {
                let Val::String(text) = &**value else {
                    anyhow::bail!("presentation port returned a different result type");
                };
                Some(serde_json::from_str(text.as_str())?)
            }
            [Val::Result(Err(Some(_)))] => None,
            _ => anyhow::bail!("presentation port did not return its declared result"),
        };
        drop(result);
        drop(wasm);
        ensure!(account.snapshot()?.charged_bytes == 0);
        Ok(reply)
    };

    let commands = serde_json::from_str(include_str!(
        "../../../packs/local.application-presentation-rust/data/commands.json"
    ))?;
    ensure!(invoke(r#"{"kind":"commands","profile_id":"defaults"}"#).await? == Some(commands));

    let mut ui: Value = serde_json::from_str(include_str!(
        "../../../packs/local.application-presentation-rust/data/ui.json"
    ))?;
    let options = json!([{"value":"org/model","label":"モデル"}]);
    let fields = ui["sections"]
        .as_array_mut()
        .and_then(|sections| {
            sections
                .iter_mut()
                .find(|section| section["id"] == "models")
        })
        .and_then(|section| section["fields"].as_array_mut())
        .context("original model display fields")?;
    for id in [
        "main_model",
        "lightweight_model",
        "preferred_model",
        "model_api_routes",
    ] {
        fields
            .iter_mut()
            .find(|field| field["id"] == id)
            .context("original model field")?["options"] = options.clone();
    }
    let request = json!({"kind":"ui","model_options":options,"profile_id":"defaults"});
    ensure!(invoke(&request.to_string()).await? == Some(ui));
    ensure!(
        invoke(r#"{"kind":"commands","model_options":[]}"#)
            .await?
            .is_none()
    );
    let too_large = json!({"kind":"ui","_session_id":"x".repeat(65_504)});
    ensure!(invoke(&too_large.to_string()).await?.is_none());

    let persisted = r#"{"version":"rumi.conversation-store.v1","revision":6,
        "profile_id":"defaults","migration":{"migration_id":"history"},
        "saved_receipts":{"unrelated":{"private":"owner data"}},
        "conversations":{"z":{"id":"explicit","model_reference":null},
            "a":{"id":"old","hidden":true,"model_reference":"local/モデル",
                "model":"superseded","messages":[{"id":"msg","content":"前の会話"}],
                "metadata":{"icon_svg":"old root icon","custom":{"icon_svg":"keep"}}},
            "b":{"id":"absent"}}}"#;
    let request = {
        let mut wasm = engine.native_setup_store(account.begin()?, ())?;
        let snapshot = wasm
            .list_legacy_conversations(&conversation_pack, profile.as_str(), Some(persisted))
            .await?;
        let result = snapshot
            .get_key("owner_result")
            .context("missing conversation list owner result")?;
        json!({"kind":"conversation_list","owner_result":result.as_str().context("list owner result is not JSON text")?})
    };
    ensure!(account.snapshot()?.charged_bytes == 0);
    let expected = json!({
        "conversations": [
            {"id":"old","hidden":true,"model_reference":"local/モデル","model":"local/モデル",
             "messages":[{"id":"msg","content":"前の会話","sequence":0,"sequence_number":1}],
             "metadata":{"custom":{"icon_svg":"keep"}}},
            {"id":"absent","model":"","metadata":{}},
            {"id":"explicit","model_reference":null,"model":null,"metadata":{}}
        ],
        "total":3,
        "store_revision":6
    });
    {
        let mut wasm = engine.native_setup_store(account.begin()?, ())?;
        let projected = wasm
            .present_legacy_conversation_list(&conversation_pack, profile.as_str(), Some(persisted))
            .await?;
        let owner = projected
            .get_key("owner_result")
            .context("missing Conversation owner result")?;
        ensure!(owner.as_str() == request["owner_result"].as_str());
        let presentation = projected
            .get_key("presentation")
            .context("missing Conversation list presentation")?;
        let actual: Value =
            serde_json::from_str(presentation.as_str().context("missing projection JSON")?)?;
        ensure!(actual == expected);
    }
    ensure!(account.snapshot()?.charged_bytes == 0);
    ensure!(invoke(&request.to_string()).await? == Some(expected));

    let failure = r#"{"state":"error","code":"UNAVAILABLE"}"#;
    let request = json!({"kind":"conversation_list","owner_result":failure});
    ensure!(invoke(&request.to_string()).await? == Some(serde_json::from_str(failure)?));
    let malformed = r#"{"revision":true,"conversations":[{"id":"old"}]}"#;
    let request = json!({"kind":"conversation_list","owner_result":malformed});
    ensure!(invoke(&request.to_string()).await?.is_none());
    Ok(())
}

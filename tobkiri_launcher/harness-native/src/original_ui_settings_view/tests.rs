use super::*;
use anyhow::Context;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_core::pack::verify_tpk;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;

const PRESENTATION: &str =
    include_str!("../../../../packs/local.application-presentation-rust/data/ui.json");
const SNAPSHOT: &str = r#"{
  "_settings_revision": 9,
  "_mutation_receipts": {"unrelated": "receipt stays private"},
  "general": {
    "language": "first",
    "\u006canguage": "日本語",
    "composer_placeholder": null,
    "private": "\ud800"
  },
  "apis": {"openai_api_key": "test key stays private"},
  "tools": {
    "approval_reviewer_model": "  reviewer\u3000",
    "private": Infinity
  },
  "computer_use_haze": {"opacity": 0.625},
  "unrelated": {"not_finite": NaN}
}"#;

struct TestOwner;

impl NativeSetupLease for TestOwner {
    fn validate(&self) -> std::result::Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"original UI settings view")
    }
}

#[tokio::test]
#[ignore = "requires a verified UI Settings View component archive"]
async fn ui_settings_view_projects_the_original_snapshot_and_never_repairs_it() -> Result<()> {
    let archives = std::env::var_os("TOBKIRI_TEST_UI_SETTINGS_VIEW_PACKS")
        .context("missing UI Settings View archives")?;
    let artifact = PathBuf::from(archives).join("local.ui-settings-view.tpk");
    let pack = verify_tpk(&fs::read(artifact)?, &BTreeMap::new())?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let directory = root.join(SETTINGS_DIRECTORY);
    let primary = directory.join("frontend_settings.json");
    let backup = directory.join("frontend_settings.json.bak");
    let lockfile = directory.join("frontend_settings.json.lock");
    let shape = ShapeRef::parse("local.ui-settings-view.source@1.0")?;
    let project = OpName::parse("project")?;
    let profile = ProfileId::parse("defaults")?;
    let read = async |role| {
        let invocation = account.begin()?;
        let mut store = engine.native_setup_store(invocation.clone(), ())?;
        let graph = store.allocation_owners().graph().clone();
        let port = store
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &project,
                &profile,
                invocation.deadline()?,
                0,
            )
            .await?;
        let encoded =
            read_original_ui_settings_view(port, &invocation, &root, role, PRESENTATION, &graph)
                .await?;
        Ok::<Value, anyhow::Error>(serde_json::from_slice(encoded.as_bytes())?)
    };
    use OriginalUiSettingsViewRole::{FullCatalog, ReviewerSettings, Settings};

    let blank = read(Settings).await?;
    assert_eq!(blank["document_revision"], 0);
    assert!(!directory.exists());

    fs::create_dir_all(&directory)?;
    fs::write(&primary, SNAPSHOT)?;
    fs::write(&backup, r#"{"_settings_revision":23}"#)?;

    let presentation: Value = serde_json::from_str(PRESENTATION)?;
    let settings = read(Settings).await?;
    assert_eq!(settings["sections"], presentation["sections"]);
    assert_eq!(settings["document_revision"], 9);
    assert_eq!(settings["values"]["general"]["language"], "日本語");
    assert_eq!(
        settings["values"]["general"]["composer_placeholder"],
        Value::Null
    );
    assert_eq!(
        settings["values"]["computer_use_haze"]["opacity"],
        json!(0.625)
    );
    assert!(
        !settings["values"]["general"]
            .as_object()
            .unwrap()
            .contains_key("private")
    );
    assert_eq!(settings["values"]["apis"], json!({}));
    let reviewer = read(ReviewerSettings).await?;
    assert_eq!(reviewer, settings);
    assert_eq!(
        reviewer["values"]["tools"]["approval_reviewer_model"],
        "  reviewer\u{3000}"
    );
    assert!(reviewer["values"]["tools"].get("private").is_none());
    for retained in ["_mutation_receipts", "unrelated"] {
        assert!(settings["values"].get(retained).is_none());
    }
    let definitions = &presentation["definitions"];
    let mut items = definitions["sidebar_primary_items"]
        .as_array()
        .unwrap()
        .clone();
    items.extend_from_slice(definitions["sidebar_system_items"].as_array().unwrap());
    let catalog = read(FullCatalog).await?;
    assert_eq!(
        catalog,
        json!({
            "app": {"id": "defaultspack", "name": "Tobkiri"},
            "shell": definitions["shell"],
            "parts": definitions["parts"],
            "component_bindings": definitions["component_bindings"],
            "sidebar": {"filters": definitions["sidebar_filters"], "items": items},
            "settings": settings,
            "chat_rendering": {"renderers": definitions["chat_renderers"]},
            "extension_points": definitions["extension_points"],
        })
    );
    assert_eq!(fs::read_to_string(&primary)?, SNAPSHOT);
    assert_eq!(fs::read_to_string(&backup)?, r#"{"_settings_revision":23}"#);

    for invalid in [b"[".as_slice(), &[0xff], br#"{"_settings_revision":false}"#] {
        fs::write(&primary, invalid)?;
        let error = read(Settings)
            .await
            .expect_err("invalid settings must fail");
        assert_eq!(
            error.downcast_ref(),
            Some(&OriginalUiSettingsViewError::Invalid)
        );
        assert_eq!(fs::read(&primary)?, invalid);
        assert_eq!(fs::read_to_string(&backup)?, r#"{"_settings_revision":23}"#);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }

    let with_large_private_section = format!(
        r#"{{"general":{{"private":[{}null],"language":"ja"}}}}"#,
        "0,".repeat(30_000),
    );
    fs::write(&primary, &with_large_private_section)?;
    let settings = read(Settings).await?;
    assert_eq!(settings["values"]["general"]["language"], "ja");
    assert!(settings["values"]["general"].get("private").is_none());
    assert_eq!(fs::read_to_string(&primary)?, with_large_private_section);
    assert_eq!(account.snapshot()?.charged_bytes, 0);

    let oversized = vec![b' '; DOCUMENT_BYTES as usize + 1];
    fs::write(&primary, &oversized)?;
    let error = read(Settings)
        .await
        .expect_err("oversized settings must defer");
    assert_eq!(
        error.downcast_ref(),
        Some(&OriginalUiSettingsViewError::RequiresLegacyCodec)
    );
    assert_eq!(fs::read(&primary)?, oversized);
    assert!(!lockfile.exists());
    assert_eq!(account.snapshot()?.charged_bytes, 0);
    assert!(account.snapshot()?.peak_charged_bytes <= 64 * 1024 * 1024);
    Ok(())
}

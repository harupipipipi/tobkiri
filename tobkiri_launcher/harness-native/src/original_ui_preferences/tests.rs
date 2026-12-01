use super::*;
use std::{cell::RefCell, collections::BTreeMap, convert::Infallible, fs, path::PathBuf};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_core::pack::{VerifiedPack, verify_tpk};
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;

const INITIAL: &str = r#"{"general":{"language":"en","private":"desk","\u006canguage":"ja"},"models":{"private":"owner"},"_settings_revision":7,"_state_revisions":{"first":4,"second":2},"_mutation_receipts":{},"_owner_migrations":[]}"#;
const PATCH: &str = r#"{"changes":{"general":{"language":"日本語","keyboard_button_navigation":false},"chat_rendering":{"show_widgets":true}},"expected_revision":7}"#;
const EXPECTED: &str = r#"{
  "general": {
    "language": "日本語",
    "private": "desk",
    "keyboard_button_navigation": false
  },
  "models": {
    "private": "owner"
  },
  "_settings_revision": 8,
  "_state_revisions": {
    "first": 4,
    "second": 2
  },
  "_mutation_receipts": {},
  "_owner_migrations": [],
  "chat_rendering": {
    "show_widgets": true
  }
}
"#;

struct TestOwner;

impl NativeSetupLease for TestOwner {
    fn validate(&self) -> std::result::Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"original UI preferences")
    }
}

fn verified_pack() -> Result<VerifiedPack> {
    let directory =
        std::env::var_os("TOBKIRI_TEST_UI_PREFERENCES_PACKS").context("missing Pack directory")?;
    let artifact = PathBuf::from(directory).join("local.ui-preferences.tpk");
    Ok(verify_tpk(&fs::read(artifact)?, &BTreeMap::new())?)
}

async fn prepare(
    pack: &VerifiedPack,
    engine: &WasmEngine,
    invocation: NativeSetupInvocation,
    root: &Path,
    payload: &str,
    wait_until: impl Fn(Instant),
) -> Result<OriginalUiPreferencesPreparedWrite> {
    let mut store = engine.native_setup_store(invocation.clone(), ())?;
    let budget = store.allocation_owners().graph().clone();
    let shape = ShapeRef::parse("local.ui-preferences.source@1.0")?;
    let stage = OpName::parse("stage-write")?;
    let validate = OpName::parse("validate-publication")?;
    let profile = ProfileId::parse("defaults")?;
    let deadline = invocation.deadline()?;
    let port = store
        .prepare_declared_read_only_pair(
            pack,
            [(&shape, &stage), (&shape, &validate)],
            &profile,
            deadline,
        )
        .await?;
    prepare_original_ui_preferences_write(
        port,
        &invocation,
        root,
        OriginalUiPreferencesRequest { payload, deadline },
        &budget,
        || Ok(()),
        |when| {
            wait_until(when);
            std::future::ready(())
        },
    )
    .await
}

fn assert_rejection(
    proposal: Result<OriginalUiPreferencesPreparedWrite>,
    expected: OriginalUiPreferencesRejected,
) {
    let error = proposal.err().expect("proposal must be rejected");
    assert_eq!(error.downcast_ref(), Some(&expected), "{error:#}");
}

#[tokio::test]
#[ignore = "requires a verified UI Preferences component archive"]
async fn ui_preferences_stages_exact_original_patch_and_never_recovers_on_rejection() -> Result<()>
{
    let pack = verified_pack()?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let directory = root.join(SETTINGS_DIRECTORY);
    fs::create_dir_all(&directory)?;
    let primary = directory.join("frontend_settings.json");
    let backup = directory.join("frontend_settings.json.bak");
    let lockfile = directory.join("frontend_settings.json.lock");
    let wait = |_| panic!("unexpected lock contention");
    fs::write(&primary, INITIAL)?;
    fs::write(&backup, "{}")?;

    let stale = PATCH.replace("\"expected_revision\":7", "\"expected_revision\":6");
    assert_rejection(
        prepare(&pack, &engine, account.begin()?, &root, &stale, wait).await,
        OriginalUiPreferencesRejected::Conflict,
    );
    assert_eq!(fs::read_to_string(&primary)?, INITIAL);
    assert_eq!(fs::read_to_string(&backup)?, "{}");
    assert!(!lockfile.exists());

    fs::write(&primary, [255])?;
    assert_rejection(
        prepare(&pack, &engine, account.begin()?, &root, PATCH, wait).await,
        OriginalUiPreferencesRejected::Corrupt,
    );
    assert_eq!(fs::read(&primary)?, [255]);
    assert_eq!(fs::read_to_string(&backup)?, "{}");
    assert!(!lockfile.exists());
    let unsupported = r#"{"_settings_revision":7,"untouched":NaN}"#;
    fs::write(&primary, unsupported)?;
    assert_rejection(
        prepare(&pack, &engine, account.begin()?, &root, PATCH, wait).await,
        OriginalUiPreferencesRejected::RequiresLegacyCodec,
    );
    assert_eq!(fs::read_to_string(&primary)?, unsupported);
    assert_eq!(fs::read_to_string(&backup)?, "{}");
    assert!(!lockfile.exists());
    assert_eq!(account.snapshot()?.charged_bytes, 0);

    fs::write(&primary, INITIAL)?;
    let first = prepare(&pack, &engine, account.begin()?, &root, PATCH, wait).await?;
    assert_eq!(fs::read_to_string(&primary)?, INITIAL);
    let denied = first.finish(|| Err("retired"));
    assert!(matches!(
        denied,
        Err(FrontendSettingsCommitError::Guard("retired"))
    ));
    assert_eq!(fs::read_to_string(&primary)?, INITIAL);
    assert_eq!(fs::read_to_string(&backup)?, "{}");
    assert_eq!(account.snapshot()?.charged_bytes, 0);

    let proposal = prepare(&pack, &engine, account.begin()?, &root, PATCH, wait).await?;
    assert_eq!(fs::read_to_string(&primary)?, INITIAL);
    let ack = proposal.finish(|| Ok::<_, Infallible>(()))?;
    let patch: serde_json::Value = serde_json::from_str(PATCH)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(ack.as_bytes())?,
        serde_json::json!({"values": patch["changes"], "document_revision": 8}),
    );
    assert_eq!(fs::read_to_string(&primary)?, EXPECTED);
    assert_eq!(fs::read_to_string(&backup)?, INITIAL);
    drop(ack);

    fs::remove_file(&primary)?;
    let from_empty = PATCH.replace("\"expected_revision\":7", "\"expected_revision\":0");
    let proposal = prepare(&pack, &engine, account.begin()?, &root, &from_empty, wait).await?;
    assert!(!primary.exists());
    let ack = proposal.finish(|| Ok::<_, Infallible>(()))?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(ack.as_bytes())?,
        serde_json::json!({"values": patch["changes"], "document_revision": 1}),
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&primary)?)?,
        serde_json::json!({
            "_settings_revision": 1,
            "general": patch["changes"]["general"],
            "chat_rendering": patch["changes"]["chat_rendering"],
        }),
    );
    assert_eq!(fs::read_to_string(&backup)?, INITIAL);
    drop(ack);
    assert_eq!(account.snapshot()?.charged_bytes, 0);
    assert!(account.snapshot()?.peak_charged_bytes <= 64 * 1024 * 1024);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a verified UI Preferences component archive"]
async fn ui_preferences_checks_revision_and_owner_controls_after_waiting_for_writer() -> Result<()>
{
    let pack = verified_pack()?;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let relative = Path::new(SETTINGS_DIRECTORY);
    let data = DataRoot::open_existing(&root)?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;
    let primary = relative.join("frontend_settings.json");
    let backup = root.join(relative.join("frontend_settings.json.bak"));
    let absent_revision = INITIAL.replace(r#""_settings_revision":7,"#, "");
    let empty_revision_request =
        PATCH.replace(r#""expected_revision":7"#, r#""expected_revision":0"#);
    for (initial, updated, request, expected) in [
        (
            INITIAL,
            INITIAL.replace(r#""_settings_revision":7"#, r#""_settings_revision":8"#),
            PATCH,
            OriginalUiPreferencesRejected::Conflict,
        ),
        (
            INITIAL,
            INITIAL.replace(r#""_owner_migrations":[]"#, r#""_owner_migrations":[true]"#),
            PATCH,
            OriginalUiPreferencesRejected::Invalid,
        ),
        (
            &absent_revision,
            INITIAL.replace(r#""_settings_revision":7"#, r#""_settings_revision":0"#),
            &empty_revision_request,
            OriginalUiPreferencesRejected::Invalid,
        ),
    ] {
        data.write_atomic(&primary, initial.as_bytes())?;
        let writer = RefCell::new(data.try_lock_original_frontend_settings(relative)?);
        assert!(writer.borrow().is_some());
        let proposal = prepare(&pack, &engine, account.begin()?, &root, request, |_| {
            writer
                .borrow_mut()
                .take()
                .expect("only one lock wait")
                .publish(updated.as_bytes(), || Ok::<_, Infallible>(()))
                .expect("other settings writer publishes");
        })
        .await;
        assert_rejection(proposal, expected);
        assert_eq!(fs::read_to_string(root.join(&primary))?, updated);
        assert_eq!(fs::read_to_string(&backup)?, initial);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    assert!(account.snapshot()?.peak_charged_bytes <= 64 * 1024 * 1024);
    Ok(())
}

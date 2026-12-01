//! Exercise saved model Settings through the actual Core and Wasm Packs.
#[cfg(unix)]
#[path = "model_registry/native_save.rs"]
mod native_save;
#[path = "model_registry/registered_network.rs"]
mod registered_network;
mod support;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use support::registry::{PROVIDER_MANAGE, PROVIDER_PACK, RegistryPack};
use support::{Host, canon, physical_temp, registry, within_session};
use tobkiri_core::{Core, CoreConfig, CoreError, Session, UiInvokeRequest};
#[cfg(unix)]
use tobkiri_core::{
    CoreBuffer, NativeArtifactDeclaration, NativeArtifactError, NativeDeclaredArtifactSource,
};
use tobkiri_gate::StoreTier;
#[cfg(unix)]
use tobkiri_store::LegacyRegistryDirectory;
use tobkiri_store::{DataRoot, TieredStore};

const PACK: &str = "local.model-registry";
const SETTINGS: &str = "local.model-registry.settings@1.0";
const LEGACY_SOURCE_SETTINGS: &str = "local.model-registry.legacy-source-settings@1.0";
const DATA: &str = "local.model-registry.data@1.0";
const STORE: &str = "model-registry";
#[cfg(unix)]
fn original_model_registry_directory() -> LegacyRegistryDirectory {
    LegacyRegistryDirectory::parse("rumi_model_registry_pack").unwrap()
}
const ORIGINAL_MODEL_READ: &str =
    include_str!("../../../packs/local.model-registry-rust/evidence/original-python-read.json");

fn packs() -> Result<[RegistryPack; 2]> {
    Ok([registry::pack(PACK)?, registry::pack(PROVIDER_PACK)?])
}

async fn call(session: &Session, shape: &str, operation: &str, arguments: Value) -> Result<Value> {
    let arguments = canon(&arguments)?;
    let shape_ref = shape.parse()?;
    let operation_ref = operation.parse()?;
    let output = within_session(session, operation, async {
        if shape == registry::PROVIDER_COMMIT {
            session
                .call_user_port_with_storage_errors(shape_ref, operation_ref, &arguments)
                .await
        } else {
            session
                .call_user_port(shape_ref, operation_ref, &arguments)
                .await
        }
    })
    .await
    .with_context(|| format!("{shape} {operation} failed"))?;
    Ok(serde_json::from_slice(output.as_bytes())?)
}

async fn list(session: &Session) -> Result<Value> {
    call(session, SETTINGS, "list-models", json!({})).await
}

#[tokio::test]
#[ignore = "requires staged Model and Provider Registry Pack archives"]
async fn existing_model_document_projects_settings_through_gate() -> Result<()> {
    let oracle: Value = serde_json::from_str(ORIGINAL_MODEL_READ)?;
    let case = oracle["cases"]
        .as_array()
        .context("model Registry oracle cases missing")?
        .iter()
        .find(|case| case["id"] == "settings-saved-projection")
        .context("model Registry settings case missing")?;
    let original_profile = case["profile_id"].as_str().context("missing Profile ID")?;
    let root = physical_temp()?;
    let packs = packs()?;
    let pin = &packs[0].pin;
    let host = Arc::new(Host::default());
    host.utility_ports
        .lock()
        .unwrap()
        .insert((SETTINGS.into(), "list-models".into()));
    let data = root.path().join("data");
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(data.clone()),
        host.clone(),
    )?);
    for id in [original_profile, "prof_model_empty", "prof_model_foreign"] {
        let profile = registry::profile(id, &packs, &[SETTINGS])?;
        host.approve_literal_user(&profile)?;
        core.save_profile(profile.clone(), None).await?;
        if id != "prof_model_empty" {
            // Trusted test staging uses the original owner document as DATA;
            // the Wasm list can only read it through its granted private store.
            let stores = TieredStore::open(&DataRoot::open(&data)?, &profile.id)?;
            stores.register(&pin.id, STORE, StoreTier::Private, DATA)?;
            let stored = canon(&json!({"document":case["document"].to_string()}))?;
            stores.apply_seed(&pin.id, STORE, &pin.sha256, &stored)?;
        }
        let session = core.start(&profile.id).await?;
        let result = list(&session).await;
        session.close().await?;
        match id {
            "prof_model_empty" => {
                ensure!(result? == json!({"profiles":[],"count":0,"registry_revision":0}));
            }
            "prof_model_foreign" => {
                let error = result.unwrap_err();
                ensure!(
                    format!("{error:#}").contains("provider denied the operation"),
                    "{error:#}"
                );
            }
            _ => ensure!(result? == case["result"]),
        }
    }
    #[cfg(unix)]
    check_live_model_document(&core, root.path(), pin, original_profile, case).await?;
    host.utility_ports.lock().unwrap().clear();
    let args = canon(&json!({
        "source-profile": original_profile, "document": case["document"].to_string()
    }))?;
    let session =
        start_registry_read_ui(&core, &host, root.path(), &packs, LEGACY_SOURCE_SETTINGS).await?;
    let result = within_session(&session, "receipt-bound native Settings read", async {
        let wrong_pack = registry_read_from_ui(
            &session,
            LEGACY_SOURCE_SETTINGS,
            "list-models",
            &args,
            &packs[1].pin.sha256,
        )
        .await;
        ensure!(
            matches!(wrong_pack, Err(CoreError::Invalid(ref reason))
                if reason == "UI value port differs from its verified Pack receipt"),
            "a mismatched archive must be rejected"
        );
        let output = registry_read_from_ui(
            &session,
            LEGACY_SOURCE_SETTINGS,
            "list-models",
            &args,
            &pin.sha256,
        )
        .await?;
        ensure!(output == case["result"]);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    session.close().await?;
    result?;
    verify_provider_connections_from_ui(&packs).await
}

async fn verify_provider_connections_from_ui(packs: &[RegistryPack; 2]) -> Result<()> {
    const PORT: &str = "local.provider-registry.legacy-source-settings@1.0";
    const DOCUMENT: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/ui-redacted-versus-raw-host-readers/actions/host-ui-reader.store-before.json"
    );
    const EXPECTED: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/ui-redacted-versus-raw-host-readers/actions/host-ui-reader.result.json"
    );
    let provider = &packs[1].pin.sha256;
    let root = physical_temp()?;
    let host = Arc::new(Host::default());
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("data")),
        host.clone(),
    )?);
    let session = start_registry_read_ui(&core, &host, root.path(), packs, PORT).await?;
    let result = within_session(&session, "receipt-bound native connection status", async {
        let args = canon(&json!({"source-profile":"defaults","document":DOCUMENT}))?;
        let output = registry_read_from_ui(&session, PORT, "connections", &args, provider).await?;
        ensure!(output["owner_result"].as_str() == Some(EXPECTED.trim()));
        let claimed = canon(&json!({"source-profile":"other","document":DOCUMENT}))?;
        let error = registry_read_from_ui(&session, PORT, "connections", &claimed, provider)
            .await
            .unwrap_err();
        ensure!(
            matches!(error, CoreError::Step(ref step) if step.code == "denied"),
            "{error:#}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    session.close().await?;
    result
}

async fn start_registry_read_ui(
    core: &Arc<Core>,
    host: &Host,
    root: &Path,
    providers: &[RegistryPack],
    port: &str,
) -> Result<Session> {
    ensure!(host.utility_ports.lock().unwrap().is_empty());
    let mut ui_policy = registry::store_permissions();
    ui_policy.storage.private = false;
    ui_policy.ports.insert(port.into());
    let (shape, version) = port.rsplit_once('@').context("fixture port version")?;
    let ui = registry::materialize(
        root,
        serde_json::from_value(json!({
            "format":"tobkiri.pack/1", "id":"local.registry-fixture-ui", "version":"0.1.0",
            "runtime":{"kind":"data"}, "shapes":[],
            "ports":{
                "consumes":[{"shape":shape,"version":version,"optional":false}],
                "provides":[], "untyped":[]
            },
            "flows":[], "overlays":[], "stores":[], "permissions":ui_policy,
            "ui":{"entry":"ui/shell.html","ports_used":[port]}, "files":[]
        }))?,
        BTreeMap::from([("ui/shell.html".into(), b"Registry UI fixture".to_vec())]),
    )?;
    let ui_id = ui.pin.id.clone();
    let mut packs = providers.to_vec();
    packs.push(ui);
    let mut profile = registry::profile("prof_registry_ui", &packs, &[])?;
    profile.startup.ui = Some(ui_id);
    profile.user_permissions = None;
    *host.ui_enabled.lock().unwrap() = true;
    host.review_pack_permissions(&profile)?;
    core.save_profile(profile.clone(), None).await?;
    let session = core.start(&profile.id).await?;
    session.bind_ui_generation(1)?;
    host.deny_new_approvals();
    Ok(session)
}

async fn registry_read_from_ui(
    session: &Session,
    port: &str,
    op: &str,
    args: &tobkiri_core::CanonValue,
    expected: &tobkiri_core::ids::PackHash,
) -> Result<Value, CoreError> {
    let ui = session.ui_attachments()?.remove(0);
    let shape = tobkiri_core::ids::ShapeRef::parse(port)?;
    let generation = ui.generation.unwrap();
    assert!(session.declares_ui_port(&ui.session, generation, &shape)?);
    let output = session
        .ui_invoke_value_for_pack(
            UiInvokeRequest {
                session: &ui.session,
                host_session: &ui.host_session,
                generation,
                receiver: &ui.receiver,
                shape,
                op: op.parse()?,
                args,
            },
            expected,
            Instant::now() + Duration::from_secs(10),
        )
        .await?;
    Ok(serde_json::from_slice(output.as_bytes())?)
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a staged Model Registry Pack archive"]
async fn original_model_lookup_preserves_private_owner_result() -> Result<()> {
    let oracle: Value = serde_json::from_str(ORIGINAL_MODEL_READ)?;
    let cases = oracle["cases"]
        .as_array()
        .context("model Registry oracle cases")?;
    let root = physical_temp()?;
    let data = root.path().join("data");
    let original = DataRoot::open(&data)?;
    let pin = registry::pack(PACK)?.pin;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let archive = pin
        .source
        .strip_prefix("file:")
        .context("staged Model archive")?;
    let run = async |profile: &str, identifier: &str| {
        let mut inspection = core.inspect_declared_artifacts(Source::new(root.path()))?;
        let mut archive = std::fs::File::open(archive)?;
        let length = archive.metadata()?.len();
        let pack = inspection.verify_pack_archive(&mut archive, length)?;
        ensure!(pack.hash == pin.sha256);
        tobkiri_wasm::verify_legacy_model_resolve_declaration(&pack)?;
        let outcome: Result<Value> = async {
            let value = inspection
                .resolve_legacy_model(
                    &pack,
                    &data,
                    profile,
                    original_model_registry_directory(),
                    identifier,
                )
                .await?;
            let result = value
                .get_key("owner_result")
                .context("Model owner result missing")?;
            let result = result.as_str().context("Model owner result is not text")?;
            Ok(serde_json::from_str(result)?)
        }
        .await;
        inspection.finish().await?;
        outcome
    };

    for id in [
        "missing-store-resolve",
        "resolve-exact",
        "resolve-alias",
        "resolve-alias-shadows-exact",
        "resolve-alias-only-once",
        "resolve-dangling-alias",
        "resolve-disabled-alias",
    ] {
        let case = cases
            .iter()
            .find(|case| case["id"] == id)
            .context("Model oracle case")?;
        let profile = case["profile_id"].as_str().context("Model Profile")?;
        let identifier = case["identifier"].as_str().context("model identifier")?;
        let relative =
            format!("packs/rumi_model_registry_pack/profiles/{profile}/model_registry.store.json");
        let saved = (!case["document"].is_null()).then(|| case["document"].to_string());
        if let Some(document) = &saved {
            original.write_atomic(&relative, document.as_bytes())?;
        }
        let outcome = run(profile, identifier).await;
        if case["result"].is_null() {
            let error = outcome.expect_err("unknown model must preserve the owner lookup failure");
            ensure!(
                matches!(error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ModelRegistryRejected(error)) if error.code() == "not-found"),
                "{id}: {error:#}"
            );
        } else {
            ensure!(
                outcome? == case["result"],
                "Model owner result differs: {id}"
            );
        }
        if let Some(document) = saved {
            ensure!(std::fs::read(data.join(&relative))? == document.as_bytes());
            ensure!(
                !data
                    .join(&relative)
                    .with_file_name("model-registry.lock")
                    .exists()
            );
        } else {
            ensure!(!data.join("packs").exists());
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn check_live_model_document(
    core: &Arc<Core>,
    source_root: &std::path::Path,
    pin: &tobkiri_profile::PackPin,
    profile: &str,
    case: &Value,
) -> Result<()> {
    let data = source_root.join("original-user-data");
    let legacy = DataRoot::open(&data)?;
    let relative =
        format!("packs/rumi_model_registry_pack/profiles/{profile}/model_registry.store.json");
    let archive = pin
        .source
        .strip_prefix("file:")
        .context("staged Model archive")?;
    let run = || async {
        let mut inspection = core.inspect_declared_artifacts(Source::new(source_root))?;
        let budget = Arc::clone(inspection.allocation_budget()?);
        let mut archive = std::fs::File::open(archive)?;
        let length = archive.metadata()?.len();
        let pack = inspection.verify_pack_archive(&mut archive, length)?;
        ensure!(pack.hash == pin.sha256);
        let outcome: Result<CoreBuffer> = async {
            let output = inspection
                .list_legacy_model_settings(
                    &pack,
                    &data,
                    profile,
                    original_model_registry_directory(),
                )
                .await?;
            Ok(output.encode_guest(&budget)?)
        }
        .await;
        inspection.finish().await?;
        let output = outcome?;
        Ok::<Value, anyhow::Error>(serde_json::from_slice(output.as_bytes())?)
    };

    ensure!(run().await? == json!({"profiles":[],"count":0,"registry_revision":0}));
    ensure!(!data.join("packs").exists());
    let mut document = case["document"].clone();
    let before = document.to_string();
    legacy.write_atomic(&relative, before.as_bytes())?;
    ensure!(run().await? == case["result"]);
    ensure!(std::fs::read(data.join(&relative))? == before.as_bytes());

    let mut revised = case["result"].clone();
    let next_revision = document["revision"]
        .as_i64()
        .context("original Model revision")?
        + 1;
    document["revision"] = json!(next_revision);
    revised["registry_revision"] = json!(next_revision);
    legacy.write_atomic(&relative, document.to_string().as_bytes())?;
    ensure!(run().await? == revised);

    document["profile_id"] = json!("different_profile");
    legacy.write_atomic(&relative, document.to_string().as_bytes())?;
    ensure!(
        matches!(run().await.unwrap_err().downcast_ref::<NativeArtifactError>(),
        Some(NativeArtifactError::ModelRegistryRejected(error)) if error.code() == "denied")
    );
    legacy.write_atomic(&relative, b"null")?;
    ensure!(
        matches!(run().await.unwrap_err().downcast_ref::<NativeArtifactError>(),
        Some(NativeArtifactError::ModelRegistryRejected(error)) if error.code() == "invalid")
    );
    legacy.write_atomic(&relative, &vec![b' '; 1024 * 1024 + 1])?;
    ensure!(matches!(
        run()
            .await
            .unwrap_err()
            .downcast_ref::<NativeArtifactError>(),
        Some(NativeArtifactError::TooLarge)
    ));
    Ok(())
}

#[cfg(unix)]
struct Hash(String);

#[cfg(unix)]
impl NativeArtifactDeclaration for Hash {
    fn digest(&self) -> &str {
        &self.0
    }
}

#[cfg(unix)]
struct Source {
    root: PathBuf,
    declarations: BTreeMap<String, Hash>,
}

#[cfg(unix)]
impl Source {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            declarations: BTreeMap::new(),
        }
    }
}

#[cfg(unix)]
impl NativeDeclaredArtifactSource for Source {
    type Declaration = Hash;
    fn root(&self) -> &Path {
        &self.root
    }
    fn declarations(&self) -> &BTreeMap<String, Hash> {
        &self.declarations
    }
}

async fn save_provider(session: &Session, profile: &str, name: &str, revision: u64) -> Result<()> {
    let saved = call(
        session,
        PROVIDER_MANAGE,
        "apply",
        json!({"payload": {
            "operation": "save",
            "profile_id": profile,
            "expected_revision": revision,
            "record": {
                "provider_instance_id": "conn-local",
                "adapter_id": "local-openai-compatible",
                "display_name": name,
                "endpoint": "http://127.0.0.1:24580/v1",
                "credential_handle": null,
                "enabled": true
            }
        }}),
    )
    .await?;
    ensure!(saved["action"] == "saved" && saved["store_revision"] == revision + 1);
    Ok(())
}

async fn save_model(session: &Session, payload: &Value) -> Result<Value> {
    call(session, SETTINGS, "save-model", json!({"payload": payload})).await
}

fn rejected(error: &anyhow::Error, expected_code: &str) -> Result<()> {
    ensure!(
        matches!(error.downcast_ref::<CoreError>(), Some(CoreError::Step(step)) if step.code == expected_code),
        "expected {expected_code}, got {error:#}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires staged Model and Provider Registry Pack archives"]
async fn model_save_checks_both_registry_revisions_and_persists_the_token_limit() -> Result<()> {
    let root = physical_temp()?;
    let packs = packs()?;
    let profile = registry::profile("prof_model_save", &packs, &[SETTINGS, PROVIDER_MANAGE])?;
    let host = Arc::new(Host::default());
    host.utility_ports.lock().unwrap().extend([
        (SETTINGS.into(), "list-models".into()),
        (SETTINGS.into(), "save-model".into()),
        (PROVIDER_MANAGE.into(), "apply".into()),
    ]);
    host.approve_literal_user(&profile)?;
    let data = root.path().join("data");
    let core = Core::open(CoreConfig::for_test_data_root(data.clone()), host.clone())?;
    core.save_profile(profile.clone(), None).await?;
    let session = core.start(&profile.id).await?;
    let saved = async {
        ensure!(list(&session).await? == json!({"profiles":[],"count":0,"registry_revision":0}));
        save_provider(&session, profile.id.as_str(), "Local", 0).await?;
        let mut request = json!({
            "model_profile_id": "local-chat",
            "model_id": "local/chat",
            "provider_instance_id": "conn-local",
            "display_name": "Local Chat",
            "expected_revision": 0,
            "provider_registry_revision": 1
        });
        let initial = json!({
            "profiles": [{
                "profile_id": "local-chat",
                "display_name": "Local Chat",
                "model_id": "local/chat",
                "provider_id": "conn-local",
                "route_configured": true
            }],
            "count": 1,
            "registry_revision": 1
        });
        ensure!(save_model(&session, &request).await? == initial);
        ensure!(list(&session).await? == initial);

        save_provider(&session, profile.id.as_str(), "Renamed connection", 1).await?;
        let mut stale_provider = request.clone();
        stale_provider["expected_revision"] = json!(1);
        stale_provider["max_output_tokens"] = json!(512);
        let error = save_model(&session, &stale_provider)
            .await
            .expect_err("save must reject the old provider revision");
        rejected(&error, "denied")?;
        ensure!(
            list(&session).await? == initial,
            "stale provider changed saved models"
        );

        request["provider_registry_revision"] = json!(2);
        let mut stale_model = request.clone();
        stale_model["max_output_tokens"] = json!(512);
        let error = save_model(&session, &stale_model)
            .await
            .expect_err("save must reject the old model revision");
        rejected(&error, "conflict")?;
        ensure!(
            list(&session).await? == initial,
            "stale model revision changed saved models"
        );

        request["expected_revision"] = json!(1);
        ensure!(save_model(&session, &request).await? == initial);
        ensure!(
            list(&session).await? == initial,
            "selector-only repeat changed the Registry"
        );

        request["max_output_tokens"] = json!(2048);
        let mut updated = initial;
        updated["profiles"][0]["max_output_tokens"] = json!(2048);
        updated["registry_revision"] = json!(2);
        ensure!(save_model(&session, &request).await? == updated);
        ensure!(list(&session).await? == updated);

        request["expected_revision"] = json!(2);
        request["max_output_tokens"] = json!(3072);
        let mut other = request.clone();
        other["max_output_tokens"] = json!(4096);
        let (left, right) =
            tokio::join!(save_model(&session, &request), save_model(&session, &other));
        let (written, rejected_save, cap) = match (left, right) {
            (Ok(written), Err(error)) => (written, error, 3072),
            (Err(error), Ok(written)) => (written, error, 4096),
            results => anyhow::bail!("expected a single successful update: {results:?}"),
        };
        rejected(&rejected_save, "conflict")?;
        updated["profiles"][0]["max_output_tokens"] = json!(cap);
        updated["registry_revision"] = json!(3);
        ensure!(written == updated);
        ensure!(list(&session).await? == updated);
        Ok::<_, anyhow::Error>(updated)
    }
    .await;
    let closed = session.close().await;
    let expected = saved?;
    closed?;
    drop((session, core));

    let core = Arc::new(Core::open(CoreConfig::for_test_data_root(data), host)?);
    let reopened = core.start(&profile.id).await?;
    let persisted = list(&reopened).await;
    reopened.close().await?;
    ensure!(
        persisted? == expected,
        "saved model configuration changed on restart"
    );
    #[cfg(unix)]
    native_save::check_original_settings_save(core, root.path(), &packs[0].pin).await?;
    Ok(())
}

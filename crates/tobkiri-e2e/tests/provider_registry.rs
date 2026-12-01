//! Exercise the migrated provider connection Registry with a source-built component.
#[cfg(unix)]
#[path = "provider_registry/model_access_publication.rs"]
mod model_access_publication;
#[cfg(unix)]
#[path = "provider_registry/remote_publication.rs"]
mod remote_publication;
mod support;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use support::registry::{
    PROVIDER_COMMIT, PROVIDER_CONFIGURATION as CONFIGURATION,
    PROVIDER_LEGACY_CONFIGURATION as LEGACY_CONFIGURATION,
};
use support::{Host, canon, physical_temp, registry, within_session};
use tobkiri_core::{Core, CoreConfig, CoreError, Session};
#[cfg(unix)]
use tobkiri_core::{
    CoreBuffer, CoreValue, LegacyProviderRegistryRead, NativeArtifactDeclaration,
    NativeArtifactError, NativeDeclaredArtifactSource,
};
use tobkiri_gate::{EffectRequest, StoreOperation, StoreTier};
#[cfg(unix)]
use tobkiri_store::LegacyRegistryDirectory;
use tobkiri_store::{DataRoot, StoreError};

const PACK: &str = "local.provider-registry";
const RESOURCE: &str = "local.provider-registry.resource@1.0";
const MANAGE: &str = "local.provider-registry.manage@1.0";
#[cfg(unix)]
fn original_provider_registry_directory() -> LegacyRegistryDirectory {
    LegacyRegistryDirectory::parse("rumi_provider_registry_pack").unwrap()
}
#[cfg(unix)]
const LEGACY_COMMIT: &str = "local.provider-registry.legacy-configuration-commit@1.0";

fn prepared_digest(plan: &Value) -> Result<String> {
    Ok(tobkiri_canon::digest(&canon(plan)?, tobkiri_canon::Variant::StrictV1)?.to_string())
}

async fn call(session: &Session, shape: &str, operation: &str, arguments: Value) -> Result<Value> {
    let arguments = canon(&arguments)?;
    let shape_ref = shape.parse()?;
    let operation_ref = operation.parse()?;
    let reply = tokio::time::timeout(Duration::from_secs(30), async {
        if shape == PROVIDER_COMMIT {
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
    .context("provider Registry operation timed out")?
    .with_context(|| format!("provider Registry {operation} failed"))?;
    Ok(serde_json::from_slice(reply.as_bytes())?)
}

async fn snapshot(session: &Session, profile: &str) -> Result<Value> {
    call(
        session,
        RESOURCE,
        "snapshot",
        json!({"payload":{"profile_id":profile}}),
    )
    .await
}

async fn save(session: &Session, profile: &str, name: &str, revision: u64) -> Result<Value> {
    call(
        session,
        MANAGE,
        "apply",
        json!({"payload":{
            "operation":"save", "profile_id":profile, "expected_revision":revision,
            "record":{
                "provider_instance_id":"conn-local", "adapter_id":"local-openai-compatible",
                "display_name":name, "endpoint":"http://127.0.0.1:24580/v1",
                "credential_handle":null, "enabled":true
            }
        }}),
    )
    .await
}

fn local_request(original: &Value) -> Value {
    json!({"request":{
        "connection-name":original["connection_name"],
        "endpoint":original["endpoint"],
        "catalog-provider-id":original["catalog_provider_id"],
        "display-name":original["display_name"],
        "capabilities":original["capabilities"]
    }})
}

async fn verify_local_preparation(session: &Session, profile: &str) -> Result<()> {
    let oracle: Value = serde_json::from_str(include_str!(
        "../../../packs/local.provider-registry-rust/evidence/configuration-prepare-python.json"
    ))?;
    let cases = oracle["cases"]
        .as_array()
        .context("missing prepare cases")?;
    for id in ["local", "local-slash", "local-ipv6", "local-nonloopback"] {
        let case = cases
            .iter()
            .find(|case| case["id"] == id)
            .with_context(|| format!("missing prepare case {id}"))?;
        let request = local_request(&case["request"]);
        let plan = call(session, CONFIGURATION, "prepare-local", request.clone()).await;
        if case.get("error").is_some() {
            let error = plan.expect_err("a non-loopback endpoint was prepared");
            ensure!(
                format!("{error:#}").contains("provider reported invalid input"),
                "{error:#}"
            );
            continue;
        }
        let mut expected = case["result"].clone();
        expected["profile_id"] = json!(profile);
        ensure!(plan? == expected, "configuration plan differs for {id}");

        if id == "local" {
            for extra in ["key-value", "profile-id"] {
                let mut invalid = request.clone();
                invalid["request"][extra] = json!("untrusted-selection");
                ensure!(
                    call(session, CONFIGURATION, "prepare-local", invalid)
                        .await
                        .is_err(),
                    "the typed request accepted {extra}"
                );
            }
        }
    }
    Ok(())
}

async fn verify_legacy_preparation(
    core: &Arc<Core>,
    pack: &tobkiri_profile::PackPin,
    session: &Session,
    unapproved: &Session,
    profile: &str,
    fixture: &Path,
) -> Result<()> {
    const HANDLE: &str = "credential:opaque-legacy-fixture";
    let original = json!({
        "connection_name":"authoritative", "endpoint":"http://127.0.0.1:1234/v1/"
    });
    let request = local_request(&original);
    let existing = json!({
        "version":"rumi.provider-registry.store.v1", "profile_id":profile, "revision":42,
        "migration":null,
        "providers":{"provider.cloud":{
            "provider_instance_id":"provider.cloud", "adapter_id":"openai-compatible",
            "credential_handle":HANDLE, "endpoint":"https://example.invalid/v1",
            "display_name":"Existing", "enabled":true,
            "record_revision":12
        }}
    });
    let legacy_path = fixture.join("old-product");
    std::fs::create_dir(&legacy_path)?;
    let source = DataRoot::open_existing(&legacy_path)?;
    let path = format!(
        "packs/rumi_provider_registry_pack/profiles/{profile}/provider_registry.store.json"
    );
    let observe = {
        let source = source.clone();
        let path = path.clone();
        move || -> Result<Option<String>> {
            match source.read_existing_owned(&path, 1024 * 1024) {
                Ok(bytes) => Ok(Some(String::from_utf8(bytes)?)),
                Err(StoreError::NotFound) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
    };
    let arguments = |snapshot: Option<String>, preflight: Option<String>| json!({"request":request["request"],"snapshot":snapshot,"preflight":preflight});
    let prepare = |first, second| {
        call(
            session,
            LEGACY_CONFIGURATION,
            "prepare-local",
            arguments(first, second),
        )
    };
    let initial = prepare(observe()?, observe()?).await?;
    ensure!(initial["expected_revision"] == 0);
    #[cfg(unix)]
    ensure!(
        native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Prepare),
            observe.clone(),
            2
        )
        .await?
            == initial
    );
    ensure!(observe()?.is_none());

    let observed = existing.to_string();
    source.write_atomic(&path, observed.as_bytes())?;
    let verified = prepare(observe()?, observe()?).await?;
    let mut expected = call(session, CONFIGURATION, "prepare-local", request.clone()).await?;
    expected["expected_revision"] = json!(42);
    ensure!(verified == expected);
    #[cfg(unix)]
    {
        let plan = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Prepare),
            observe.clone(),
            2,
        )
        .await?;
        ensure!(plan == expected);
        ensure!(!plan.to_string().contains(HANDLE));
        ensure!(observe()?.as_deref() == Some(observed.as_str()));

        let prepared = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Validate(&plan)),
            observe.clone(),
            3,
        )
        .await?;
        ensure!(
            prepared
                == json!({
                    "expected_revision": 42,
                    "record": {
                        "provider_instance_id":"provider.authoritative",
                        "adapter_id":"local-openai-compatible",
                        "display_name":"provider.authoritative",
                        "credential_handle":null,
                        "endpoint":"http://127.0.0.1:1234/v1",
                        "enabled":true,
                        "data_residency":"unknown",
                        "health_evidence":{"status":"unknown","observed_at":null,"verified":false},
                        "metadata": {},
                        "record_revision":1
                    }
                })
        );
        ensure!(observe()?.as_deref() == Some(observed.as_str()));
        ensure!(
            call(
                session,
                LEGACY_COMMIT,
                "validate-local",
                json!({"request":request["request"],"plan":plan,"observe":{"id":1}}),
            )
            .await
            .is_err()
        );

        let mut edited = plan.clone();
        edited["request_digest"] = json!(format!("sha256:{}", "0".repeat(64)));
        let rejected = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Validate(&edited)),
            observe.clone(),
            2,
        )
        .await
        .expect_err("native commit validation accepted an altered approved plan");
        ensure!(
            matches!(
                rejected.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "denied"
            ),
            "{rejected:#}"
        );

        let mut newer = existing.clone();
        newer["revision"] = json!(43);
        let newer = newer.to_string();
        let race_source = source.clone();
        let race_path = path.clone();
        let race_document = newer.clone();
        let original_reader = observe.clone();
        let mut read_count = 0;
        let conflict = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Validate(&plan)),
            move || {
                if read_count == 2 {
                    race_source.write_atomic(&race_path, race_document.as_bytes())?;
                }
                read_count += 1;
                original_reader()
            },
            3,
        )
        .await
        .expect_err("native commit validation accepted an intervening Registry save");
        ensure!(
            matches!(
                conflict.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "conflict"
            ),
            "{conflict:#}"
        );
        ensure!(observe()?.as_deref() == Some(newer.as_str()));

        let mut invalid_request = request["request"].clone();
        invalid_request["endpoint"] = json!("https://example.invalid/v1");
        for (submitted, document, reads) in [
            (&invalid_request, observed.as_str(), 0),
            (&request["request"], "{", 1),
            (&request["request"], "null", 1),
        ] {
            source.write_atomic(&path, document.as_bytes())?;
            let error = native_legacy_configuration(
                core,
                pack,
                profile,
                fixture,
                (submitted, NativeLegacyCall::Prepare),
                observe.clone(),
                reads,
            )
            .await
            .expect_err("native PREPARE accepted an invalid request or Registry document");
            ensure!(
                matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "invalid"
                ),
                "{error:#}"
            );
            ensure!(observe()?.as_deref() == Some(document));
        }
        source.write_atomic(&path, observed.as_bytes())?;
    }
    #[cfg(not(unix))]
    let _ = (core, pack);
    ensure!(!verified.to_string().contains(HANDLE));
    ensure!(observe()?.as_deref() == Some(observed.as_str()));
    ensure!(
        call(
            unapproved,
            LEGACY_CONFIGURATION,
            "prepare-local",
            arguments(observe()?, observe()?)
        )
        .await
        .is_err()
    );

    let mut raced = existing.clone();
    raced["revision"] = json!(43);
    let raced = raced.to_string();
    let before_replacement = observe()?;
    #[cfg(unix)]
    {
        let original_reader = observe.clone();
        let replacement_source = source.clone();
        let replacement_path = path.clone();
        let mut replacement = Some(raced.clone());
        let result = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (&request["request"], NativeLegacyCall::Prepare),
            move || {
                let observed = original_reader()?;
                // Replace the fixture between PREPARE's two observations.
                if let Some(document) = replacement.take() {
                    replacement_source.write_atomic(&replacement_path, document.as_bytes())?;
                }
                Ok(observed)
            },
            2,
        )
        .await
        .expect_err("native PREPARE must reject a changed Registry revision");
        ensure!(
            matches!(
                result.downcast_ref::<NativeArtifactError>(),
                Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "conflict"
            ),
            "{result:#}"
        );
    }
    #[cfg(not(unix))]
    source.write_atomic(&path, raced.as_bytes())?;
    let after_replacement = observe()?;
    ensure!(after_replacement.as_deref() == Some(raced.as_str()));
    let conflict = prepare(before_replacement, after_replacement)
        .await
        .expect_err("preflight rejected a new Registry revision");
    ensure!(
        matches!(conflict.downcast_ref::<CoreError>(), Some(CoreError::Step(step))
        if step.code == "conflict")
    );
    #[cfg(unix)]
    {
        source.write_atomic(&path, observed.as_bytes())?;
        let frozen = prepare(observe()?, observe()?).await?;
        let physical_plan = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (
                &request["request"],
                NativeLegacyCall::PrepareFromFile(&legacy_path),
            ),
            || panic!("physical Registry preparation borrowed test observations"),
            2,
        )
        .await?;
        ensure!(physical_plan == frozen);
        let checked = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (
                &request["request"],
                NativeLegacyCall::Publish {
                    frozen: &frozen,
                    user_data: &legacy_path,
                    permitted: false,
                },
            ),
            || panic!("physical Registry publication borrowed test observations"),
            4,
        )
        .await
        .expect_err("a retired approval reached atomic rename");
        ensure!(matches!(
            checked.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Denied)
        ));
        ensure!(observe()?.as_deref() == Some(observed.as_str()));

        let published = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (
                &request["request"],
                NativeLegacyCall::Publish {
                    frozen: &frozen,
                    user_data: &legacy_path,
                    permitted: true,
                },
            ),
            || panic!("physical Registry publication borrowed test observations"),
            4,
        )
        .await?;
        ensure!(
            published == json!({"configured":true,"provider_instance_id":"provider.authoritative"})
        );
        let saved = observe()?.context("native writer omitted the original Registry")?;
        ensure!(saved.ends_with('\n'));
        let decoded: Value = serde_json::from_str(&saved)?;
        ensure!(decoded["revision"] == 43);
        ensure!(decoded["providers"]["provider.cloud"] == existing["providers"]["provider.cloud"]);
        let local = &decoded["providers"]["provider.authoritative"];
        ensure!(local["record_revision"] == 1 && local["credential_handle"].is_null());
        ensure!(local["created_at"] == local["updated_at"]);
        ensure!(
            local["updated_at"]
                .as_str()
                .is_some_and(|time| time.len() == 20 && time.ends_with('Z'))
        );
        ensure!(!legacy_path.join(format!("packs/rumi_provider_registry_pack/profiles/{profile}/locks/provider-registry.lock")).exists());

        let replayed = native_legacy_configuration(
            core,
            pack,
            profile,
            fixture,
            (
                &request["request"],
                NativeLegacyCall::Publish {
                    frozen: &frozen,
                    user_data: &legacy_path,
                    permitted: true,
                },
            ),
            || panic!("physical Registry replay borrowed test observations"),
            2,
        )
        .await
        .expect_err("a stale frozen plan triggered a second save");
        ensure!(matches!(replayed.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "denied"));
        ensure!(observe()?.as_deref() == Some(saved.as_str()));
    }
    let mut foreign = existing;
    foreign["profile_id"] = json!("prof_provider_b");
    ensure!(
        prepare(Some(observed), Some(foreign.to_string()))
            .await
            .is_err()
    );
    ensure!(prepare(Some("{".into()), None).await.is_err());
    Ok(())
}

#[cfg(unix)]
enum NativeLegacyCall<'a> {
    Prepare,
    PrepareFromFile(&'a Path),
    Validate(&'a Value),
    Publish {
        frozen: &'a Value,
        user_data: &'a Path,
        permitted: bool,
    },
}

#[cfg(unix)]
mod original_source {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub(super) enum NoDeclaration {}
    impl NativeArtifactDeclaration for NoDeclaration {
        fn digest(&self) -> &str {
            match *self {}
        }
    }

    pub(super) struct OriginalSource {
        root: PathBuf,
        declarations: BTreeMap<String, NoDeclaration>,
    }
    impl NativeDeclaredArtifactSource for OriginalSource {
        type Declaration = NoDeclaration;

        fn root(&self) -> &Path {
            &self.root
        }

        fn declarations(&self) -> &BTreeMap<String, NoDeclaration> {
            &self.declarations
        }
    }

    impl OriginalSource {
        pub(super) fn new(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
                declarations: BTreeMap::new(),
            }
        }
    }
}

#[cfg(unix)]
async fn native_legacy_configuration(
    core: &Arc<Core>,
    expected: &tobkiri_profile::PackPin,
    profile: &str,
    root: &Path,
    (request, operation): (&Value, NativeLegacyCall<'_>),
    mut observe: impl FnMut() -> Result<Option<String>> + Send + 'static,
    expected_reads: usize,
) -> Result<Value> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut inspection =
        core.inspect_declared_artifacts(original_source::OriginalSource::new(root))?;
    let budget = inspection.allocation_budget()?.clone();
    let registry = if let NativeLegacyCall::PrepareFromFile(user_data)
    | NativeLegacyCall::Publish { user_data, .. } = &operation
    {
        Some(Arc::new(std::sync::Mutex::new(Some(
            inspection.legacy_provider_registry(
                user_data,
                profile,
                original_provider_registry_directory(),
            )?,
        ))))
    } else {
        None
    };
    let read_registry = registry.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let read_count = Arc::clone(&reads);
    let outcome: Result<(CoreBuffer, Option<CoreBuffer>)> = async {
        let path = expected
            .source
            .strip_prefix("file:")
            .context("staged Provider archive")?;
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        let pack = inspection.verify_pack_archive(&mut file, length)?;
        ensure!(pack.hash == expected.sha256);
        let input = CoreValue::parse_guest(&serde_json::to_vec(request)?, &budget)?;
        let read: LegacyProviderRegistryRead = Box::new(move |budget| {
            let count = read_count.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(registry) = &read_registry {
                let mut registry = registry.lock().unwrap();
                let registry = registry.as_mut().unwrap();
                return if count == 4 {
                    registry.observe_locked(budget, || Ok(()))
                } else {
                    registry.observe(budget)
                }
                .map_err(Into::into);
            }
            Ok(observe()?
                .map(|observation| CoreBuffer::copy_from(observation.as_bytes(), budget))
                .transpose()?)
        });
        let output = match &operation {
            NativeLegacyCall::Prepare | NativeLegacyCall::PrepareFromFile(_) => {
                inspection
                    .invoke_live_legacy_provider_prepare(&pack, profile, &input, read)
                    .await?
            }
            NativeLegacyCall::Validate(plan) => {
                let plan = CoreValue::parse_guest(&serde_json::to_vec(plan)?, &budget)?;
                inspection
                    .validate_live_legacy_provider_commit(&pack, profile, &input, &plan, read)
                    .await?
            }
            NativeLegacyCall::Publish { frozen, .. } => {
                let frozen = CoreValue::parse_guest(&serde_json::to_vec(frozen)?, &budget)?;
                let staged = inspection
                    .stage_live_legacy_provider_commit(&pack, profile, &input, &frozen, read)
                    .await?;
                let document = staged
                    .get_key("document")
                    .context("staging document missing")?;
                let raw = document
                    .as_str()
                    .context("staged document is not a string")?;
                let output = staged.get_key("result").context("staged result missing")?;
                return Ok((
                    output.encode_guest(&budget)?,
                    Some(CoreBuffer::copy_from(raw.as_bytes(), &budget)?),
                ));
            }
        };
        Ok((output.encode_guest(&budget)?, None))
    }
    .await;
    inspection
        .finish()
        .await
        .context("finish native Provider configuration validation")?;
    let reads = reads.load(Ordering::Relaxed);
    ensure!(
        reads == expected_reads,
        "native Provider validation made {reads} Registry reads, expected {expected_reads}: {outcome:?}"
    );
    let (output, document) = outcome?;
    if let (NativeLegacyCall::Publish { permitted, .. }, Some(document)) = (operation, document) {
        let publication = registry.context("expected publication transaction")?;
        publication
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .publish(document.as_bytes(), || {
                if permitted {
                    Ok(())
                } else {
                    Err(NativeArtifactError::Denied)
                }
            })?;
    }
    Ok(serde_json::from_slice(output.as_bytes())?)
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a staged Provider Registry Pack archive"]
async fn original_provider_snapshot_reads_physical_owner_with_exact_projection() -> Result<()> {
    const DOCUMENT: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-evidence-and-ui-time-projection/actions/host-ui-projection.store-before.json"
    );
    const SETTINGS: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-evidence-and-ui-time-projection/actions/host-ui-projection.result.json"
    );
    const HEALTH: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-evidence-and-ui-time-projection/actions/health-verified.result.json"
    );
    const UNVERIFIED_DOCUMENT: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-unverified-and-invalid-time/actions/health-unverified.store-before.json"
    );
    const UNVERIFIED_HEALTH: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-unverified-and-invalid-time/actions/health-unverified.result.json"
    );
    const INVALID_HEALTH_DOCUMENT: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-verified-invalid-time/actions/health-verified-invalid-time.store-before.json"
    );
    const RELATIVE: &str =
        "packs/rumi_provider_registry_pack/profiles/defaults/provider_registry.store.json";
    let directory = physical_temp()?;
    let data = directory.path().join("owner");
    let original = DataRoot::open(&data)?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(directory.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let expected = registry::pack(PACK)?;
    let archive = expected
        .pin
        .source
        .strip_prefix("file:")
        .context("Pack file")?;
    #[derive(Clone, Copy)]
    enum View {
        Raw,
        Settings,
        Health,
    }
    let read = |profile: &'static str, view: View| {
        let (core, data, pin, source_root) = (&core, &data, &expected.pin, directory.path());
        async move {
            let mut inspection =
                core.inspect_declared_artifacts(original_source::OriginalSource::new(source_root))?;
            let result: Result<_> = async {
                let mut file = std::fs::File::open(archive)?;
                let length = file.metadata()?.len();
                let pack = inspection.verify_pack_archive(&mut file, length)?;
                ensure!(pack.hash == pin.sha256);
                Ok(match view {
                    View::Raw | View::Settings => {
                        tobkiri_wasm::verify_legacy_provider_snapshot_declaration(&pack)?;
                        inspection
                            .read_legacy_provider_snapshot(
                                &pack,
                                data,
                                profile,
                                original_provider_registry_directory(),
                                matches!(view, View::Settings),
                            )
                            .await?
                    }
                    View::Health => {
                        inspection
                            .read_legacy_provider_health(
                                &pack,
                                data,
                                profile,
                                original_provider_registry_directory(),
                            )
                            .await?
                    }
                })
            }
            .await;
            inspection.finish().await?;
            let result = result?;
            let owner = result
                .get_key("owner_result")
                .context("Provider owner reply")?;
            Ok::<_, anyhow::Error>(
                owner
                    .as_str()
                    .context("opaque Provider owner reply")?
                    .to_owned(),
            )
        }
    };

    ensure!(read("defaults", View::Settings).await? == r#"{"revision":0,"providers":[]}"#);
    ensure!(read("defaults", View::Health).await? == r#"{"providers":[]}"#);
    ensure!(!data.join("packs").exists());
    original.write_atomic(RELATIVE, DOCUMENT.as_bytes())?;
    let input: Value = serde_json::from_str(DOCUMENT)?;
    let raw: Value = serde_json::from_str(&read("defaults", View::Raw).await?)?;
    let records: Vec<_> = input["providers"]
        .as_object()
        .context("fixture records")?
        .values()
        .cloned()
        .collect();
    ensure!(
        raw == json!({
            "version": input["version"], "profile_id": "defaults", "revision": input["revision"],
            "providers": records,
        })
    );
    let projected: Value = serde_json::from_str(&read("defaults", View::Settings).await?)?;
    let expected_projection: Value = serde_json::from_str(SETTINGS)?;
    ensure!(projected == expected_projection);
    let health: Value = serde_json::from_str(&read("defaults", View::Health).await?)?;
    let expected_health: Value = serde_json::from_str(HEALTH)?;
    ensure!(health == expected_health);
    ensure!(std::fs::read(data.join(RELATIVE))? == DOCUMENT.as_bytes());

    let other = read("other", View::Raw).await?;
    ensure!(serde_json::from_str::<Value>(&other)?["providers"] == json!([]));
    ensure!(read("other", View::Health).await? == r#"{"providers":[]}"#);

    original.write_atomic(RELATIVE, UNVERIFIED_DOCUMENT.as_bytes())?;
    let unverified: Value = serde_json::from_str(&read("defaults", View::Health).await?)?;
    ensure!(unverified == serde_json::from_str::<Value>(UNVERIFIED_HEALTH)?);
    original.write_atomic(RELATIVE, INVALID_HEALTH_DOCUMENT.as_bytes())?;
    let invalid = read("defaults", View::Health)
        .await
        .expect_err("verified invalid observation time");
    ensure!(matches!(
        invalid.downcast_ref::<NativeArtifactError>(),
        Some(NativeArtifactError::ProviderRejected(error)) if error.code() == "invalid"
    ));
    ensure!(std::fs::read(data.join(RELATIVE))? == INVALID_HEALTH_DOCUMENT.as_bytes());

    original.write_atomic(RELATIVE, DOCUMENT.as_bytes())?;
    let owner_file = data.join(RELATIVE);
    let replaced = owner_file.with_file_name("provider-registry-fixture.json");
    std::fs::rename(&owner_file, &replaced)?;
    std::os::unix::fs::symlink(&replaced, &owner_file)?;
    for view in [View::Raw, View::Health] {
        let error = read("defaults", view).await.expect_err("owner symlink");
        ensure!(matches!(
            error.downcast_ref::<NativeArtifactError>(),
            Some(NativeArtifactError::Core(CoreError::Store(
                StoreError::Denied(_)
            )))
        ));
    }
    ensure!(std::fs::read(&replaced)? == DOCUMENT.as_bytes());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a staged Provider Registry Pack archive"]
async fn packaged_public_provider_prepare_matches_original_with_physical_registry_reads()
-> Result<()> {
    use std::{
        fs,
        io::ErrorKind,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const FIXTURE: &[u8] = include_bytes!(
        "../../../packs/local.provider-registry-rust/evidence/public-configuration-prepare-python.json"
    );
    const RELATIVE: &str =
        "packs/rumi_provider_registry_pack/profiles/defaults/provider_registry.store.json";
    let fixture: Value = serde_json::from_slice(FIXTURE)?;
    let cases = fixture["cases"]
        .as_array()
        .context("Python prepare cases")?;
    ensure!(cases.len() == 20, "incomplete Provider prepare fixture");
    let directory = physical_temp()?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(directory.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let expected = registry::pack(PACK)?;
    let archive = expected
        .pin
        .source
        .strip_prefix("file:")
        .context("Pack file")?;
    for case in cases {
        let id = case["id"].as_str().context("case id")?;
        let data = directory.path().join(id);
        let owner = DataRoot::open(&data)?;
        let path = data.join(RELATIVE);
        let digest = case["request_digest"].as_str().context("request digest")?;
        let request = case["public_request"]
            .as_object()
            .context("public request")?;
        let request: serde_json::Map<String, Value> = request
            .iter()
            .map(|(key, value)| (key.replace('_', "-"), value.clone()))
            .collect();
        let documents = case["documents"]
            .as_array()
            .context("Registry observations")?;
        let documents: Vec<Option<Vec<u8>>> = documents
            .iter()
            .map(|value| {
                (!value.is_null())
                    .then(|| serde_json::to_vec(value))
                    .transpose()
            })
            .collect::<serde_json::Result<_>>()?;
        let last_document = documents
            .last()
            .context("final Registry observation")?
            .clone();
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let owner_path = path.clone();

        let mut inspection = core
            .inspect_declared_artifacts(original_source::OriginalSource::new(directory.path()))?;
        let outcome: Result<Value> = async {
            // Each preparation has a separate, single-use inspection and Store.
            let mut file = fs::File::open(archive)?;
            let length = file.metadata()?.len();
            let pack = inspection.verify_pack_archive(&mut file, length)?;
            ensure!(
                pack.hash == expected.pin.sha256,
                "Provider Pack hash changed"
            );
            tobkiri_wasm::verify_legacy_provider_public_prepare_declaration(&pack)?;
            let budget = inspection.allocation_budget()?.clone();
            let request = CoreValue::parse_guest(&serde_json::to_vec(&request)?, &budget)?;
            let registry = inspection.legacy_provider_registry(
                &data,
                "defaults",
                original_provider_registry_directory(),
            )?;
            let mut documents = documents.into_iter();
            let mut previous = None;
            let read: LegacyProviderRegistryRead = Box::new(move |budget| {
                count.fetch_add(1, Ordering::Relaxed);
                let next = documents
                    .next()
                    .context("unexpected Registry observation")?;
                // Stage a concurrent owner change before the second physical read.
                if previous != next {
                    if let Some(bytes) = &next {
                        owner.write_atomic(RELATIVE, bytes)?;
                    } else {
                        fs::remove_file(&owner_path)?;
                    }
                    previous = next;
                }
                registry.observe(budget).map_err(Into::into)
            });
            let plan = inspection
                .invoke_live_legacy_provider_public_prepare(
                    &pack, "defaults", &request, digest, read,
                )
                .await?;
            Ok(serde_json::from_slice(
                plan.encode_guest(&budget)?.as_bytes(),
            )?)
        }
        .await;
        inspection.finish().await?;
        ensure!(
            reads.load(Ordering::Relaxed) as u64 == case["reads"].as_u64().context("read count")?,
            "{id}: unexpected physical Registry read count: {outcome:?}"
        );
        let owner_bytes = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        ensure!(
            owner_bytes == last_document,
            "{id}: preparation modified the Registry"
        );
        if let Some(expected) = case["result_json"].as_str() {
            let expected: Value = serde_json::from_str(expected)?;
            ensure!(
                outcome.with_context(|| id.to_owned())? == expected,
                "{id}: proposal differs"
            );
        } else {
            let expected_code = match (
                case["error"]["class"].as_str(),
                case["error"]["message"].as_str(),
            ) {
                (Some("ProviderRegistryConflict"), _) => "conflict",
                (Some("ValueError"), Some("provider registry profile binding is invalid")) => {
                    "denied"
                }
                (Some("ValueError"), _) => "invalid",
                _ => anyhow::bail!("{id}: unknown original error type"),
            };
            let source_reason = match id {
                "changed-route-policy" => "provider-prepare-route-changed",
                "stale-second-read" | "disappeared-second-read" => {
                    "provider-prepare-revision-stale"
                }
                "wrong-profile" => "provider-prepare-profile-invalid",
                "bad-store-version" => "provider-prepare-store-version-invalid",
                "invalid-providers" => "provider-prepare-store-invalid",
                "invalid-record" | "bad-second-record" => "provider-prepare-record-invalid",
                "invalid-existing-policy" => "provider-prepare-model-access-invalid",
                _ => anyhow::bail!("{id}: unknown original error reason"),
            };
            let error = outcome.expect_err(id);
            ensure!(
                matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ProviderRejected(error))
                        if error.code() == expected_code && error.public_prepare_code() == Some(source_reason)
                ),
                "{id}: unexpected preparation error: {error:#}"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a staged Provider Registry Pack archive"]
async fn packaged_model_access_effect_validation_preserves_original_pending_payload() -> Result<()>
{
    const FIXTURE: &[u8] = include_bytes!(
        "../../../packs/local.provider-registry-rust/evidence/model-access-effect-python.json"
    );
    let fixture: Value = serde_json::from_slice(FIXTURE)?;
    let cases = fixture["cases"].as_array().context("Model Access cases")?;
    ensure!(cases.len() == 35, "incomplete Model Access fixture");
    let directory = physical_temp()?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(directory.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let expected = registry::pack(PACK)?;
    let archive = expected
        .pin
        .source
        .strip_prefix("file:")
        .context("Pack file")?;
    for case in cases {
        let name = case["name"].as_str().context("Model Access case name")?;
        let request = serde_json::to_string(&case["request"])?;
        let plan = serde_json::to_string(&case["plan"])?;
        let mut inspection = core
            .inspect_declared_artifacts(original_source::OriginalSource::new(directory.path()))?;
        let outcome: Result<()> = async {
            let mut file = std::fs::File::open(archive)?;
            let length = file.metadata()?.len();
            let pack = inspection.verify_pack_archive(&mut file, length)?;
            ensure!(
                pack.hash == expected.pin.sha256,
                "Provider Pack hash changed"
            );
            tobkiri_wasm::verify_legacy_provider_model_access_effect_declaration(&pack)?;
            inspection
                .validate_legacy_provider_model_access_effect(&pack, &request, &plan)
                .await?;
            Ok(())
        }
        .await;
        inspection.finish().await?;
        if case["outcome"]["status"] == "ok" {
            outcome.with_context(|| name.to_owned())?;
            ensure!(
                case["outcome"]["value"]["request"] == case["request"]
                    && case["outcome"]["value"]["plan"] == case["plan"],
                "{name}: successful validation changed original input DATA"
            );
        } else {
            let expected_code = match case["outcome"]["class"].as_str() {
                Some("ValueError") => "model-access-effect-invalid",
                Some("CanonicalizationError") => "model-access-effect-canonical",
                _ => anyhow::bail!("{name}: unknown original Model Access error"),
            };
            let error = outcome.expect_err(name);
            ensure!(
                matches!(
                    error.downcast_ref::<NativeArtifactError>(),
                    Some(NativeArtifactError::ProviderRejected(error))
                        if error.code() == "invalid" && error.model_access_effect_code() == Some(expected_code)
                ),
                "{name}: unexpected Model Access validation error: {error:#}"
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires a staged Provider Registry Pack archive"]
async fn original_provider_model_access_projects_physical_policy_and_catalog() -> Result<()> {
    const DOCUMENT: &str = include_str!(
        "../../../packs/local.provider-registry-rust/evidence/original-python/cases/health-evidence-and-ui-time-projection/actions/host-ui-projection.store-before.json"
    );
    const RELATIVE: &str =
        "packs/rumi_provider_registry_pack/profiles/defaults/provider_registry.store.json";
    let directory = physical_temp()?;
    let data = directory.path().join("owner");
    let original = DataRoot::open(&data)?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(directory.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let expected = registry::pack(PACK)?;
    let archive = expected
        .pin
        .source
        .strip_prefix("file:")
        .context("Pack file")?;
    let project = |request: Value| {
        let (core, data, pin, source_root) = (&core, &data, &expected.pin, directory.path());
        async move {
            let mut inspection =
                core.inspect_declared_artifacts(original_source::OriginalSource::new(source_root))?;
            let result: Result<_> = async {
                let mut file = std::fs::File::open(archive)?;
                let length = file.metadata()?.len();
                let pack = inspection.verify_pack_archive(&mut file, length)?;
                ensure!(pack.hash == pin.sha256);
                tobkiri_wasm::verify_legacy_provider_model_access_declaration(&pack)?;
                Ok(inspection
                    .project_legacy_provider_model_access(
                        &pack,
                        data,
                        "defaults",
                        original_provider_registry_directory(),
                        &serde_json::to_string(&request)?,
                    )
                    .await?)
            }
            .await;
            inspection.finish().await?;
            let result = result?;
            let owner = result
                .get_key("owner_result")
                .context("Model Access owner reply")?;
            Ok::<Value, anyhow::Error>(serde_json::from_str(
                owner.as_str().context("opaque Model Access owner reply")?,
            )?)
        }
    };

    let mut document: Value = serde_json::from_str(DOCUMENT)?;
    let connection = &mut document["providers"]["connection/work"];
    connection["endpoint"] = json!("https://openrouter.ai/api/v1");
    connection["metadata"]["catalog_provider_id"] = json!("openrouter");
    let policy = json!({
        "version": "tobkiri.connection-model-access.v1", "mode": "explicit",
        "model_ids": ["vendor/model"],
    });
    connection["model_access"] = policy.clone();
    let encoded = serde_json::to_vec(&document)?;
    original.write_atomic(RELATIVE, &encoded)?;

    let response = project(json!({
        "phase": "policy", "provider_instance_id": "connection/work",
    }))
    .await?;
    let expected_policy = json!({
        "profile_id": "defaults", "provider_instance_id": "connection/work",
        "registry_revision": 1, "model_access": policy,
        "native_capability": "openrouter.official-filters.2026-10-07.v1",
    });
    ensure!(response == expected_policy);
    let prepared = project(json!({
        "phase": "prepare-catalog", "provider_instance_id": "connection/work",
        "discovery_filters": {"output_modalities": ["text"]}
    }))
    .await?;
    ensure!(
        prepared["result"]
            == json!({
                "provider_id": "openrouter", "discovery_filters": {"output_modalities": ["text"]},
            })
    );
    let request = json!({
        "phase": "project-catalog", "provider_instance_id": "connection/work",
        "catalog": {
            "models": [
                {"provider_id":"openrouter", "provider_model_id":"vendor/model", "display_name":"Model"},
                {"provider_id":"foreign", "provider_model_id":"foreign/model"}
            ],
            "inventory": {"openrouter": {"stale": false, "source": "openrouter_models_api_filtered"}},
        }
    });
    let projected = project(request.clone()).await?;
    ensure!(
        projected["result"]
            == json!({
                "profile_id": "defaults", "provider_instance_id": "connection/work", "status": "live",
                "models": [{"model_id":"vendor/model", "display_name":"Model"}],
            })
    );
    ensure!(projected["snapshot"] == prepared["snapshot"]);
    ensure!(std::fs::read(data.join(RELATIVE))? == encoded);

    document["revision"] = json!(2);
    original.write_atomic(RELATIVE, &serde_json::to_vec(&document)?)?;
    let changed = project(request).await?;
    ensure!(changed["snapshot"] != prepared["snapshot"]);
    ensure!(changed["result"] == projected["result"]);
    Ok(())
}

async fn verify_local_commit(
    sa: &Session,
    sb: &Session,
    host: &Host,
    profile_a: &str,
    profile_b: &str,
    request: Value,
    data: &Path,
) -> Result<()> {
    let before_a = snapshot(sa, profile_a).await?;
    let before_b = snapshot(sb, profile_b).await?;
    let plan_a = call(sa, CONFIGURATION, "prepare-local", request.clone()).await?;
    let plan_b = call(sb, CONFIGURATION, "prepare-local", request.clone()).await?;
    ensure!(plan_a["expected_revision"] == plan_b["expected_revision"]);
    let digest_a = prepared_digest(&plan_a)?;
    let digest_b = prepared_digest(&plan_b)?;
    let args_a = json!({"request":request["request"],"plan-digest":digest_a});
    let args_b = json!({"request":request["request"],"plan-digest":digest_b});
    ensure!(
        call(sb, PROVIDER_COMMIT, "execute-local", args_b.clone())
            .await
            .is_err()
    );
    ensure!(
        call(sa, PROVIDER_COMMIT, "execute-local", args_b)
            .await
            .is_err()
    );
    let mut edited = args_a.clone();
    edited["request"]["endpoint"] = json!("http://127.0.0.1:1234/v1/");
    ensure!(
        call(sa, PROVIDER_COMMIT, "execute-local", edited)
            .await
            .is_err()
    );

    let permission = (PROVIDER_COMMIT.into(), "execute-local".into());
    host.utility_ports.lock().unwrap().remove(&permission);
    let denied = call(sa, PROVIDER_COMMIT, "execute-local", args_a.clone()).await;
    host.utility_ports.lock().unwrap().insert(permission);
    ensure!(
        denied.is_err(),
        "the trusted prompt denied the exact commit"
    );
    ensure!(snapshot(sa, profile_a).await? == before_a);
    ensure!(snapshot(sb, profile_b).await? == before_b);

    verify_pending_storage_move(sa, data, profile_a, &args_a).await?;
    ensure!(snapshot(sa, profile_a).await? == before_a);

    let result = call(sa, PROVIDER_COMMIT, "execute-local", args_a.clone()).await?;
    ensure!(result == json!({"configured":true,"provider_instance_id":"provider.fixture"}));
    ensure!(
        call(sa, PROVIDER_COMMIT, "execute-local", args_a)
            .await
            .is_err()
    );
    let after = snapshot(sa, profile_a).await?;
    ensure!(after["revision"].as_u64() == before_a["revision"].as_u64().map(|r| r + 1));
    ensure!(snapshot(sb, profile_b).await? == before_b);
    Ok(())
}

async fn verify_pending_storage_move(
    session: &Session,
    data: &Path,
    profile: &str,
    arguments: &Value,
) -> Result<()> {
    let catalog = data.join("profiles").join(profile).join("data/stores.meta");
    let open_catalog = || {
        rusqlite::Connection::open_with_flags(&catalog, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
    };
    // The real Store fails closed when this isolated fixture's recovery
    // journal is damaged. The component receives its normal WIT error.
    open_catalog()?.execute(
        "INSERT INTO data_moves(id, phase, body) VALUES (?1, 'prepared', x'00')",
        ["0".repeat(64)],
    )?;
    let reported = call(session, PROVIDER_COMMIT, "execute-local", arguments.clone()).await;
    let arguments = canon(arguments)?;
    let ordinary = within_session(
        session,
        "ordinary commit with a damaged move journal",
        session.call_user_port(
            PROVIDER_COMMIT.parse()?,
            "execute-local".parse()?,
            &arguments,
        ),
    )
    .await;
    ensure!(open_catalog()?.execute("DELETE FROM data_moves WHERE id=?1", ["0".repeat(64)])? == 1);
    let reported = reported.expect_err("damaged move journal blocked the actual commit");
    ensure!(
        matches!(reported.downcast_ref::<CoreError>(), Some(CoreError::Step(step))
            if step.code == "storage-pending-data-move"
                && step.message == "storage-pending-data-move: storage move requires explicit repair; do not replay"),
        "{reported:#}"
    );
    ensure!(
        matches!(ordinary, Err(CoreError::Step(step)) if step.code == "internal"),
        "ordinary User calls keep the component's public error"
    );
    Ok(())
}

async fn verify_unknown_local_commit(
    session: &Session,
    data: &Path,
    profile: &tobkiri_canon::ids::ProfileId,
    previous_revision: u64,
) -> Result<()> {
    let request = local_request(&json!({
        "connection_name":"unknown", "endpoint":"http://127.0.0.1:1234/v1"
    }));
    let plan = call(session, CONFIGURATION, "prepare-local", request.clone()).await?;
    let arguments = json!({"request":request["request"],"plan-digest":prepared_digest(&plan)?});
    let effect = EffectRequest::Storage {
        profile: profile.clone(),
        owner: PACK.parse()?,
        store: "provider-registry".into(),
        tier: StoreTier::Private,
        operation: StoreOperation::SqlWrite,
    }
    .digest()?;
    let audit = data.join(DataRoot::profile_relative(profile, "audit.sqlite")?);
    let audit =
        rusqlite::Connection::open_with_flags(audit, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // Reject only the audit delivery after this real, already seeded Registry
    // commits its conditional UPDATE. Admission and the SQLite write still run.
    audit.execute_batch(&format!(
        "CREATE TRIGGER registry_commit_outcome_fault BEFORE INSERT ON audit
         WHEN json_extract(CAST(NEW.body AS TEXT), '$.kind') = 'outcome'
          AND json_extract(CAST(NEW.body AS TEXT), '$.payload.outcome.status') = 'succeeded'
          AND json_extract(CAST(NEW.body AS TEXT), '$.payload.effect_digest') = '{effect}'
         BEGIN SELECT RAISE(FAIL, 'fixture SQL outcome delivery failure'); END;"
    ))?;
    let result = call(session, PROVIDER_COMMIT, "execute-local", arguments).await;
    audit.execute_batch("DROP TRIGGER registry_commit_outcome_fault;")?;

    let result = result.expect_err("acknowledgment failed after the SQLite commit");
    ensure!(
        matches!(result.downcast_ref::<CoreError>(), Some(CoreError::Step(step))
            if step.code == "storage-sql-commit-unknown"
                && step.message == "storage-sql-commit-unknown: operation may have committed; do not replay"),
        "{result:#}"
    );
    let path = data.join(DataRoot::profile_relative(
        profile,
        &format!("data/{PACK}/private.sqlite"),
    )?);
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let document: String = db.query_row(
        "SELECT document FROM provider_registry WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let document: Value = serde_json::from_str(&document)?;
    ensure!(document["revision"] == previous_revision + 1);
    ensure!(
        document["providers"]["provider.unknown"]["provider_instance_id"] == "provider.unknown"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a staged Provider Registry Pack archive"]
async fn provider_registry_uses_gated_private_storage_and_profile_revisions() -> Result<()> {
    let directory = physical_temp()?;
    let packs = [registry::pack(PACK)?];
    let a = registry::profile(
        "prof_provider_a",
        &packs,
        &[
            RESOURCE,
            MANAGE,
            CONFIGURATION,
            PROVIDER_COMMIT,
            LEGACY_CONFIGURATION,
        ],
    )?;
    let b = registry::profile(
        "prof_provider_b",
        &packs,
        &[RESOURCE, MANAGE, CONFIGURATION],
    )?;
    let host = Arc::new(Host::default());
    host.utility_ports.lock().unwrap().extend([
        (RESOURCE.into(), "snapshot".into()),
        (MANAGE.into(), "apply".into()),
        (CONFIGURATION.into(), "prepare-local".into()),
    ]);
    host.approve_literal_user(&b)?;
    host.utility_ports.lock().unwrap().extend([
        (PROVIDER_COMMIT.into(), "execute-local".into()),
        (LEGACY_CONFIGURATION.into(), "prepare-local".into()),
    ]);
    host.approve_literal_user(&a)?;
    let data = directory.path().join("data");
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(data.clone()),
        host.clone(),
    )?);
    core.save_profile(a.clone(), None).await?;
    core.save_profile(b.clone(), None).await?;
    let sa = core.start(&a.id).await.context("start Profile A")?;
    let sb = match core.start(&b.id).await {
        Ok(session) => session,
        Err(error) => {
            sa.close().await?;
            return Err(error).context("start Profile B");
        }
    };
    let checked = async {
        let before = snapshot(&sa, a.id.as_str()).await?;
        ensure!(before["revision"] == 0);
        verify_local_preparation(&sa, a.id.as_str()).await?;
        verify_legacy_preparation(
            &core,
            &packs[0].pin,
            &sa,
            &sb,
            a.id.as_str(),
            directory.path(),
        )
        .await?;
        ensure!(snapshot(&sa, a.id.as_str()).await? == before);
        let local = local_request(&json!({
            "connection_name":"fixture", "endpoint":"http://127.0.0.1:1234/v1"
        }));
        save(&sa, a.id.as_str(), "Local A", 0).await?;
        let plan = call(&sa, CONFIGURATION, "prepare-local", local.clone()).await?;
        ensure!(plan["expected_revision"] == 1 && plan["profile_id"] == a.id.as_str());
        let stale = save(&sa, a.id.as_str(), "Stale A", 0).await.unwrap_err();
        ensure!(
            format!("{stale:#}").contains("provider reported a conflict"),
            "{stale:#}"
        );
        let wrong_profile = save(&sa, b.id.as_str(), "Wrong Profile", 1)
            .await
            .unwrap_err();
        ensure!(
            format!("{wrong_profile:#}").contains("provider denied"),
            "{wrong_profile:#}"
        );
        ensure!(snapshot(&sb, b.id.as_str()).await?["revision"] == 0);
        save(&sb, b.id.as_str(), "Local B", 0).await?;
        for (session, profile, expected) in [(&sa, &a, "Local A"), (&sb, &b, "Local B")] {
            let result = snapshot(session, profile.id.as_str()).await?;
            ensure!(result["revision"] == 1);
            let provider = &result["providers"][0];
            ensure!(provider["display_name"] == expected);
            ensure!(provider["credential_status"] == "not_required");
            ensure!(provider.get("credential_handle").is_none());
            ensure!(provider.get("endpoint").is_none());
        }
        verify_local_commit(&sa, &sb, &host, a.id.as_str(), b.id.as_str(), local, &data).await?;
        Ok(())
    }
    .await;
    let closed_a = sa.close().await;
    let closed_b = sb.close().await;
    checked?;
    closed_a.context("close Profile A")?;
    closed_b.context("close Profile B")?;
    drop((sa, sb, core));

    let core = Core::open(CoreConfig::for_test_data_root(data.clone()), host)?;
    let reopened = core.start(&a.id).await.context("restart Profile A")?;
    let checked = async {
        let persisted = snapshot(&reopened, a.id.as_str()).await?;
        ensure!(persisted["providers"][0]["display_name"] == "Local A");
        ensure!(persisted["revision"] == 2);
        ensure!(persisted["providers"][1]["provider_instance_id"] == "provider.fixture");
        verify_unknown_local_commit(&reopened, &data, &a.id, 2).await
    }
    .await;
    let closed = reopened.close().await;
    checked?;
    closed?;
    Ok(())
}

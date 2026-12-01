//! Replay the original post-credential save with actual native lock custody.

use super::*;
use std::{cell::Cell, fs, io};

const ORACLE: &str = include_str!(
    "../../../../packs/local.provider-registry-rust/evidence/remote-publication-python.json"
);
pub(super) const RELATIVE: &str =
    "packs/rumi_provider_registry_pack/profiles/defaults/provider_registry.store.json";

pub(super) fn field<'a>(record: &'a Value, name: &str) -> Result<&'a str> {
    record[name]
        .as_str()
        .with_context(|| format!("frozen {name}"))
}

pub(super) fn file_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[tokio::test]
#[ignore = "requires the staged Provider Registry Pack archive"]
async fn packaged_remote_publication_uses_the_original_lock_and_snapshot() -> Result<()> {
    let fixture: Value = serde_json::from_str(ORACLE)?;
    let cases = fixture["cases"]
        .as_array()
        .context("post-credential cases")?;
    ensure!(cases.len() == 25);
    let root = physical_temp()?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let pack = registry::pack(PACK)?;
    let archive = pack.pin.source.strip_prefix("file:").context("Pack path")?;
    let mut physical_cases = 0;
    for case in cases {
        let id = field(case, "id")?;
        if case["host_read_failure"] == true {
            ensure!(id == "physical-read-denied-remains-host-failure");
            continue;
        }
        physical_cases += 1;
        let data = root.path().join(id);
        let disk = DataRoot::open(&data)?;
        let path = data.join(RELATIVE);
        let lock = path
            .parent()
            .context("Registry owner path")?
            .join("locks/provider-registry.lock");
        let document = case["document"].as_str().map(str::as_bytes);
        if let Some(prior) = document {
            disk.write_atomic(RELATIVE, prior)?;
        }
        let mut file = fs::File::open(archive)?;
        let mut inspection =
            core.inspect_declared_artifacts(original_source::OriginalSource::new(root.path()))?;
        let length = file.metadata()?.len();
        let verified = inspection.verify_pack_archive(&mut file, length)?;
        ensure!(verified.hash == pack.pin.sha256);
        tobkiri_wasm::verify_legacy_remote_provider_publication_declaration(&verified)?;
        let mut owner = inspection.legacy_provider_registry(
            &data,
            field(case, "profile")?,
            original_provider_registry_directory(),
        )?;
        let prepared = field(case, "prepared_record")?;
        let handle = field(case, "credential_handle")?;
        let revision = field(case, "expected_revision")?;
        let rejected = inspection
            .stage_legacy_remote_provider_publication(&verified, &owner, prepared, handle, revision)
            .await;
        ensure!(matches!(rejected, Err(NativeArtifactError::Denied)));
        let snapshot = owner.observe_locked(inspection.allocation_budget()?, || Ok(()))?;
        ensure!(lock.is_file() && snapshot.as_ref().map(CoreBuffer::as_bytes) == document);
        if physical_cases == 1 {
            let mut other =
                core.inspect_declared_artifacts(original_source::OriginalSource::new(root.path()))?;
            let rejected = other
                .stage_legacy_remote_provider_publication(
                    &verified, &owner, prepared, handle, revision,
                )
                .await;
            ensure!(matches!(rejected, Err(NativeArtifactError::Denied)));
            other.finish().await?;
        }
        let staged = inspection
            .stage_legacy_remote_provider_publication(&verified, &owner, prepared, handle, revision)
            .await;
        inspection.finish().await?;
        ensure!(lock.is_file() && file_bytes(&path)?.as_deref() == document);
        let expected = &case["outcome"];
        if case["native_eligible"] == true && expected["status"] == "ok" {
            let staged = staged.with_context(|| id.to_owned())?;
            let owner_result = staged.get_key("owner_result").context("owner result")?;
            let reply = owner_result.as_str().context("owner result bytes")?;
            let next_document = staged.get_key("document").context("proposed document")?;
            let next = next_document.as_str().context("proposed document bytes")?;
            let result: Value = serde_json::from_str(reply)?;
            let now = field(&result["provider"], "updated_at").with_context(|| id.to_owned())?;
            let clock = case["clock"][0].as_str().context("frozen clock")?;
            ensure!(now.len() == clock.len() && now.ends_with('Z'));
            ensure!(
                !case["document"]
                    .as_str()
                    .is_some_and(|raw| raw.contains(clock))
            );
            ensure!(
                reply == field(expected, "owner_result")?.replace(clock, now),
                "{id}"
            );
            ensure!(
                next == field(expected, "document")?.replace(clock, now),
                "{id}"
            );
            if matches!(id, "openai-absent-create" | "anthropic-absent-create") {
                let checks = Cell::new(0);
                let published = owner.publish(next.as_bytes(), || {
                    checks.set(checks.get() + 1);
                    if id == "openai-absent-create" && checks.get() == 2 {
                        return Err(NativeArtifactError::Denied);
                    }
                    Ok(())
                });
                ensure!(checks.get() == 2 && !lock.exists());
                if id == "openai-absent-create" {
                    ensure!(matches!(published, Err(NativeArtifactError::Denied)));
                    ensure!(file_bytes(&path)?.as_deref() == document);
                } else {
                    published?;
                    ensure!(file_bytes(&path)?.as_deref() == Some(next.as_bytes()));
                }
                continue;
            }
        } else {
            let reason = if case["native_eligible"] == false {
                "provider-remote-publication-requires-owner"
            } else {
                match field(expected, "class")? {
                    "ValueError" => "provider-remote-publication-source-value-error",
                    "ProviderRegistryConflict" => "provider-remote-publication-source-conflict",
                    _ => "provider-remote-publication-source-failure",
                }
            };
            ensure!(
                matches!(
                    staged,
                    Err(NativeArtifactError::ProviderRejected(ref error))
                        if error.remote_provider_publication_code() == Some(reason)
                        && error.remote_provider_publication_needs_original_owner()
                            == (case["native_eligible"] == false)
                ),
                "{id}: {staged:?}"
            );
        }
        drop(owner);
        ensure!(!lock.exists() && file_bytes(&path)?.as_deref() == document);
    }
    ensure!(physical_cases == 24);
    Ok(())
}

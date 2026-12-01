//! Compare the original policy CAS through a real archive and native lock.

use super::{
    remote_publication::{RELATIVE, field, file_bytes},
    *,
};
use std::{cell::Cell, fs};

const ORACLE: &str = include_str!(
    "../../../../packs/local.provider-registry-rust/evidence/legacy-model-access-publication.python.v1.json"
);

#[tokio::test]
#[ignore = "requires the staged Provider Registry Pack archive"]
async fn packaged_model_access_proposal_preserves_original_policy_cas_and_permit() -> Result<()> {
    let fixture: Value = serde_json::from_str(ORACLE)?;
    let cases = fixture["cases"]
        .as_array()
        .context("original policy cases")?;
    ensure!(cases.len() == 22);
    let root = physical_temp()?;
    let core = Arc::new(Core::open(
        CoreConfig::for_test_data_root(root.path().join("core")),
        Arc::new(Host::default()),
    )?);
    let pack = registry::pack(PACK)?;
    let archive = pack.pin.source.strip_prefix("file:").context("Pack path")?;
    for case in cases {
        let id = field(case, "id")?;
        let data = root.path().join(id);
        let disk = DataRoot::open(&data)?;
        let path = data.join(RELATIVE);
        let lock = path
            .parent()
            .context("Registry owner path")?
            .join("locks/provider-registry.lock");
        let document = case["document"].as_str().map(str::as_bytes);
        if let Some(document) = document {
            disk.write_atomic(RELATIVE, document)?;
        }
        let mut file = fs::File::open(archive)?;
        let length = file.metadata()?.len();
        let mut inspection =
            core.inspect_declared_artifacts(original_source::OriginalSource::new(root.path()))?;
        let verified = inspection.verify_pack_archive(&mut file, length)?;
        ensure!(verified.hash == pack.pin.sha256);
        tobkiri_wasm::verify_legacy_provider_model_access_publication_declaration(&verified)?;
        let mut owner = inspection.legacy_provider_registry(
            &data,
            field(case, "profile")?,
            original_provider_registry_directory(),
        )?;
        let provider = field(case, "provider_instance_id")?;
        let policy = field(case, "policy")?;
        let revision = field(case, "expected_revision")?;
        let denied = inspection
            .stage_legacy_provider_model_access_publication(
                &verified, &owner, provider, policy, revision,
            )
            .await;
        ensure!(matches!(denied, Err(NativeArtifactError::Denied)));
        let snapshot = owner.observe_locked(inspection.allocation_budget()?, || Ok(()))?;
        ensure!(lock.is_file() && snapshot.as_ref().map(CoreBuffer::as_bytes) == document);
        if id == "ordinary-explicit-normalized-after-plan" {
            let mut other =
                core.inspect_declared_artifacts(original_source::OriginalSource::new(root.path()))?;
            let denied = other
                .stage_legacy_provider_model_access_publication(
                    &verified, &owner, provider, policy, revision,
                )
                .await;
            ensure!(matches!(denied, Err(NativeArtifactError::Denied)));
            other.finish().await?;
        }
        let staged = inspection
            .stage_legacy_provider_model_access_publication(
                &verified, &owner, provider, policy, revision,
            )
            .await;
        inspection.finish().await?;
        ensure!(lock.is_file() && file_bytes(&path)?.as_deref() == document);
        let expected = &case["outcome"];
        if case["native_eligible"] == true && expected["status"] == "ok" {
            let staged = staged.with_context(|| id.to_owned())?;
            let reply = staged.get_key("owner_result").context("owner result")?;
            let next = staged.get_key("document").context("proposed document")?;
            let reply = reply.as_str().context("owner result bytes")?;
            let next = next.as_str().context("proposed document bytes")?;
            let candidate: Value = serde_json::from_str(next)?;
            let now = field(&candidate["providers"][provider], "updated_at")?;
            let frozen_clock = case["clock"][0].as_str().context("frozen clock")?;
            ensure!(
                now.len() == frozen_clock.len() && now.ends_with('Z'),
                "{id}"
            );
            ensure!(reply == field(expected, "owner_result")?, "{id}");
            ensure!(
                next == field(expected, "document")?.replace(frozen_clock, now),
                "{id}"
            );
            if matches!(
                id,
                "ordinary-explicit-normalized-after-plan" | "raw-float-store-revision"
            ) {
                let permits = Cell::new(0);
                let deny = id == "ordinary-explicit-normalized-after-plan";
                let published =
                    owner.publish_original_provider_model_access(next.as_bytes(), || {
                        permits.set(permits.get() + 1);
                        if deny && permits.get() == 2 {
                            return Err(NativeArtifactError::Denied);
                        }
                        Ok(())
                    });
                ensure!(permits.get() == 2 && !lock.exists());
                if deny {
                    ensure!(matches!(published, Err(NativeArtifactError::Denied)));
                    ensure!(file_bytes(&path)?.as_deref() == document);
                } else {
                    published?;
                    ensure!(file_bytes(&path)?.as_deref() == Some(next.as_bytes()));
                }
                continue;
            }
        } else {
            let fallback = case["native_eligible"] == false;
            let reason = if fallback {
                "provider-model-access-publication-requires-owner"
            } else {
                match field(expected, "class")? {
                    "ValueError" => "provider-model-access-publication-source-value-error",
                    "ProviderRegistryConflict" => {
                        "provider-model-access-publication-source-conflict"
                    }
                    "KeyError" => "provider-model-access-publication-source-key-error",
                    _ => "provider-model-access-publication-source-failure",
                }
            };
            ensure!(
                matches!(staged, Err(NativeArtifactError::ProviderRejected(ref error))
                    if error.model_access_publication_code() == Some(reason)
                       && error.model_access_publication_needs_original_owner() == fallback),
                "{id}: {staged:?}"
            );
        }
        drop(owner);
        ensure!(!lock.exists() && file_bytes(&path)?.as_deref() == document);
    }
    Ok(())
}

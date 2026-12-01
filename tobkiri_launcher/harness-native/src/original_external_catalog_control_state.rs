//! Read legacy optional Pack state under the registered Setup owner.
use super::external_catalog_control_revision::control_catalog_revision;
use super::external_catalog_pack_approval::{ApprovalBinding, ReceiptReview, read_approval};
use super::external_catalog_pinned::bundled_contains;
use super::*;
use crate::original_authority::catalog::CatalogIo;
use std::sync::Mutex;
use tobkiri_canon::{CoreArray, Digest};

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Source;
const DIGEST_MISMATCH: &str = "core_runtime.pack_control_v4.PackControlDigestMismatch";
const CONFLICT: &str = "core_runtime.pack_control_v4.PackControlConflict";
const UNAVAILABLE: &str = "core_runtime.pack_control_v4.PackControlUnavailable";

struct ApprovalInputs {
    catalog: ExternalPackRead,
    revision: Digest,
    state: Option<InstallState>,
}

#[derive(Clone, Copy)]
enum PackSource<'a> {
    External(&'a RetainedPack, &'a Document),
    Bundled(&'a Document, usize),
    Pending,
}

struct InstalledPack<'a> {
    source: PackSource<'a>,
    artifact: Digest,
}

impl PublicationRead {
    /// Check every candidate root in order. None delegates an unported Pack
    /// source to the original path. Only verified superseded receipts are skipped.
    pub(crate) async fn review_registered_optional_approvals<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        loader: &Mutex<Option<CatalogIo>>,
        roots: CoreArray<'_>,
    ) -> Result<Option<CoreValue>> {
        let user_data = self.registered_pack_closure_root(owner, cancellation)?;
        let (_, candidate) = self.registered_candidate();
        let profile_id = candidate
            .workspace
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let op = self.candidate_operation(owner, cancellation)?;
        let Some(inputs) = owner.with_original_catalog_source(|source| {
            ApprovalInputs::read(&op, source.runtime, user_data, profile_id, budget)
        })??
        else {
            return Ok(None);
        };
        let mut admitted =
            CoreValue::array_builder_incremental(budget, MAX_BYTES).map_err(capacity)?;
        for pack in roots.iter() {
            op.check(STAGE)?;
            let id = pack
                .as_str()
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let receipt = owner.with_original_catalog_source(|source| {
                inputs.receipt(&op, source.runtime, user_data, profile_id, id, budget)
            })??;
            match receipt {
                None => return Ok(None),
                Some((ReceiptReview::Superseded, _)) => {}
                Some((ReceiptReview::Current(receipt), installed)) => {
                    receipt
                        .verify_current(&op, user_data, || {
                            current_content(owner, &op, budget, id, installed.source)
                        })
                        .await?;
                    verify_reviewed_artifact(&op, loader, id, &installed.artifact)?;
                    admitted.push(pack).map_err(capacity)?;
                }
            }
        }
        Ok(Some(admitted.finish().map_err(capacity)?))
    }

    /// Re-read approval state after the original resolver returns. Every
    /// optional Pack needs an artifact check, including dependency-covered Packs.
    pub(crate) async fn verify_resolved_setup_optional_approvals<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        profile_id: &str,
        roots: CoreArray<'_>,
        artifacts: CoreArray<'_>,
    ) -> Result<bool> {
        let user_data = self.registered_resolver_user_data(owner, cancellation, profile_id)?;
        let op = self.candidate_operation(owner, cancellation)?;
        let Some(inputs) = owner.with_original_catalog_source(|source| {
            ApprovalInputs::read(&op, source.runtime, user_data, profile_id, budget)
        })??
        else {
            return Ok(false);
        };
        for pack in roots.iter() {
            op.check(STAGE)?;
            let id = pack
                .as_str()
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let receipt = owner.with_original_catalog_source(|source| {
                inputs.receipt(&op, source.runtime, user_data, profile_id, id, budget)
            })??;
            match receipt {
                None => return Ok(false),
                Some((ReceiptReview::Superseded, _)) => {
                    // Unlike the first read, a selected Pack cannot disappear
                    // from the candidate after the resolver produces a Plan.
                    return Err(raw(DIGEST_MISMATCH, "approval_binding_invalid"));
                }
                Some((ReceiptReview::Current(receipt), installed)) => {
                    receipt
                        .verify_current(&op, user_data, || {
                            current_content(owner, &op, budget, id, installed.source)
                        })
                        .await?;
                }
            }
        }
        drop(inputs);
        if artifacts.is_empty() {
            return Ok(true);
        }
        // The original rereads the canonical manifests after receipt checks.
        let catalog = owner.with_original_catalog_source(|source| {
            let input = read_inputs(&op, source.runtime, user_data, budget)?;
            authenticate(&op, input, budget)
        })??;
        if catalog
            .inventory
            .as_ref()
            .is_some_and(|inventory| inventory.host_extension_pending)
        {
            return Ok(false);
        }
        for row in artifacts.iter() {
            op.check(STAGE)?;
            let id = row
                .get_index(0)
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let artifact = row
                .get_index(1)
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let id = id
                .as_str()
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let selected =
                PackSource::find(&op, budget, &catalog, id)?.ok_or_else(artifact_mismatch)?;
            if matches!(selected, PackSource::Pending) {
                return Ok(false);
            }
            let current = owner.with_original_catalog_source(|source| {
                selected.artifact(&op, budget, source.runtime, id)
            })??;
            if artifact.as_str() != Some(current.as_str()) {
                return Err(artifact_mismatch());
            }
        }
        Ok(true)
    }
}

impl ApprovalInputs {
    fn read<S: OriginalAuthorityOwner>(
        op: &Operation<'_, S>,
        runtime: &Path,
        user_data: &Path,
        profile_id: &str,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<Self>> {
        let input = read_inputs(op, runtime, user_data, budget)?;
        let catalog = authenticate_external(op, input, budget)?;
        let Some(revision) = control_catalog_revision(op, &catalog, budget)? else {
            return Ok(None);
        };
        let state = read_install_state(op, user_data, profile_id)?;
        if let (Some(inventory), Some(registry)) = (&catalog.inventory, &catalog._registry) {
            reject_bundled_collisions(op, &catalog._bundled, registry, inventory, budget)?;
        }
        if let Some(state) = &state {
            validate_installed_ids(op, budget, &catalog, state)?;
        }
        Ok(Some(Self {
            catalog,
            revision,
            state,
        }))
    }

    fn receipt<S: OriginalAuthorityOwner>(
        &self,
        op: &Operation<'_, S>,
        runtime: &Path,
        user_data: &Path,
        profile_id: &str,
        id: &str,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<(ReceiptReview, InstalledPack<'_>)>> {
        let pack = PackSource::find(op, budget, &self.catalog, id)?
            .ok_or_else(|| raw(DIGEST_MISMATCH, "optional Pack is absent from the catalog"))?;
        let Some((state, entry)) = self.state.as_ref().and_then(|state| {
            state
                .document
                .get(state.installed, id)
                .map(|entry| (state, entry))
        }) else {
            return Err(raw(CONFLICT, "Pack must be installed before activation"));
        };
        if matches!(pack, PackSource::Pending) {
            return Ok(None);
        }
        let cleanup_before = op.cleanup.receipt();
        let (content, artifact) = (|| {
            let content = pack.content(op, budget, runtime, id)?;
            let artifact = pack.artifact(op, budget, runtime, id)?;
            Ok((content, artifact))
        })()
        .map_err(|error| install_binding_error(op, id, cleanup_before, error))?;
        let record = pack.record_digest(op, budget)?;
        verify_install_binding(
            op,
            state,
            entry,
            id,
            [record.as_str(), artifact.as_str(), content.as_str()],
        )?;
        let binding = ApprovalBinding {
            profile_id,
            pack_id: id,
            catalog_revision: &self.revision,
            record_digest: &record,
        };
        let receipt = read_approval(op, user_data, binding, budget)?;
        Ok(Some((
            receipt,
            InstalledPack {
                source: pack,
                artifact,
            },
        )))
    }
}

fn current_content<S: crate::BootstrapReviewOwner>(
    owner: &S,
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    id: &str,
    pack: PackSource<'_>,
) -> Result<Digest> {
    owner
        .with_original_catalog_source(|source| pack.content(op, budget, source.runtime, id))?
        .map_err(|error| {
            if error.class == DIGEST_MISMATCH {
                raw(DIGEST_MISMATCH, "pack_integrity_invalid")
            } else {
                error
            }
        })
}

fn verify_reviewed_artifact<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    loader: &Mutex<Option<CatalogIo>>,
    id: &str,
    artifact: &Digest,
) -> Result<()> {
    let loader = loader.lock().unwrap_or_else(|error| error.into_inner());
    let selected = loader
        .as_ref()
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    selected.require_recovery_catalog(op)?;
    if selected.review_pack_digest(id)? != Some(artifact.as_str()) {
        return Err(artifact_mismatch());
    }
    Ok(())
}

fn artifact_mismatch() -> OriginalAuthorityError {
    raw(
        DIGEST_MISMATCH,
        "reviewed Pack differs from its installed artifact",
    )
}

impl<'a> PackSource<'a> {
    fn find<S: OriginalAuthorityOwner>(
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        catalog: &'a ExternalPackRead,
        id: &str,
    ) -> Result<Option<Self>> {
        if let Some(external) = catalog.selected(op, budget, id)? {
            return Ok(Some(if external.selected_normal {
                let registry = catalog
                    ._registry
                    .as_ref()
                    .expect("authenticated external Pack");
                Self::External(external, registry)
            } else {
                Self::Pending
            }));
        }
        let doc = &catalog._bundled._catalog;
        let Some(Node::Array(records)) = doc.get(doc.root, "packs").map(|node| doc.node(node))
        else {
            return Err(OriginalAuthorityError::unavailable());
        };
        for &record in records {
            charge(op, budget, id.len() + 1)?;
            let text = registry_text(doc, record, "pack_id");
            if trim_id(text).iter().copied().eq(id.chars().map(u32::from)) {
                return Ok(Some(Self::Bundled(doc, record)));
            }
        }
        Ok(None)
    }

    fn record_digest<S: OriginalAuthorityOwner>(
        self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Digest> {
        let (doc, record) = match self {
            Self::External(pack, doc) => (
                doc,
                doc.get(pack._root.entry, "catalog_record")
                    .expect("verified record"),
            ),
            Self::Bundled(doc, record) => (doc, record),
            Self::Pending => return Err(OriginalAuthorityError::unavailable()),
        };
        let bytes = json::canonical_subtree(doc, record, None, op, budget)?;
        charge(op, budget, bytes.len())?;
        Ok(Digest::hash(&bytes))
    }

    fn content<S: OriginalAuthorityOwner>(
        self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        runtime: &Path,
        id: &str,
    ) -> Result<Digest> {
        match self {
            Self::External(pack, _) => Ok(pack._content_digest.clone()),
            Self::Bundled(..) => bundled_pack_snapshot::content_digest(op, budget, runtime, id),
            Self::Pending => Err(OriginalAuthorityError::unavailable()),
        }
    }

    fn artifact<S: OriginalAuthorityOwner>(
        self,
        op: &Operation<'_, S>,
        budget: &Arc<dyn AllocationBudget>,
        runtime: &Path,
        id: &str,
    ) -> Result<Digest> {
        match self {
            Self::External(pack, _) => Ok(pack._artifact_digest.clone()),
            Self::Bundled(..) => bundled_pack_snapshot::artifact_digest(op, budget, runtime, id),
            Self::Pending => Err(OriginalAuthorityError::unavailable()),
        }
    }
}

fn install_binding_error<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    id: &str,
    cleanup_before: crate::original_authority::OriginalAuthorityCloseReceipt,
    error: OriginalAuthorityError,
) -> OriginalAuthorityError {
    if error.class == DIGEST_MISMATCH
        || error.stage == OriginalAuthorityStage::Close
        || !op.cleanup.receipt().unchanged_since(cleanup_before)
        || matches!(
            error.cause.as_ref(),
            Some(
                OriginalAuthorityCause::Capacity
                    | OriginalAuthorityCause::Cancelled
                    | OriginalAuthorityCause::Deadline
            )
        )
    {
        return error;
    }
    match op.reserve(STAGE, id.len().saturating_add(128)) {
        Ok(_funding) => caused(
            raw(
                DIGEST_MISMATCH,
                format!("installed Pack binding is stale or tampered: {id}"),
            ),
            error,
        ),
        Err(error) => error,
    }
}

struct InstallState {
    document: Funded<Document>,
    installed: usize,
}

fn read_install_state<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    user_data: &Path,
    profile_id: &str,
) -> Result<Option<InstallState>> {
    let _paths = op.reserve(
        STAGE,
        user_data
            .as_os_str()
            .len()
            .saturating_add(profile_id.len())
            .saturating_mul(8)
            .saturating_add(512),
    )?;
    let root = user_data.join("pack_control");
    op.check(STAGE)?;
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(raw_io(error, None)),
        Ok(_) => {}
    }
    let directory = Directory::capture(op, &root, false)
        .map_err(|error| install_read_error("Pack control persistence is unavailable", error))?;
    let name = format!("{profile_id}.v4.json");
    if !directory.exists(op, &name).map_err(unreadable_state)? {
        return Ok(None);
    }
    let bytes = directory.read(op, &name).map_err(unreadable_state)?;
    let document = json::decode(&bytes, op).map_err(unreadable_state)?;
    let installed = document
        .get(document.root, "installed")
        .filter(|id| document.entries(*id).is_some())
        .ok_or_else(|| raw(DIGEST_MISMATCH, "Pack control state is invalid"))?;
    Ok(Some(InstallState {
        document,
        installed,
    }))
}

fn validate_installed_ids<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    catalog: &ExternalPackRead,
    state: &InstallState,
) -> Result<()> {
    let unknown = || {
        raw(
            DIGEST_MISMATCH,
            "Pack control state contains an unknown Pack",
        )
    };
    for (key, _) in state
        .document
        .entries(state.installed)
        .expect("verified installed object")
    {
        let _funding = op.reserve(STAGE, key.0.len().saturating_mul(4).saturating_add(1))?;
        let id = key.utf8().map_err(|_| unknown())?;
        if !bundled_contains(op, budget, &catalog._bundled, &id)?
            && catalog.selected(op, budget, &id)?.is_none()
        {
            return Err(unknown());
        }
    }
    Ok(())
}

fn verify_install_binding<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    state: &InstallState,
    entry: usize,
    pack_id: &str,
    expected: [&str; 3],
) -> Result<()> {
    let matches = ["artifact_digest", "pack_artifact_digest", "content_digest"]
        .into_iter()
        .zip(expected)
        .all(|(key, value)| {
            state
                .document
                .get(entry, key)
                .is_some_and(|id| state.document.string_is(id, value))
        });
    if !matches {
        let _funding = op.reserve(STAGE, pack_id.len().saturating_add(128))?;
        return Err(raw(
            DIGEST_MISMATCH,
            format!("installed Pack binding is stale or tampered: {pack_id}"),
        ));
    }
    Ok(())
}

fn unreadable_state(error: OriginalAuthorityError) -> OriginalAuthorityError {
    install_read_error("Pack control state is unreadable", error)
}

fn install_read_error(
    message: &'static str,
    error: OriginalAuthorityError,
) -> OriginalAuthorityError {
    if matches!(
        error.cause.as_ref(),
        Some(
            OriginalAuthorityCause::Capacity
                | OriginalAuthorityCause::Cancelled
                | OriginalAuthorityCause::Deadline
        )
    ) {
        return error;
    }
    caused(raw(UNAVAILABLE, message), error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::OriginalAuthorityCloseReceipt;
    use crate::original_authority::definitions::tests::{operation, with_source};
    use serde_json::{Value, json};
    use std::os::unix::fs::symlink;

    #[test]
    fn local_pack_binding_read_allows_only_unchanged_known_outer_io() {
        let outer_publication_lock = OriginalAuthorityCloseReceipt {
            open_files: 1,
            open_connections: 0,
            uncertain: false,
        };
        assert!(outer_publication_lock.unchanged_since(outer_publication_lock));
        assert!(
            !OriginalAuthorityCloseReceipt {
                open_connections: 1,
                ..outer_publication_lock
            }
            .unchanged_since(outer_publication_lock)
        );
        assert!(
            !OriginalAuthorityCloseReceipt {
                uncertain: true,
                ..outer_publication_lock
            }
            .unchanged_since(outer_publication_lock)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn optional_install_reads_leave_absent_state_absent_and_reject_unknown_packs() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let path = source.root.join(SOURCE_CATALOG);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, br#"{"catalog_api_version":"io.tobkiri.pack-source-catalog.v1","pack_ids":["optional"],"packs":[{"pack_id":"optional","dependencies":{}}]}"#).unwrap();
            let check = |id| {
                ApprovalInputs::read(&op, &source.root, &source.root, "defaults", budget)?
                    .expect("supported catalog")
                    .receipt(&op, &source.root, &source.root, "defaults", id, budget)
                    .map(drop)
            };
            let error = check("optional").unwrap_err();
            assert_eq!(error.class, CONFLICT);
            assert_eq!(error.message, "Pack must be installed before activation");
            let control = source.root.join("pack_control");
            assert!(!control.exists());
            assert_eq!(check("absent").unwrap_err().class, DIGEST_MISMATCH);

            fs::create_dir(&control).unwrap();
            let state = control.join("defaults.v4.json");
            let unknown = br#"{"installed":{"unknown":{}}}"#;
            fs::write(&state, unknown).unwrap();
            assert_eq!(
                check("optional").unwrap_err().message,
                "Pack control state contains an unknown Pack"
            );
            assert_eq!(fs::read(&state).unwrap(), unknown);
            fs::write(
                &state,
                br#"{"installed":{"optional":{}},"legacy_field":true}"#,
            )
            .unwrap();
            assert_eq!(check("optional").unwrap_err().class, DIGEST_MISMATCH);
            fs::write(&state, br#"{"installed":[]}"#).unwrap();
            assert_eq!(
                check("optional").unwrap_err().message,
                "Pack control state is invalid"
            );
            assert!(read.receipt().verified());
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn optional_install_state_rejects_aliases_and_requires_each_binding_digest() {
        with_source(|source, read, cancellation, _| {
            let op = operation(read, source, cancellation);
            let root = source.root.join("pack_control");
            fs::create_dir_all(&root).unwrap();
            let state_path = root.join("defaults.v4.json");
            let other = source.root.join("other.json");
            fs::write(&other, br#"{"installed":{}}"#).unwrap();
            symlink(&other, &state_path).unwrap();
            assert_eq!(
                read_install_state(&op, &source.root, "defaults")
                    .err()
                    .unwrap()
                    .class,
                UNAVAILABLE
            );

            fs::remove_file(&state_path).unwrap();
            fs::write(&state_path, br#"{"installed":{"optional":{"artifact_digest":"record","pack_artifact_digest":"manifest","content_digest":"content"}}}"#).unwrap();
            let state = read_install_state(&op, &source.root, "defaults")
                .unwrap()
                .unwrap();
            let entry = state.document.get(state.installed, "optional").unwrap();
            let actual = ["record", "manifest", "content"];
            assert!(verify_install_binding(&op, &state, entry, "optional", actual).is_ok());
            for position in 0..actual.len() {
                let mut changed = actual;
                changed[position] = "stale";
                assert_eq!(
                    verify_install_binding(&op, &state, entry, "optional", changed)
                        .unwrap_err()
                        .class,
                    DIGEST_MISMATCH
                );
            }
            assert!(read.receipt().verified());
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bundled_install_binding_reaches_the_original_receipt_only_after_all_three_checks() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let runtime = &source.root;
            let id = "rumi_model_evals_pack";
            let record =
                r#"{"dependencies":{},"display_name":"評価","pack_id":"rumi_model_evals_pack"}"#
                    .as_bytes();
            let record_digest = Digest::hash(record);
            let catalog = runtime.join(SOURCE_CATALOG);
            fs::create_dir_all(catalog.parent().unwrap()).unwrap();
            let generated = json!({
                "catalog_api_version": SOURCE_VERSION, "pack_ids": [id],
                "packs": [serde_json::from_slice::<Value>(record).unwrap()],
            });
            fs::write(&catalog, serde_json::to_vec(&generated).unwrap()).unwrap();
            let actual_root = runtime.join("ecosystem").join(id);
            fs::create_dir_all(&actual_root).unwrap();
            let actual_manifest = include_bytes!(
                "../../../tobkiri_runtime/ecosystem/rumi_model_evals_pack/pack.v4.json"
            );
            fs::write(actual_root.join("pack.v4.json"), actual_manifest).unwrap();
            let parsed: Value = serde_json::from_slice(actual_manifest).unwrap();
            let artifact = parsed["pack"]["artifact_digest"].as_str().unwrap();
            let content = bundled_pack_snapshot::content_digest(&op, budget, runtime, id).unwrap();
            assert_eq!(
                bundled_pack_snapshot::artifact_digest(&op, budget, runtime, id)
                    .unwrap()
                    .as_str(),
                artifact
            );
            assert_ne!(record_digest.as_str(), artifact);
            assert_ne!(content.as_str(), artifact);

            let control = runtime.join("pack_control");
            fs::create_dir(&control).unwrap();
            let check = || {
                ApprovalInputs::read(&op, runtime, runtime, "defaults", budget)?
                    .expect("supported bundled catalog")
                    .receipt(&op, runtime, runtime, "defaults", id, budget)
                    .map(drop)
            };
            let installed = control.join("defaults.v4.json");
            let binding = json!({
                "artifact_digest": record_digest.as_str(),
                "pack_artifact_digest": artifact,
                "content_digest": content.as_str(),
            });
            let write_binding = |entry| {
                let state = json!({"installed": {(id): entry}});
                fs::write(&installed, serde_json::to_vec(&state).unwrap()).unwrap();
            };
            for key in ["artifact_digest", "pack_artifact_digest", "content_digest"] {
                let mut changed = binding.clone();
                changed[key] = json!("stale");
                write_binding(changed);
                assert!(
                    check()
                        .unwrap_err()
                        .message
                        .contains("installed Pack binding is stale")
                );
            }
            write_binding(binding);
            assert_eq!(check().unwrap_err().message, "approval_required");
            fs::write(
                actual_root.join("regular-file"),
                b"changed since installation",
            )
            .unwrap();
            assert!(
                check()
                    .unwrap_err()
                    .message
                    .contains("installed Pack binding is stale")
            );
            assert!(!control.join("approvals").exists());
            assert!(read.receipt().verified());
        });
    }
}

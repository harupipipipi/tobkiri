//! Independent direct Shell mutation proof for the original Title owner.
use super::*;

const SHAPE: &str = "local.saved-conversation.legacy-title-update";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VerifiedConversationTitleUpdateSource {
    pub(super) bundle: VerifiedOrdinarySavedBundle,
    pub(super) archive_sha256: String,
    pub(super) archive_bytes: u64,
    pub(super) manifest_sha256: String,
}

fn observe_declaration(pack: &VerifiedPack) -> Result<bool> {
    let declared = registry_port_declared(pack, SHAPE);
    if declared {
        tobkiri_wasm::verify_legacy_conversation_title_update_declaration(pack)?;
    }
    Ok(declared)
}

pub(super) fn verify_source(
    inspection: &NativeArtifactInspection<NativeApplicationSources>,
    active: &OriginalActiveProfile,
    receipt: &registry_pack_receipt::Pack,
    pack: &VerifiedPack,
    checkpoint: impl Fn() -> Result<()>,
) -> Result<Option<VerifiedConversationTitleUpdateSource>> {
    checkpoint()?;
    // An old archive without either declaration remains usable by its old owner.
    // A partial or malformed new declaration fails even without a selected grant.
    if !observe_declaration(pack)? {
        return Ok(None);
    }
    let budget = inspection.allocation_budget()?;
    let Some(choice) = OriginalConversationTitleUpdateSelection::select(active, budget)? else {
        return Ok(None);
    };
    let Some(bundle) = inspection.with_source(|sources| {
        sources.conversation_title_update_bundle(&choice, budget, &checkpoint)
    })??
    else {
        return Ok(None);
    };
    Ok(Some(VerifiedConversationTitleUpdateSource {
        bundle,
        archive_sha256: receipt.archive_sha256().to_owned(),
        archive_bytes: receipt.archive_bytes(),
        manifest_sha256: receipt.manifest_sha256().to_owned(),
    }))
}

pub(super) fn reacquire(
    inspection: &NativeArtifactInspection<NativeApplicationSources>,
    proof: &VerifiedRegistryLaunch,
    checkpoint: impl Fn() -> Result<()>,
) -> Result<VerifiedPack> {
    ensure!(
        proof.permits_conversation_title_update(),
        "admitted launch has no native Title capability"
    );
    let source = proof
        .conversation_title_update
        .as_ref()
        .context("admitted launch has no verified direct Title mutation source")?;
    checkpoint()?;
    let app_root = registry_pack_root(inspection, proof)?;
    inspection.with_source(|sources| source.bundle.require_source(sources))??;
    source
        .bundle
        .revalidate(inspection.allocation_budget()?, &checkpoint)?;
    registry_pack_receipt::verify_installed_with_conversation(
        &app_root,
        REGISTRY_RECEIPT_SHA256,
        || registry_checkpoint(inspection, &checkpoint),
        |receipt, input| {
            require_archive_receipt(
                receipt,
                &source.archive_sha256,
                source.archive_bytes,
                &source.manifest_sha256,
            )?;
            let pack = verify_registry_archive(inspection, receipt, input)?;
            tobkiri_wasm::verify_legacy_conversation_title_update_declaration(&pack)
                .map_err(io::Error::other)?;
            Ok(pack)
        },
    )
    .context("bundled direct Title mutation archive verification failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tobkiri_core::pack::{generate_manifest, verify_directory};

    struct Fixture {
        path: PathBuf,
        draft: serde_json::Value,
        wit: String,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "tobkiri-title-update-declaration-{}-{}",
                std::process::id(),
                rand::random::<u64>(),
            ));
            fs::create_dir_all(root.join("wit/deps")).unwrap();
            let path = root.canonicalize().unwrap();
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../packs/local.saved-conversation-rust");
            let draft: serde_json::Value = serde_json::from_slice(include_bytes!(
                "../../../packs/local.saved-conversation-rust/pack.draft.json"
            ))
            .unwrap();
            for file in draft["files"].as_array().unwrap() {
                let file = file.as_str().unwrap();
                match file {
                    "component.wasm" => fs::write(path.join(file), b"declaration fixture").unwrap(),
                    "wit/deps/core.wit" => fs::write(
                        path.join(file),
                        include_bytes!("../../../crates/tobkiri-wit/wit/core-v1-2/core.wit"),
                    )
                    .unwrap(),
                    _ => {
                        fs::copy(source.join(file), path.join(file)).unwrap();
                    }
                }
            }
            let wit = fs::read_to_string(path.join("wit/pack.wit")).unwrap();
            Self { path, draft, wit }
        }

        fn verify(&self, draft: &serde_json::Value) -> Result<VerifiedPack> {
            let manifest = generate_manifest(&self.path, &serde_json::to_vec(draft)?)?;
            fs::write(self.path.join("pack.json"), manifest)?;
            Ok(verify_directory(&self.path, &Default::default())?)
        }
    }

    #[test]
    fn title_declaration_is_independently_optional_and_closed() {
        let fixture = Fixture::new();
        assert!(observe_declaration(&fixture.verify(&fixture.draft).unwrap()).unwrap());
        let mut old = fixture.draft.clone();
        old["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .retain(|port| port["shape"] != SHAPE);
        assert!(observe_declaration(&fixture.verify(&old).unwrap()).is_err());
        old["shapes"]
            .as_array_mut()
            .unwrap()
            .retain(|shape| shape["name"] != SHAPE);
        assert!(!observe_declaration(&fixture.verify(&old).unwrap()).unwrap());
        let mut shape_only = fixture.draft.clone();
        shape_only["shapes"]
            .as_array_mut()
            .unwrap()
            .retain(|shape| shape["name"] != SHAPE);
        assert!(observe_declaration(&fixture.verify(&shape_only).unwrap()).is_err());
        let mut optional = fixture.draft.clone();
        optional["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|port| port["shape"] == SHAPE)
            .unwrap()["optional"] = serde_json::json!(true);
        assert!(observe_declaration(&fixture.verify(&optional).unwrap()).is_err());
    }

    #[test]
    fn title_declaration_rejects_changed_document_request_and_authority_abi() {
        let fixture = Fixture::new();
        for (from, to) in [
            ("document: string", "document: option<string>"),
            ("request: string", "request: json"),
            ("request: string)", "request: string, approved: bool)"),
        ] {
            let before = fixture.wit.find("interface legacy-title-update {").unwrap();
            let after = fixture.wit[before..].find("\n}\n").unwrap() + before;
            let mut changed = fixture.wit.clone();
            let interface = fixture.wit[before..after].replace(from, to);
            assert_ne!(interface, fixture.wit[before..after]);
            changed.replace_range(before..after, &interface);
            fs::write(fixture.path.join("wit/pack.wit"), changed).unwrap();
            assert!(
                observe_declaration(&fixture.verify(&fixture.draft).unwrap()).is_err(),
                "{from}"
            );
        }
    }

    #[test]
    fn title_capability_cannot_borrow_read_append_or_other_mutation_proofs() {
        let identity = ExecutionProfileIdentity::new(
            "defaults",
            format!("sha256:{}", "1".repeat(64)),
            "activation:title",
            format!("sha256:{}", "2".repeat(64)),
        )
        .unwrap();
        for old in [
            VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_remote_provider_publication_proof(
                identity.clone(),
                "catalog",
            ),
            VerifiedRegistryLaunch::test_conversation_append_proof_for(
                identity.clone(),
                "catalog",
                ConversationAppendCaller::SavedTurn,
            ),
        ] {
            assert!(!old.permits_conversation_title_update());
        }
        let mut title =
            VerifiedRegistryLaunch::test_conversation_title_update_proof(identity, "catalog");
        title.conversation = None;
        title.remote_provider_publication = None;
        assert!(title.permits_conversation_title_update());
        assert!(!title.permits_conversation_read(ConversationReadCaller::Shell));
        assert!(!title.permits_conversation_append_for(ConversationAppendCaller::SavedTurn));
        assert!(!title.permits_remote_provider_publication());
        let mut invalid = title.clone();
        invalid.identity.profile_id = "saved.profile".into();
        assert!(!invalid.permits_conversation_title_update());
        title.conversation_title_update = None;
        assert!(!title.permits_conversation_title_update());
    }
}

//! Remote publication depends on its original interactive execute source, not prepare grants.
use anyhow::Result;
use tobkiri_core::pack::VerifiedPack;
const SHAPE: &str = "local.provider-registry.legacy-remote-publication";
pub(super) fn observe_remote_provider_publication_declaration(pack: &VerifiedPack) -> Result<bool> {
    let declared = super::registry_port_declared(pack, SHAPE);
    if declared {
        tobkiri_wasm::verify_legacy_remote_provider_publication_declaration(pack)?;
    }
    Ok(declared)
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
                "tobkiri-remote-publication-declaration-{}-{}",
                std::process::id(),
                rand::random::<u64>(),
            ));
            fs::create_dir_all(root.join("wit/deps")).unwrap();
            let path = root.canonicalize().unwrap();
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../packs/local.provider-registry-rust");
            let draft: serde_json::Value = serde_json::from_slice(include_bytes!(
                "../../../packs/local.provider-registry-rust/pack.draft.json"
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
    fn remote_provider_publication_declaration_is_independently_optional_and_closed() {
        let fixture = Fixture::new();
        assert!(observe_remote_provider_publication_declaration(
            &fixture.verify(&fixture.draft).unwrap()
        )
        .unwrap());
        let mut old = fixture.draft.clone();
        old["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .retain(|port| port["shape"] != SHAPE);
        assert!(
            observe_remote_provider_publication_declaration(&fixture.verify(&old).unwrap())
                .is_err()
        );
        old["shapes"]
            .as_array_mut()
            .unwrap()
            .retain(|shape| shape["name"] != SHAPE);
        let old = fixture.verify(&old).unwrap();
        assert!(!observe_remote_provider_publication_declaration(&old).unwrap());
        super::super::require_provider_prepare_ports(&old).unwrap();
        let mut optional = fixture.draft.clone();
        optional["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|port| port["shape"] == SHAPE)
            .unwrap()["optional"] = serde_json::json!(true);
        assert!(observe_remote_provider_publication_declaration(
            &fixture.verify(&optional).unwrap()
        )
        .is_err());
    }

    #[test]
    fn remote_provider_publication_declaration_rejects_changed_revision_handle_or_authority_abi() {
        let fixture = Fixture::new();
        for (from, to) in [
            (
                "expected-revision: json, document: option<string>",
                "expected-revision: u64, document: option<string>",
            ),
            (
                "credential-handle: string, expected-revision",
                "credential-handle: option<string>, expected-revision",
            ),
            (
                "document: option<string>) -> result<json, error>;",
                "document: option<string>, approved: bool) -> result<json, error>;",
            ),
        ] {
            // Change only the remote interface; unrelated optional-document exports stay intact.
            let before = fixture
                .wit
                .find("interface legacy-remote-publication {")
                .unwrap();
            let after = fixture.wit[before..].find("\n}\n").unwrap() + before;
            let mut changed = fixture.wit.clone();
            let interface = fixture.wit[before..after].replace(from, to);
            assert_ne!(interface, fixture.wit[before..after]);
            changed.replace_range(before..after, &interface);
            fs::write(fixture.path.join("wit/pack.wit"), changed).unwrap();
            assert!(
                observe_remote_provider_publication_declaration(
                    &fixture.verify(&fixture.draft).unwrap()
                )
                .is_err(),
                "{from}"
            );
        }
    }

    #[test]
    fn remote_provider_publication_capability_requires_its_independent_interactive_source() {
        use crate::{
            host_contract::ExecutionProfileIdentity,
            native_harness_bootstrap::VerifiedRegistryLaunch,
        };
        let identity = ExecutionProfileIdentity::new(
            "defaults",
            format!("sha256:{}", "1".repeat(64)),
            "activation:remote-publication",
            format!("sha256:{}", "2".repeat(64)),
        )
        .unwrap();
        for old in [
            VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_model_access_effect_validation_proof(
                identity.clone(),
                "catalog",
            ),
        ] {
            assert!(!old.permits_remote_provider_publication());
        }
        let mut remote =
            VerifiedRegistryLaunch::test_remote_provider_publication_proof(identity, "catalog");
        remote.provider_prepare = None;
        remote.model_access_effect = None;
        remote.provider_snapshot = None;
        assert!(remote.permits_remote_provider_publication());
        let mut legacy_profile = remote.clone();
        legacy_profile.identity.profile_id = "saved.profile".into();
        assert!(!legacy_profile.permits_remote_provider_publication());
        remote.remote_provider_publication = None;
        assert!(!remote.permits_remote_provider_publication());
    }
}

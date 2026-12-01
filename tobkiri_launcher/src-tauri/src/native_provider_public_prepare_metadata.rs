//! The remote proposal export adds availability to the original prepare proof.

use anyhow::Result;
use tobkiri_core::pack::VerifiedPack;

const SHAPE: &str = "local.provider-registry.legacy-public-configuration-live";

pub(super) fn observe_provider_public_prepare_declaration(pack: &VerifiedPack) -> Result<bool> {
    let declared = super::registry_port_declared(pack, SHAPE);
    if declared {
        tobkiri_wasm::verify_legacy_provider_public_prepare_declaration(pack)?;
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
                "tobkiri-public-prepare-declaration-{}-{}",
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
    fn public_prepare_declaration_is_optional_but_never_partially_enabled() {
        let fixture = Fixture::new();
        let current = fixture.verify(&fixture.draft).unwrap();
        assert!(observe_provider_public_prepare_declaration(&current).unwrap());
        super::super::require_provider_prepare_ports(&current).unwrap();
        let mut previous = fixture.draft.clone();
        previous["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .retain(|port| port["shape"] != SHAPE);
        let orphan = fixture.verify(&previous).unwrap();
        assert!(observe_provider_public_prepare_declaration(&orphan).is_err());
        previous["shapes"]
            .as_array_mut()
            .unwrap()
            .retain(|shape| shape["name"] != SHAPE);
        let previous = fixture.verify(&previous).unwrap();
        assert!(!observe_provider_public_prepare_declaration(&previous).unwrap());
        super::super::require_provider_prepare_ports(&previous).unwrap();

        let mut optional = fixture.draft.clone();
        optional["ports"]["provides"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|port| port["shape"] == SHAPE)
            .unwrap()["optional"] = serde_json::json!(true);
        assert!(
            observe_provider_public_prepare_declaration(&fixture.verify(&optional).unwrap())
                .is_err()
        );
    }

    #[test]
    fn public_prepare_declaration_rejects_key_protocol_and_digest_abi_changes() {
        let fixture = Fixture::new();
        for (from, to) in [
            (
                "record public-connection {",
                "record public-connection {\n    key-value: string,",
            ),
            (
                "enum remote-protocol {",
                "enum remote-protocol {\n    local-openai-compatible,",
            ),
            ("request-digest: string", "request-digest: option<string>"),
        ] {
            let changed = fixture.wit.replace(from, to);
            assert_ne!(changed, fixture.wit);
            fs::write(fixture.path.join("wit/pack.wit"), changed).unwrap();
            let pack = fixture.verify(&fixture.draft).unwrap();
            assert!(
                observe_provider_public_prepare_declaration(&pack).is_err(),
                "{from}"
            );
            super::super::require_provider_prepare_ports(&pack).unwrap();
        }
    }

    #[test]
    fn public_prepare_capability_requires_its_existing_prepare_source() {
        use crate::{
            host_contract::ExecutionProfileIdentity,
            native_harness_bootstrap::VerifiedRegistryLaunch,
        };
        let identity = ExecutionProfileIdentity::new(
            "defaults",
            format!("sha256:{}", "1".repeat(64)),
            "activation:public-prepare",
            format!("sha256:{}", "2".repeat(64)),
        )
        .unwrap();
        let legacy = VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog");
        assert!(legacy.provider_prepare.is_some());
        assert!(!legacy.permits_provider_public_prepare());
        let mut remote =
            VerifiedRegistryLaunch::test_provider_public_prepare_proof(identity, "catalog");
        assert!(remote.permits_provider_public_prepare());
        remote.provider_prepare = None;
        assert!(!remote.permits_provider_public_prepare());
    }
}

//! The original policy save depends on a separate receipt-bound CAS proposal.

use anyhow::Result;
use tobkiri_core::pack::VerifiedPack;

const SHAPE: &str = "local.provider-registry.legacy-model-access-publication";

pub(super) fn observe_model_access_publication_declaration(pack: &VerifiedPack) -> Result<bool> {
    let declared = super::registry_port_declared(pack, SHAPE);
    if declared {
        tobkiri_wasm::verify_legacy_provider_model_access_publication_declaration(pack)?;
    }
    Ok(declared)
}

#[cfg(test)]
mod tests {
    use super::super::VerifiedRegistryLaunch;
    use crate::host_contract::ExecutionProfileIdentity;

    #[test]
    fn earlier_settings_proofs_do_not_admit_model_access_publication() {
        let identity = ExecutionProfileIdentity::new(
            "defaults",
            format!("sha256:{}", "1".repeat(64)),
            "activation:model-access",
            format!("sha256:{}", "2".repeat(64)),
        )
        .unwrap();
        for older in [
            VerifiedRegistryLaunch::test_proof(identity.clone(), "catalog"),
            VerifiedRegistryLaunch::test_model_access_effect_validation_proof(
                identity.clone(),
                "catalog",
            ),
            VerifiedRegistryLaunch::test_remote_provider_publication_proof(
                identity.clone(),
                "catalog",
            ),
        ] {
            assert!(!older.permits_model_access_publication());
        }
        let mut proof =
            VerifiedRegistryLaunch::test_model_access_publication_proof(identity, "catalog");
        proof.provider_prepare = None;
        proof.provider_snapshot = None;
        assert!(proof.permits_model_access_publication());
        assert!(!proof.permits_model_access_effect_validation());
        assert!(!proof.permits_remote_provider_publication());
        proof.identity.profile_id = "legacy.profile".into();
        assert!(!proof.permits_model_access_publication());
    }
}

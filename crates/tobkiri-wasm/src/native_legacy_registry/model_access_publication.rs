//! The locked Provider policy proposal has its own write-operation binding.
use super::super::NativeSetupStore;
use super::{
    PROVIDER_PACK, RegistryClock, RegistryExport, RegistryInput, declared_registry_component,
    declared_registry_function, validate_locked_provider_proposal,
};
use anyhow::Result;
use tobkiri_canon::CoreValue;
use tobkiri_manifest::VerifiedPack;

pub(super) const MODEL_ACCESS_PUBLICATION: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-model-access-publication@1.0",
    interface: "local:provider-registry/legacy-model-access-publication@1.0.0",
    function: "stage-model-access",
    error_subject: "legacy Model Access publication proposal",
    parameters: &[
        "provider-instance-id",
        "policy",
        "expected-revision",
        "document",
    ],
    reads: 0,
    clock: RegistryClock::WallMilliseconds(1),
};

/// Verify the receipt-bound Registry Pack's independent Model Access CAS export.
pub fn verify_legacy_provider_model_access_publication_declaration(
    pack: &VerifiedPack,
) -> Result<()> {
    declared_registry_component(pack, &MODEL_ACCESS_PUBLICATION)?;
    declared_registry_function(pack, &MODEL_ACCESS_PUBLICATION)?;
    Ok(())
}

impl<T: Send + 'static> NativeSetupStore<T> {
    /// Stage the original policy mutation using the caller's locked observation.
    /// The proposal retains original JSON and carries no ability to publish.
    pub async fn stage_legacy_provider_model_access_publication(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        provider_instance_id: &str,
        policy: &str,
        expected_revision: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        let proposal = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &MODEL_ACCESS_PUBLICATION,
                RegistryInput::LockedProviderPublication {
                    subject: provider_instance_id,
                    update: policy,
                    expected_revision,
                    document,
                },
            )
            .await?;
        validate_locked_provider_proposal(&proposal, MODEL_ACCESS_PUBLICATION.error_subject)?;
        Ok(proposal)
    }
}

pub(super) fn model_access_publication_rejection(
    export: &RegistryExport,
    code: &str,
    message: &str,
    clock_remaining: Option<u8>,
) -> (Option<&'static str>, bool) {
    if export.shape != MODEL_ACCESS_PUBLICATION.shape {
        return (None, false);
    }
    let reason = [
        (
            "invalid",
            "provider-model-access-publication-source-value-error",
        ),
        (
            "conflict",
            "provider-model-access-publication-source-conflict",
        ),
        (
            "not-found",
            "provider-model-access-publication-source-key-error",
        ),
        (
            "internal",
            "provider-model-access-publication-source-failure",
        ),
        (
            "unavailable",
            "provider-model-access-publication-requires-owner",
        ),
        ("limit-exceeded", "provider-model-access-publication-limit"),
        ("unavailable", "provider-model-access-publication-resource"),
        ("unavailable", "provider-model-access-publication-clock"),
    ]
    .into_iter()
    .find_map(|(kind, detail)| (code == kind && message == detail).then_some(detail));
    let needs_owner = clock_remaining == Some(1)
        && matches!(
            reason,
            Some(
                "provider-model-access-publication-requires-owner"
                    | "provider-model-access-publication-limit"
            )
        );
    (reason, needs_owner)
}

#[cfg(test)]
mod tests {
    use super::super::{MODEL_ACCESS_EFFECT, REMOTE_PROVIDER_PUBLICATION};
    use super::*;

    #[test]
    fn publication_reasons_are_bound_to_the_exact_export_and_code() {
        let message = "provider-model-access-publication-requires-owner";
        for other in [&MODEL_ACCESS_EFFECT, &REMOTE_PROVIDER_PUBLICATION] {
            assert_eq!(
                model_access_publication_rejection(other, "unavailable", message, Some(1)),
                (None, false)
            );
        }
        assert_eq!(
            model_access_publication_rejection(
                &MODEL_ACCESS_PUBLICATION,
                "invalid",
                message,
                Some(1)
            ),
            (None, false)
        );
        assert_eq!(
            model_access_publication_rejection(
                &MODEL_ACCESS_PUBLICATION,
                "unavailable",
                "unstructured owner data",
                Some(1),
            ),
            (None, false)
        );
    }

    #[test]
    fn owner_fallback_requires_an_explicit_compatibility_reason_and_unused_clock() {
        for (code, message, compatible) in [
            (
                "unavailable",
                "provider-model-access-publication-requires-owner",
                true,
            ),
            (
                "limit-exceeded",
                "provider-model-access-publication-limit",
                true,
            ),
            (
                "unavailable",
                "provider-model-access-publication-resource",
                false,
            ),
            (
                "conflict",
                "provider-model-access-publication-source-conflict",
                false,
            ),
        ] {
            for clock in [Some(0), Some(1), None] {
                assert_eq!(
                    model_access_publication_rejection(
                        &MODEL_ACCESS_PUBLICATION,
                        code,
                        message,
                        clock
                    ),
                    (Some(message), compatible && clock == Some(1)),
                );
            }
        }
    }
}

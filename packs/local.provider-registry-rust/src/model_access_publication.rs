//! Stage the original model-access CAS after the owner's approved reprepare.

pub use crate::legacy_publication::{PublicationError, PublicationProposal};
use crate::{
    legacy_publication::{check_input_size, stage_registry_mutation},
    state::{Clock, text},
};
use ordered_python_compat::{PyValue, loads_finite_python_json as loads};

/// Run the existing Registry mutation against the original locked observation.
///
/// The caller retains the approved plan, the lock and the final write. The
/// proposal preserves the exact original result, including its raw revision.
/// Bounds can fail after the clock, so a caller must check the clock witness
/// before returning a case to the original owner.
pub fn stage_model_access_publication(
    profile: &str,
    provider_instance_id: &str,
    policy: &str,
    expected_revision: &str,
    document: Option<&str>,
    clock: impl Clock,
) -> Result<PublicationProposal, PublicationError> {
    check_input_size(
        [provider_instance_id, policy, expected_revision]
            .into_iter()
            .chain(document),
    )?;
    let expected_revision = loads(expected_revision)?;
    if !matches!(
        &expected_revision,
        PyValue::Int(value) if value.parse::<u64>().is_ok_and(|value| value < (1_u64 << 53))
    ) {
        return Err(PublicationError::RequiresOwner);
    }
    let policy = loads(policy)?;
    stage_registry_mutation(profile, document, clock, |registry| {
        registry.set_model_access(&text(provider_instance_id), &policy, &expected_revision)
    })
}

#[cfg(test)]
mod tests;

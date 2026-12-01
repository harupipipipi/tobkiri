//! Compact authority coordinates detached from an authenticated active Profile.

use crate::OriginalActiveProfile;
use crate::OriginalSavedToolPolicyChoice;
use crate::original_provider_prepare_selection::{OriginalRoutePin, OriginalRouteSelectionError};
use std::sync::Arc;
use tobkiri_canon::{AllocationBudget, CoreRef, CoreValue, Digest};

type Result<T> = std::result::Result<T, OriginalRouteSelectionError>;
const PROFILE: &str = "defaults";
const MISSING: OriginalRouteSelectionError =
    OriginalRouteSelectionError::Inconsistent("saved Calculator authority differs from its plan");

/// Signed-origin coordinates for the ordinary saved Calculator, selected from
/// the active original Profile. Launcher also verifies its installed Bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginalSavedCalculatorAuthority {
    pub(crate) activation: String,
    pub(crate) revision: Digest,
    pub(crate) plan: Digest,
    pub(crate) snapshot: Digest,
    pub(crate) epoch: i64,
    pub(crate) broker: Digest,
    pub(crate) executor: Digest,
    pub(crate) policy: Digest,
    pub(crate) calculator: Digest,
    pub(crate) artifact: Digest,
    pub(crate) ceiling: Digest,
    pub(crate) provider: String,
    pub(crate) extension: String,
}

impl OriginalSavedToolPolicyChoice<'_> {
    /// Retain the exact legacy authority of the current Calculator edge.
    /// The signed default release uses the same requested scope on all axes.
    /// An explicit axis must agree with that scope to use this entrypoint.
    pub fn calculator_authority(
        &self,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<OriginalSavedCalculatorAuthority>> {
        let Some(calculator) = self.calculator() else {
            return Ok(None);
        };
        let active = self.active();
        let Some(ceiling) = common_ceiling(active, calculator, budget)? else {
            return Ok(None);
        };
        let [_, _, broker, executor, policy] = self.pins();
        let identity = active.identity();
        let profile = required(identity, "profile_id")?;
        if profile.as_str() != Some(PROFILE) {
            return Err(MISSING);
        }
        let activation = required(identity, "activation_id")?;
        let activation = activation.as_str().ok_or(MISSING)?;
        let epoch = required(identity, "security_epoch")?
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or(MISSING)?;
        let (broker, executor, policy, target) = (
            principal(broker),
            principal(executor),
            principal(policy),
            principal(calculator),
        );
        let (provider, extension) = provider_coordinates(
            activation,
            calculator.contract_id(),
            calculator.operation_id(),
            &executor,
            &target,
        )?;
        Ok(Some(OriginalSavedCalculatorAuthority {
            activation: activation.to_owned(),
            revision: identity_digest(identity, "profile_revision")?,
            plan: identity_digest(identity, "plan_digest")?,
            snapshot: identity_digest(active.records().0, "profile_authority_snapshot_digest")?,
            epoch,
            broker,
            executor,
            policy,
            calculator: target,
            artifact: Digest::parse(calculator.artifact_digest()).map_err(|_| MISSING)?,
            ceiling,
            provider,
            extension,
        }))
    }
}

impl OriginalSavedCalculatorAuthority {
    /// ProviderAuthority row of the signed caller-specific Profile edge.
    pub fn provider_id(&self) -> &str {
        &self.provider
    }

    /// Relative identity used by the original signed Host Extension registry.
    pub fn host_extension_id(&self) -> &str {
        &self.extension
    }
}

fn common_ceiling(
    active: &OriginalActiveProfile,
    pin: &OriginalRoutePin,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<Digest>> {
    let (profile, _, _) = active.records();
    let edges = required(profile, "requested_edges")?;
    let edges = edges.array().ok_or(MISSING)?;
    let matches = |edge: &CoreValue, field, expected| {
        edge.get_key(field)
            .is_some_and(|value| value.as_str() == Some(expected))
    };
    let mut selected = None;
    for edge in edges.iter() {
        if matches(&edge, "caller_function_id", pin.caller_function_id())
            && matches(&edge, "target_provider_id", pin.function_id())
            && matches(&edge, "contract_id", pin.contract_id())
            && matches(&edge, "operation_id", pin.operation_id())
        {
            if selected.replace(edge).is_some() {
                return Err(MISSING);
            }
        }
    }
    let edge = selected.ok_or(MISSING)?;
    let axes = edge
        .get_key("authority_axes")
        .filter(|value| value.object().is_some());
    let base = pin.requested_scope_digest();
    for (name, field) in [
        ("caller_effect", "caller_effect_scope_template"),
        ("runtime_safety", "runtime_safety_scope_template"),
        ("profile_admin", "profile_admin_scope_template"),
    ] {
        let explicit = edge
            .get_key(field)
            .filter(|value| !matches!(value.inspect(), CoreRef::Null))
            .or_else(|| axes.as_ref().and_then(|axes| axes.get_key(name)))
            .filter(|value| !matches!(value.inspect(), CoreRef::Null));
        if let Some(explicit) = explicit {
            let digest = explicit
                .digest_guest(budget)
                .map_err(|_| OriginalRouteSelectionError::Capacity)?;
            if digest.as_str() != base {
                return Ok(None);
            }
        }
    }
    Ok(Some(Digest::parse(base).map_err(|_| MISSING)?))
}

fn principal(pin: &OriginalRoutePin) -> Digest {
    let bytes = format!(
        "{{\"contract_revision_digest\":\"{}\",\"function_id\":\"{}\",\"function_implementation_digest\":\"{}\",\"operation_id\":\"{}\",\"parent_artifact_digest\":\"{}\"}}",
        pin.contract_revision_digest(),
        pin.function_id(),
        pin.function_implementation_digest(),
        pin.operation_id(),
        pin.artifact_digest(),
    );
    Digest::hash(bytes.as_bytes())
}

fn provider_coordinates(
    activation: &str,
    contract: &str,
    operation: &str,
    caller: &Digest,
    target: &Digest,
) -> Result<(String, String)> {
    let legal = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b":._-".contains(&byte))
    };
    if !legal(activation) || !legal(contract) || !legal(operation) || activation.len() > 255 {
        return Err(MISSING);
    }
    // _commit_plan_authority and _host_extension_trust_record in the original
    // Host. All fragments are exact signed identifiers, without JSON escapes.
    let contract = Digest::hash(format!("{{\"contract_id\":\"{contract}\"}}").as_bytes());
    let activation = activation.replace(':', ".");
    let operation = operation.replace('.', "-");
    let caller = &caller.hex()[..24];
    let target = &target.hex()[..24];
    let provider = format!(
        "provider.{PROFILE}.profile-host-extension.{}.{operation}.{caller}.{target}.{activation}",
        &contract.hex()[..24],
    );
    let extension = format!("host-extension.{target}.{activation}");
    if provider.len() > 255 || extension.len() > 255 {
        return Err(MISSING);
    }
    Ok((provider, extension))
}

fn required(value: &CoreValue, field: &str) -> Result<CoreValue> {
    value.get_key(field).ok_or(MISSING)
}

fn identity_digest(value: &CoreValue, field: &str) -> Result<Digest> {
    Digest::parse(required(value, field)?.as_str().ok_or(MISSING)?).map_err(|_| MISSING)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_provider_locator_matches_original_host_extension_rows() {
        // Exact principals evaluated by _commit_plan_authority for the signed
        // Calculator and Local Executor artifacts in the default release.
        let executor = Digest::parse(
            "sha256:20a0e5f55cb8a53a4052decff3262d811f9d240f424216c7242511e6a76f95b3",
        )
        .unwrap();
        let calculator = Digest::parse(
            "sha256:6721a9a748172c2a41be46504b73951720e81c43fb5d94b3119b80ad2a365c30",
        )
        .unwrap();
        let (provider, trust) = provider_coordinates(
            "activation:fixture",
            "tobkiri.service.tool.local.operation.v1",
            "rumi_default_tools_pack.calculator-evaluate",
            &executor,
            &calculator,
        )
        .unwrap();
        assert_eq!(
            provider,
            concat!(
                "provider.defaults.profile-host-extension.35798e1085b3e6a25067eeb0.",
                "rumi_default_tools_pack-calculator-evaluate.20a0e5f55cb8a53a4052decf.",
                "6721a9a748172c2a41be4650.activation.fixture",
            ),
        );
        assert_eq!(
            trust,
            "host-extension.6721a9a748172c2a41be4650.activation.fixture"
        );
    }
}

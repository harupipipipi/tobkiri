//! Frozen model-access settings DATA, without Registry or approval ownership.

use ordered_python_compat::pystrip;
use tobkiri_canon::{CanonValue, Variant};

const REQUEST_FIELDS: [&str; 4] = [
    "profile_id",
    "provider_instance_id",
    "expected_revision",
    "model_access",
];
const PLAN_FIELDS: [&str; 8] = [
    "version",
    "profile_id",
    "provider_instance_id",
    "expected_revision",
    "model_access",
    "native_capability_revision",
    "request_digest",
    "plan_digest",
];

/// A malformed frozen plan differs from a value outside strict canonical DATA.
#[derive(Debug)]
pub enum ModelAccessEffectError {
    /// The original PendingEffect validator rejects this plan.
    InvalidPlan,
    /// Preserve the existing strict canonical boundary without inventing a plan.
    Canonical(tobkiri_canon::CanonError),
}

impl From<tobkiri_canon::CanonError> for ModelAccessEffectError {
    fn from(error: tobkiri_canon::CanonError) -> Self {
        Self::Canonical(error)
    }
}

impl std::fmt::Display for ModelAccessEffectError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPlan => output.write_str("model access effect plan is invalid"),
            Self::Canonical(error) => std::fmt::Display::fmt(error, output),
        }
    }
}

impl std::error::Error for ModelAccessEffectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPlan => None,
            Self::Canonical(error) => Some(error),
        }
    }
}

/// Exact input references, checked without reading owners or granting approval.
#[derive(Debug)]
pub struct ModelAccessEffectPayload<'a> {
    pub request: &'a CanonValue,
    pub plan: &'a CanonValue,
}

/// Validate the original model-access PendingEffect's canonical DATA boundary.
///
/// The normalized plan policy need not equal the submitted policy. Digests bind
/// both exact documents; Registry freshness and execution remain the owner's job.
pub fn model_access_execute_payload<'a>(
    request: &'a CanonValue,
    plan: &'a CanonValue,
) -> Result<ModelAccessEffectPayload<'a>, ModelAccessEffectError> {
    let invalid = || ModelAccessEffectError::InvalidPlan;
    let CanonValue::Obj(request_fields) = request else {
        return Err(invalid());
    };
    let CanonValue::Obj(plan_fields) = plan else {
        return Err(invalid());
    };
    if request_fields.len() != REQUEST_FIELDS.len()
        || REQUEST_FIELDS
            .iter()
            .any(|field| !request_fields.contains_key(*field))
        || plan_fields.len() != PLAN_FIELDS.len()
        || PLAN_FIELDS
            .iter()
            .any(|field| !plan_fields.contains_key(*field))
        || plan_fields["version"] != CanonValue::Str("tobkiri.provider-model-access.plan.v1".into())
        || ["profile_id", "provider_instance_id"].iter().any(|field| {
            !matches!(&plan_fields[*field], CanonValue::Str(value) if !pystrip(value).is_empty())
                || plan_fields[*field] != request_fields[*field]
        })
        || !matches!(plan_fields["expected_revision"], CanonValue::Int(value) if (0..=(1_i64 << 53) - 1).contains(&value))
        || !same_revision(
            &plan_fields["expected_revision"],
            &request_fields["expected_revision"],
        )
        || !matches!(&plan_fields["model_access"], CanonValue::Obj(_))
    {
        return Err(invalid());
    }
    let request_digest = tobkiri_canon::digest(request, Variant::StrictV1)?;
    if !matches!(&plan_fields["request_digest"], CanonValue::Str(value) if value == request_digest.as_str())
    {
        return Err(invalid());
    }
    let mut base = plan_fields.clone();
    base.remove("plan_digest");
    let plan_digest = tobkiri_canon::digest(&CanonValue::Obj(base), Variant::StrictV1)?;
    if !matches!(&plan_fields["plan_digest"], CanonValue::Str(value) if value == plan_digest.as_str())
    {
        return Err(invalid());
    }
    Ok(ModelAccessEffectPayload { request, plan })
}

fn same_revision(plan: &CanonValue, request: &CanonValue) -> bool {
    match (plan, request) {
        (CanonValue::Int(left), CanonValue::Bool(right)) => *left == i64::from(*right),
        (CanonValue::Int(left), CanonValue::Float(right)) => *left as f64 == *right,
        _ => plan == request,
    }
}

#[cfg(test)]
mod tests;

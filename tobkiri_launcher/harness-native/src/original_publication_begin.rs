//! Prepare and persist the original journal under the confirmed publication lock.
use super::*;
use crate::BootstrapActivationCandidate;
use hmac::{Hmac, Mac};
use sha2::{Digest as _, Sha256};
use tobkiri_canon::{AllocationBudget, AllocationError, CoreBuffer, CoreValue, MAX_BYTES};

const SCHEMA: &str = "io.tobkiri.profile-publication-intent.v1";
/// Maximum bytes accepted for the seven-field Setup candidate handoff.
pub const MAX_SETUP_CANDIDATE_BYTES: usize = 4 * 1024;
const ACTIVATION_CANDIDATE_FIELDS: [&str; 7] = [
    "profile_id",
    "profile_revision",
    "activation_id",
    "plan_digest",
    "lock_digest",
    "profile_definition_digest",
    "security_epoch",
];

fn capacity(_: AllocationError) -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(OriginalAuthorityStage::Source)
}

impl PublicationRead {
    pub(crate) fn prepare_initial_publication<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        candidate: &BootstrapActivationCandidate,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<CoreValue> {
        self.prepare_publication(owner, cancellation, candidate, budget, false)
    }

    pub(super) fn prepare_registered_publication<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        candidate: &BootstrapActivationCandidate,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<CoreValue> {
        self.prepare_publication(owner, cancellation, candidate, budget, true)
    }

    fn prepare_publication<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        candidate: &BootstrapActivationCandidate,
        budget: &Arc<dyn AllocationBudget>,
        registered: bool,
    ) -> Result<CoreValue> {
        self.verify_confirmed(owner, cancellation)?;
        let confirmed = self
            .confirmed
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let approved = confirmed
            .confirmation
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if !approved
            .eq_guest(candidate.confirmation(), budget)
            .map_err(capacity)?
        {
            return Err(raw(
                crate::bootstrap_review::DENIED,
                "bootstrap activation confirmation is stale or tampered",
            ));
        }
        let op = self.candidate_operation(owner, cancellation)?;
        if !registered {
            return payload(&op, confirmed.predecessor.as_ref(), candidate, budget);
        }
        let predecessor = confirmed
            .predecessor
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let activation = registered_activation_candidate_from_confirmation(
            candidate.confirmation(),
            candidate.lock_digest(),
            candidate.definition_digest(),
            budget,
        )?;
        payload_with_candidate(&op, Some(predecessor), candidate, activation, budget)
    }
}

pub(super) fn payload<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    predecessor: Option<&active_profile::LoadedPointer>,
    candidate: &BootstrapActivationCandidate,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    let activation_candidate = activation_candidate(candidate, budget)?;
    payload_with_candidate(op, predecessor, candidate, activation_candidate, budget)
}

fn payload_with_candidate<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    predecessor: Option<&active_profile::LoadedPointer>,
    candidate: &BootstrapActivationCandidate,
    activation_candidate: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    let confirmed = candidate
        .confirmation()
        .digest_guest(budget)
        .map_err(capacity)?;
    let predecessor = match predecessor {
        Some(pointer) => {
            let bytes = json::canonical(&pointer.doc, None, op)?;
            CoreValue::parse_guest(&bytes, budget).map_err(capacity)?
        }
        None => CoreValue::null(budget).map_err(capacity)?,
    };
    CoreValue::object_shared(
        [
            (
                "schema",
                CoreValue::string(SCHEMA, budget).map_err(capacity)?,
            ),
            ("predecessor", predecessor),
            ("candidate", activation_candidate),
            (
                "confirmation_digest",
                CoreValue::string(confirmed.as_str(), budget).map_err(capacity)?,
            ),
        ]
        .into_iter()
        .map(Ok),
        budget,
    )
    .map_err(capacity)
}

pub(crate) fn activation_candidate(
    candidate: &BootstrapActivationCandidate,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    activation_candidate_from_confirmation(
        candidate.confirmation(),
        candidate.lock_digest(),
        candidate.definition_digest(),
        budget,
    )
}

/// Build the same publication identity from the fresh Setup confirmation and
/// resolver identity, before any renderer data or activation operation exists.
pub(crate) fn activation_candidate_from_confirmation(
    confirmation: &CoreValue,
    lock_digest: &Digest,
    definition_digest: &Digest,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    activation_candidate_from_confirmation_with_mode(
        confirmation,
        lock_digest,
        definition_digest,
        budget,
        false,
    )
}

/// Build the publication identity for a confirmed registered Setup update.
///
/// Its activation ID matches the original Python source-additions path while
/// keeping the same bounded seven-field candidate shape as initial Setup.
pub(crate) fn registered_activation_candidate_from_confirmation(
    confirmation: &CoreValue,
    lock_digest: &Digest,
    definition_digest: &Digest,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    activation_candidate_from_confirmation_with_mode(
        confirmation,
        lock_digest,
        definition_digest,
        budget,
        true,
    )
}

fn activation_candidate_from_confirmation_with_mode(
    confirmation: &CoreValue,
    lock_digest: &Digest,
    definition_digest: &Digest,
    budget: &Arc<dyn AllocationBudget>,
    registered: bool,
) -> Result<CoreValue> {
    let required = |name| {
        confirmation
            .get_key(name)
            .ok_or_else(|| value("confirmed publication identity is missing"))
    };
    let profile = required("profile_id")?;
    let profile_id = profile
        .as_str()
        .ok_or_else(|| value("confirmed publication Profile is invalid"))?;
    if profile_id.is_empty() || profile_id.len() > 128 {
        return Err(value("confirmed publication Profile is invalid"));
    }
    let plan = required("plan_digest")?;
    let digest = plan
        .as_str()
        .and_then(|text| Digest::parse(text).ok())
        .ok_or_else(|| value("confirmed publication Plan is invalid"))?;
    const RECONCILE: &str = "-reconcile-";
    if registered
        && profile_id
            .len()
            .checked_add(RECONCILE.len())
            .and_then(|length| length.checked_add(16))
            .is_none_or(|length| length > 128)
    {
        return Err(value("confirmed publication Profile is invalid"));
    }
    let mut activation = CoreBuffer::builder(budget, 160);
    let separator = if registered { RECONCILE } else { "-" };
    for part in [
        "activation:",
        profile_id,
        separator,
        &digest.as_str()[7..23],
    ] {
        activation.append(part.as_bytes()).map_err(capacity)?;
    }
    let activation = activation.finish().map_err(capacity)?;
    let candidate = CoreValue::object_shared(
        [
            ("profile_id", profile),
            ("profile_revision", required("profile_revision")?),
            (
                "activation_id",
                CoreValue::string_from_utf8(&activation, budget).map_err(capacity)?,
            ),
            ("plan_digest", plan),
            (
                "lock_digest",
                CoreValue::string(lock_digest.as_str(), budget).map_err(capacity)?,
            ),
            (
                "profile_definition_digest",
                CoreValue::string(definition_digest.as_str(), budget).map_err(capacity)?,
            ),
            ("security_epoch", required("security_epoch")?),
        ]
        .into_iter()
        .map(Ok),
        budget,
    )
    .map_err(capacity)?;
    validate_activation_candidate(&candidate)?;
    Ok(candidate)
}

/// Validate the complete existing publication candidate schema.
pub(super) fn validate_activation_candidate(candidate: &CoreValue) -> Result<()> {
    if candidate
        .object()
        .is_none_or(|object| object.len() != ACTIVATION_CANDIDATE_FIELDS.len())
        || ACTIVATION_CANDIDATE_FIELDS
            .iter()
            .any(|name| candidate.get_key(name).is_none())
    {
        return Err(value("native Setup publication candidate fields differ"));
    }
    for name in ["profile_id", "profile_revision", "activation_id"] {
        if candidate
            .get_key(name)
            .as_ref()
            .and_then(CoreValue::as_str)
            .is_none_or(|value| value.is_empty() || value.len() > 160 || !value.is_ascii())
        {
            return Err(value(
                "native Setup publication candidate identity is invalid",
            ));
        }
    }
    for name in ["plan_digest", "lock_digest", "profile_definition_digest"] {
        if candidate
            .get_key(name)
            .as_ref()
            .and_then(CoreValue::as_str)
            .is_none_or(|value| Digest::parse(value).is_err())
        {
            return Err(value(
                "native Setup publication candidate digest is invalid",
            ));
        }
    }
    if candidate
        .get_key("security_epoch")
        .and_then(|value| value.as_i64())
        .is_none_or(|epoch| epoch < 0)
    {
        return Err(value("native Setup publication candidate epoch is invalid"));
    }
    Ok(())
}

/// Parse only the bounded seven-field candidate exchanged with Setup UI.
pub(crate) fn parse_activation_candidate(
    bytes: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    if bytes.len() > MAX_SETUP_CANDIDATE_BYTES {
        return Err(value(
            "native Setup publication candidate exceeds its envelope",
        ));
    }
    let candidate = CoreValue::parse_guest(bytes, budget)
        .map_err(|_| value("native Setup publication candidate is invalid"))?;
    validate_activation_candidate(&candidate)?;
    Ok(candidate)
}

/// Durably record the prepared intent while borrowing the existing lock.
pub(super) fn persist_initial_intent<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    payload: CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    scope.validate(op)?;
    let directory = &scope.directory;
    if directory.exists(op, JOURNAL)? {
        return Err(value(
            "Profile publication already has an unfinished intent",
        ));
    }
    let key = synced_publication_key(op, directory)?;
    let intent = encode(op, payload, &key, budget)?;
    directory.create_publication_intent(op, intent.as_bytes())
}

pub(super) fn synced_publication_key<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    directory: &Directory,
) -> Result<Funded<Zeroizing<Vec<u8>>>> {
    let key_path = directory.publication_key_path(op)?;
    let mut generated = Zeroizing::new([0_u8; 64]);
    op.check(OriginalAuthorityStage::Key)?;
    // Let the original key loader diagnose an existing or redirected key.
    let existing = if key_path.is_symlink() || key_path.exists() {
        Some(signing_key(op, &key_path)?)
    } else {
        let mut random = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut random[..]).map_err(|_| OriginalAuthorityError::unavailable())?;
        let mut digest = Sha256::digest(&random[..]);
        for (pair, &byte) in generated.chunks_exact_mut(2).zip(digest.iter()) {
            let hex = b"0123456789abcdef";
            pair[0] = hex[usize::from(byte >> 4)];
            pair[1] = hex[usize::from(byte & 0xf)];
        }
        zeroize::Zeroize::zeroize(&mut digest[..]);
        directory.create_publication_key(op, &generated[..])?;
        None
    };
    let expected = match &existing {
        Some(existing) => existing.as_slice(),
        None => &generated[..],
    };
    directory.sync_publication_key(op)?;
    let key = signing_key(op, &key_path)?;
    if key.as_slice() != expected {
        return Err(value("Profile publication signing key changed"));
    }
    Ok(key)
}

pub(super) fn encode<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    payload: CoreValue,
    key: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    let compact = payload.encode_guest(budget).map_err(capacity)?;
    let preimage = python_default_spacing(op, compact.as_bytes())?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).map_err(|_| OriginalAuthorityError::unavailable())?;
    mac.update(&preimage);
    let hex = Digest::from_sha256(mac.finalize().into_bytes().into());
    drop((preimage, compact));
    let envelope = CoreValue::object_shared(
        [
            ("payload", payload),
            (
                "hmac",
                CoreValue::string(&hex.as_str()[7..], budget).map_err(capacity)?,
            ),
        ]
        .into_iter()
        .map(Ok),
        budget,
    )
    .map_err(capacity)?;
    let envelope = envelope.encode_guest(budget).map_err(capacity)?;
    let mut result = CoreBuffer::builder(budget, MAX_BYTES);
    result.append(envelope.as_bytes()).map_err(capacity)?;
    result.append(b"\n").map_err(capacity)?;
    result.finish().map_err(capacity)
}

#[cfg(test)]
mod candidate_tests {
    use super::*;
    use serde_json::{Value, json};
    use tobkiri_canon::{AllocationRequest, Digest};

    struct TestBudget;
    impl AllocationBudget for TestBudget {
        fn reserve(&self, _: AllocationRequest) -> std::result::Result<(), AllocationError> {
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn setup_candidate_projection_is_bounded_and_has_exactly_seven_fields() -> anyhow::Result<()> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let profile_revision = Digest::hash(b"profile");
        let plan_digest = Digest::hash(b"plan");
        let lock_digest = Digest::hash(b"lock");
        let definition_digest = Digest::hash(b"definition");
        let confirmation = CoreValue::parse_guest(
            &serde_json::to_vec(&json!({
                "profile_id": "defaults",
                "profile_revision": profile_revision.as_str(),
                "plan_digest": plan_digest.as_str(),
                "security_epoch": 3,
            }))?,
            &budget,
        )?;

        let initial = activation_candidate_from_confirmation(
            &confirmation,
            &lock_digest,
            &definition_digest,
            &budget,
        )?;
        let registered = registered_activation_candidate_from_confirmation(
            &confirmation,
            &lock_digest,
            &definition_digest,
            &budget,
        )?;
        assert_eq!(initial.object().map(|fields| fields.len()), Some(7));
        assert_eq!(registered.object().map(|fields| fields.len()), Some(7));
        let plan_prefix = &plan_digest.as_str()[7..23];
        let initial_id = format!("activation:defaults-{plan_prefix}");
        let registered_id = format!("activation:defaults-reconcile-{plan_prefix}");
        assert_eq!(
            initial
                .get_key("activation_id")
                .as_ref()
                .and_then(CoreValue::as_str),
            Some(initial_id.as_str())
        );
        assert_eq!(
            registered
                .get_key("activation_id")
                .as_ref()
                .and_then(CoreValue::as_str),
            Some(registered_id.as_str())
        );
        for candidate in [&initial, &registered] {
            let bytes = candidate.encode_guest(&budget)?;
            let parsed = parse_activation_candidate(bytes.as_bytes(), &budget)?;
            assert!(parsed.eq_guest(candidate, &budget)?);
        }

        let too_long_registered_id = CoreValue::parse_guest(
            &serde_json::to_vec(&json!({
                "profile_id": format!("{}x", "a".repeat(101)),
                "profile_revision": profile_revision.as_str(),
                "plan_digest": plan_digest.as_str(),
                "security_epoch": 3,
            }))?,
            &budget,
        )?;
        assert!(
            registered_activation_candidate_from_confirmation(
                &too_long_registered_id,
                &lock_digest,
                &definition_digest,
                &budget,
            )
            .is_err()
        );

        let bytes = initial.encode_guest(&budget)?;

        let mut malformed: Value = serde_json::from_slice(bytes.as_bytes())?;
        malformed["extra"] = json!(true);
        let bytes = serde_json::to_vec(&malformed)?;
        assert!(parse_activation_candidate(&bytes, &budget).is_err());

        malformed.as_object_mut().unwrap().remove("extra");
        malformed.as_object_mut().unwrap().remove("lock_digest");
        let bytes = serde_json::to_vec(&malformed)?;
        assert!(parse_activation_candidate(&bytes, &budget).is_err());
        assert!(
            parse_activation_candidate(&vec![b' '; MAX_SETUP_CANDIDATE_BYTES + 1], &budget)
                .is_err()
        );
        Ok(())
    }
}

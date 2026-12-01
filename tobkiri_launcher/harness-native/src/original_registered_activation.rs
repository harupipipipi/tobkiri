//! Confirmed reconciliation of an already registered Setup Profile.
use super::*;

pub(crate) struct RegisteredPublication<'a> {
    pub(crate) activation: SetupPublication<'a>,
    pub(crate) include_source_additions: bool,
}

impl PublicationRead {
    /// Match the original resolved source and check a reviewed Pack pin before
    /// opening the independent Host catalog call.
    pub(crate) fn verify_registered_publication_source<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        candidate: &BootstrapActivationCandidate,
        loader: &Mutex<Option<CatalogIo>>,
    ) -> Result<CoreValue> {
        self.verify_confirmed(owner, cancellation)?;
        let op = self.candidate_operation(owner, cancellation)?;
        let (root, approved) = self.registered_candidate();
        let profile_id = approved
            .workspace
            .file_name()
            .and_then(|id| id.to_str())
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let catalog = loader.lock().unwrap_or_else(|error| error.into_inner());
        let catalog = catalog
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let source = catalog.resolved_review_profile(&op, profile_id)?;
        let capacity = |_| OriginalAuthorityError::capacity(OriginalAuthorityStage::Source);
        if &source.digest_guest(budget).map_err(capacity)? != candidate.definition_digest() {
            return Err(raw(
                recovery_workspace::APP_DENIED,
                "bootstrap target changed after confirmation",
            ));
        }
        if let Some(binding) = candidate.confirmation().get_key("pack_pin_predecessor") {
            definitions::require_pack_pin_current(&op, root, &source, &binding, catalog, budget)?;
        }
        Ok(source)
    }

    pub(crate) async fn activate_registered<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        registered: RegisteredPublication<'_>,
    ) -> Result<()> {
        let input = registered.activation;
        let payload =
            self.prepare_registered_publication(owner, cancellation, input.candidate, budget)?;
        let confirmed = self
            .confirmed
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let scope = &confirmed.scope;
        let root = scope
            .directory
            .profiles_user_data()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let op = self.candidate_operation(owner, cancellation)?;
        let target = payload
            .get_key("candidate")
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        require_core_ready(&op, scope, &target, input.expected_core, budget)?;
        let (profile, activation_id) = activation_identity(&target)?;
        let profile_id = profile
            .as_str()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let activation_id = activation_id
            .as_str()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        let (_, retained) = self.registered_candidate();
        let locked = confirmed
            .predecessor
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        if !locked.profile_id().is(profile_id)
            || retained.workspace.file_name().and_then(|id| id.to_str()) != Some(profile_id)
        {
            return Err(OriginalAuthorityError::unavailable());
        }
        with_registered_store_async(&op, root, async |store| {
            let workspace =
                RecoveryWorkspace::open(&op, &retained.workspace, LockName::workspace(profile_id))?;
            let activation = PublicationWorkspace {
                op: &op,
                scope,
                store,
                workspace,
                budget,
                profile_id,
                input,
            };
            let (previous, verification) = activation.classify_active_snapshot().await?;
            if !locked.matches_activation(previous.candidate()) {
                return Err(raw(
                    recovery_workspace::APP_DENIED,
                    "Host active pointer does not match the Profile activation",
                ));
            }
            let plan = target
                .get_key("plan_digest")
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            let previous_plan = previous.candidate_field("plan_digest");
            require_update(
                verification,
                registered.include_source_additions,
                previous_plan.as_str() == plan.as_str(),
            )?;
            let predecessor = previous.candidate_field("profile_definition_digest");
            let approved_digest = predecessor
                .as_str()
                .ok_or_else(OriginalAuthorityError::unavailable)?;
            publication_begin::persist_initial_intent(&op, scope, payload, budget)?;
            scope.validate(&op)?;
            if let Some(binding) = activation
                .input
                .candidate
                .confirmation()
                .get_key("pack_pin_predecessor")
            {
                activation.with_catalog(|catalog| {
                    definitions::require_pack_pin_current(
                        &op,
                        root,
                        activation.input.source_profile,
                        &binding,
                        catalog,
                        budget,
                    )
                })?;
            } else {
                definitions::register_active_definition(
                    &op,
                    root,
                    activation.input.source_profile,
                    approved_digest,
                    budget,
                )?;
            }
            let stamp = created_at(&op, budget)?;
            activation
                .activate(activation_id, &stamp, Some((&previous, verification)))
                .await?;
            let active = activation.load_active_snapshot().await?;
            if !active
                .candidate()
                .eq_guest(&target, budget)
                .map_err(|_| OriginalAuthorityError::capacity(OriginalAuthorityStage::Source))?
            {
                return Err(raw(
                    recovery_workspace::APP_DENIED,
                    "Profile publication candidate changed",
                ));
            }
            publish_active::publish(&op, root, scope, budget, &active)
        })
        .await?;
        self.verify_confirmed(owner, cancellation)
    }
}

fn require_update(
    verification: ActiveArtifactVerification,
    include_source_additions: bool,
    same_plan: bool,
) -> Result<()> {
    if verification == ActiveArtifactVerification::Current
        && (!include_source_additions || same_plan)
    {
        return Err(raw(
            recovery_workspace::APP_DENIED,
            "activation confirmation was replayed",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_current_activation_can_only_be_replaced_by_a_changed_source_additions_plan() {
        let current = ActiveArtifactVerification::Current;
        for (additions, same_plan) in [(false, false), (false, true), (true, true)] {
            let error = require_update(current, additions, same_plan).unwrap_err();
            assert_eq!(error.message, "activation confirmation was replayed");
        }
        require_update(current, true, false).unwrap();
        require_update(
            ActiveArtifactVerification::SuccessorNeedsReconfirmation,
            false,
            false,
        )
        .unwrap();
    }
}

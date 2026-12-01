//! The AuthorityStore context at the original nonstale publication caller.
use super::*;
use crate::bootstrap_metadata::BoundProfileSchemas;
use crate::original_authority::io::Store;
use catalog::ArtifactTreeIdentity;
use catalog::{ActiveArtifactVerification, RecoveryCatalogAccess};
use pending_reservation::PendingRepublish;
use recovery_workspace::RecoveryWorkspace;
#[cfg(test)]
use recovery_workspace::ready_test;
use std::ops::ControlFlow;
use tobkiri_canon::{AllocationBudget, CoreValue};
#[path = "original_recovery_active_reservation.rs"]
mod active_reservation;
#[path = "original_initial_activation.rs"]
pub(super) mod initial_activation;
#[path = "original_legacy_activation.rs"]
mod legacy_activation;
#[path = "original_recovery_pending_reservation.rs"]
mod pending_reservation;
#[path = "original_recovery_publish_active.rs"]
mod publish_active;
#[path = "original_registered_pack_closure.rs"]
mod registered_pack_closure;
#[path = "original_setup_active_snapshot.rs"]
mod registered_snapshot;
pub(super) use registered_pack_closure::Queue;
pub(crate) use registered_pack_closure::{RegisteredPackClosure, RegisteredPackRoots};
#[path = "original_recovery_workspace_active.rs"]
mod workspace_active;
pub use registered_snapshot::{
    OriginalActivationInspection, OriginalActiveProfile, OriginalExecutionIdentity,
};
pub(crate) use registered_snapshot::{
    PredecessorActivation, PredecessorActivationReached, RegisteredCatalogPolicy,
    RegisteredCatalogSelection, RegisteredDefinitionCandidate, RegisteredSnapshotReached,
    RegisteredSourceUpdate,
};
pub(super) use workspace_active::resolve_setup_projections;

struct ActiveSnapshotChecks<Artifact, Definition, Legacy, LegacyArtifact, LegacyIdentity> {
    artifact: Artifact,
    definition: Definition,
    legacy: Legacy,
    legacy_artifact: LegacyArtifact,
    legacy_identity: LegacyIdentity,
}

enum RecoveryPause {
    Committed(PendingRepublish),
    VerifyLegacy(workspace_active::LegacySuccessor),
}

/// The result needed by the original recovery caller at its next operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAuthorityReached {
    LoadActiveSnapshotProfileSchema { name: &'static str, legacy: bool },
    CheckActiveSnapshotProfileSchema { name: &'static str, legacy: bool },
    LoadActiveSnapshotLockSchema { legacy: bool },
    RecoveredPublished,
    ActiveSnapshotReconfirmationRequired,
    BuildLegacyActivationSuccessor,
    MissingPublishedAuthority,
    RecoveredNone,
    MatchedReservation,
}

impl PublicationRead {
    /// Enter Authority only after Bootstrap has verified the replacement
    /// catalog on this runtime. Paths and intent stay in the journal scope.
    pub(crate) async fn run_recovery_authority<S: crate::BootstrapReviewOwner>(
        &mut self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        recovery_catalog: RecoveryCatalogAccess<'_>,
        profile_schemas: Option<BoundProfileSchemas>,
        resolve_legacy: impl AsyncFnMut(LegacyResolverInput) -> Result<Option<CoreValue>>,
    ) -> Result<RecoveryAuthorityReached> {
        self.run_recovery(
            owner,
            cancellation,
            budget,
            profile_schemas,
            |op, store, workspace, pending, profile_id| {
                let identity = recovery_catalog.with_inputs(|catalog| {
                    catalog.verify_committed_artifact(op, &pending.profile, profile_id)
                })?;
                pending.publish(op, store, workspace, profile_id, budget, |profile| {
                    recovery_catalog.with_inputs(|catalog| {
                        catalog.require_committed_artifact_identity(op, profile, &identity)
                    })
                })
            },
            ActiveSnapshotChecks {
                artifact: |op: &Operation<'_, S>, profile: &CoreValue, profile_id: &str| {
                    recovery_catalog.with_inputs(|catalog| {
                        catalog.verify_active_artifact(op, profile, profile_id)
                    })
                },
                definition: |op: &Operation<'_, S>, profile_id: &str, digest: &str| {
                    recovery_catalog.with_inputs(|catalog| {
                        catalog.verify_registered_definition(op, profile_id, digest)
                    })
                },
                legacy: resolve_legacy,
                legacy_artifact: |op: &Operation<'_, S>, profile: &CoreValue, profile_id: &str| {
                    recovery_catalog.with_inputs(|catalog| {
                        catalog.verify_committed_artifact(op, profile, profile_id)
                    })
                },
                legacy_identity:
                    |op: &Operation<'_, S>, profile: &CoreValue, identity: &ArtifactTreeIdentity| {
                        recovery_catalog.with_inputs(|catalog| {
                            catalog.require_committed_artifact_identity(op, profile, identity)
                        })
                    },
            },
        )
        .await
    }

    async fn run_recovery<S: crate::BootstrapReviewOwner>(
        &mut self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        profile_schemas: Option<BoundProfileSchemas>,
        mut on_committed: impl FnMut(
            &Operation<'_, S>,
            &Store<'_, '_, S>,
            &RecoveryWorkspace,
            PendingRepublish,
            &str,
        ) -> Result<()>,
        mut checks: ActiveSnapshotChecks<
            impl FnOnce(&Operation<'_, S>, &CoreValue, &str) -> Result<ActiveArtifactVerification>,
            impl FnOnce(&Operation<'_, S>, &str, &str) -> Result<()>,
            impl AsyncFnMut(LegacyResolverInput) -> Result<Option<CoreValue>>,
            impl FnMut(&Operation<'_, S>, &CoreValue, &str) -> Result<ArtifactTreeIdentity>,
            impl FnMut(&Operation<'_, S>, &CoreValue, &ArtifactTreeIdentity) -> Result<()>,
        >,
    ) -> Result<RecoveryAuthorityReached> {
        self.check_continuation_thread()?;
        let receipt = self.receipt();
        let pending = self.pending.as_mut().expect("held recovery scope");
        if !pending.cancellation.same_node(cancellation)
            || pending.scope.guard.file.is_none()
            || receipt.open_files != 1
            || receipt.open_connections != 0
            || receipt.uncertain
        {
            return Err(OriginalAuthorityError::unsupported(
                OriginalAuthorityStage::Guard,
                "publication recovery owner or cleanup is uncertain",
            ));
        }
        let workspace = pending.workspace.as_ref().ok_or_else(|| {
            OriginalAuthorityError::unsupported(
                OriginalAuthorityStage::Path,
                "publication recovery workspace is not held",
            )
        })?;
        if std::mem::replace(&mut pending.authority_attempted, true) {
            return Err(OriginalAuthorityError::unsupported(
                OriginalAuthorityStage::Guard,
                "publication recovery Authority was already entered",
            ));
        }

        let op = Self::operation(&self.invocation, &self.cleanup, owner, cancellation)?;
        let reached = async {
            // Check continuity of the held publication lock before the
            // Authority or activation store may create state.
            op.check(OriginalAuthorityStage::Guard)?;
            pending.scope.validate(&op)?;
            setup_core_pair::require_intent_ready(&op, &pending.scope, &pending.intent, budget)?;
            with_registered_store_async(&op, &pending.root, async |store| {
                // Path.exists follows links, treats files as existing too, and
                // suppresses only the original finite set of stat errors.
                let exists = candidate_selection::predecessor_stat(&op, &workspace.path, |path| {
                    fs::metadata(path)
                })?
                .is_some();
                if exists {
                    let profile_id = workspace
                        .path
                        .file_name()
                        .and_then(|part| part.to_str())
                        .expect("held canonical bootstrap Profile ID");
                    let activation =
                        RecoveryWorkspace::open(&op, &workspace.path, workspace.lock_name)?;
                    let mut verified_legacy = None;
                    let mut recover_activation = async |read_snapshot: bool| loop {
                        pending.check_thread()?;
                        let next = activation
                            .recover_async(&op, async |state, workspace_digest, journal| {
                                if let Some(pending) = pending_reservation::recover_pending_locked(
                                    &op, store, state, journal, profile_id, budget,
                                )? {
                                    return Ok(ControlFlow::Break(RecoveryPause::Committed(
                                        pending,
                                    )));
                                }
                                if !read_snapshot {
                                    return Ok(ControlFlow::Continue(None));
                                }
                                loop {
                                    let mut snapshot = workspace_active::read(
                                        &op,
                                        state,
                                        workspace_digest,
                                        budget,
                                        profile_schemas,
                                        store,
                                        (profile_id, &mut checks.legacy),
                                    )
                                    .await?;
                                    let Some(successor) = snapshot.legacy_successor.take() else {
                                        return Ok(ControlFlow::Continue(Some(snapshot)));
                                    };
                                    // The successor ID is derived from this fixed Profile ID
                                    // and the plan digest. Compare the full digest on retry.
                                    let identity = match verified_legacy.take() {
                                        Some((digest, identity))
                                            if digest == successor.plan_digest =>
                                        {
                                            identity
                                        }
                                        _ => {
                                            return Ok(ControlFlow::Break(
                                                RecoveryPause::VerifyLegacy(successor),
                                            ));
                                        }
                                    };
                                    // _activate_locked repeats recovery while holding this
                                    // same lock, before reserving its next activation.
                                    let journal =
                                        if state.exists(&op, recovery_workspace::pending::NAME)? {
                                            Some(recovery_workspace::pending::read(
                                                &op,
                                                state,
                                                workspace_digest,
                                            )?)
                                        } else {
                                            None
                                        };
                                    if let Some(pending) =
                                        pending_reservation::recover_pending_locked(
                                            &op, store, state, journal, profile_id, budget,
                                        )?
                                    {
                                        return Ok(ControlFlow::Break(RecoveryPause::Committed(
                                            pending,
                                        )));
                                    }
                                    let schemas =
                                        profile_schemas.expect("validated legacy record schemas");
                                    let _id_capacity = op.reserve(
                                        OriginalAuthorityStage::Source,
                                        profile_id.len().saturating_add(128),
                                    )?;
                                    let activation_id = format!(
                                        "activation:{profile_id}-migration-{}",
                                        &successor.plan_digest.as_str()[7..23],
                                    );
                                    legacy_activation::activate(
                                        &op,
                                        store,
                                        state,
                                        workspace_digest,
                                        budget,
                                        legacy_activation::Input {
                                            profile_id,
                                            activation_id: &activation_id,
                                            resolved: &successor.resolved,
                                            created_at: &successor.created_at,
                                            schemas,
                                        },
                                        |profile| (checks.legacy_identity)(&op, profile, &identity),
                                    )?;
                                    // The original reloads the newly committed records
                                    // under the same activation lock.
                                }
                            })
                            .await?;
                        pending.check_thread()?;
                        match next {
                            ControlFlow::Continue(snapshot) => break Ok(snapshot),
                            ControlFlow::Break(RecoveryPause::Committed(committed)) => {
                                // Keep the original Store and Host publication guard.
                                // Per-operation SQLite and lifecycle handles are closed.
                                on_committed(&op, store, &activation, committed, profile_id)?;
                            }
                            ControlFlow::Break(RecoveryPause::VerifyLegacy(successor)) => {
                                let identity = (checks.legacy_artifact)(
                                    &op,
                                    &successor.artifact_profile,
                                    profile_id,
                                )?;
                                verified_legacy = Some((successor.plan_digest, identity));
                            }
                        }
                    };
                    recover_activation(false).await?;
                    if active_reservation::read(&op, store, &pending.intent)? {
                        let first = recover_activation(true)
                            .await?
                            .expect("requested active snapshot");
                        return verify_active_snapshot(
                            first,
                            &pending.intent,
                            |profile| (checks.artifact)(&op, profile, profile_id),
                            async || {
                                Ok(recover_activation(true)
                                    .await?
                                    .expect("requested active snapshot"))
                            },
                            |digest| (checks.definition)(&op, profile_id, digest),
                            pending.confirmation.as_ref().map(|value| (value, budget)),
                            |active| {
                                publish_active::publish(
                                    &op,
                                    &pending.root,
                                    &pending.scope,
                                    budget,
                                    active,
                                )
                            },
                        )
                        .await;
                    }
                } else if active_reservation::read(&op, store, &pending.intent)? {
                    return Ok(RecoveryAuthorityReached::MatchedReservation);
                }
                if exists
                    && published_candidate(
                        pending._current.as_ref(),
                        &pending.intent,
                        pending._expected.as_ref(),
                    )?
                {
                    return Ok(RecoveryAuthorityReached::MissingPublishedAuthority);
                }
                // Original recovery clears the intent in both open contexts,
                // reopening the fixed journal directory under the same guard.
                let _path = op.reserve(
                    OriginalAuthorityStage::Path,
                    pending.root.as_os_str().len().saturating_add(8192),
                )?;
                Directory::capture(&op, &pending.root.join("profiles"), true)?
                    .clear_journal(&op)?;
                Ok(RecoveryAuthorityReached::RecoveredNone)
            })
            .await
        }
        .await
        .map_err(recovery_error)?;
        pending.check_thread()?;
        // The activation lock and Authority's SQLite and guard handles have
        // closed here. The publication lock stays in the outer continuation.
        if self.receipt() != receipt {
            return Err(OriginalAuthorityError::unsupported(
                OriginalAuthorityStage::Close,
                "publication recovery Authority cleanup is uncertain",
            ));
        }
        if matches!(
            reached,
            RecoveryAuthorityReached::RecoveredNone | RecoveryAuthorityReached::RecoveredPublished
        ) {
            let pending = self
                .pending
                .as_ref()
                .expect("completed publication recovery");
            if pending.confirmation.is_some() && reached == RecoveryAuthorityReached::RecoveredNone
            {
                // The nested original recovery returns None. Capture the
                // predecessor afresh for Setup without releasing the outer lock.
                pending.scope.validate(&op).map_err(recovery_error)?;
                let predecessor = active_profile::load_verified(&op, &pending.root, budget)?;
                let pending = self.pending.take().expect("completed confirmed recovery");
                self.confirmed = Some(ConfirmedScope {
                    scope: pending.scope,
                    predecessor,
                    confirmation: pending.confirmation,
                    thread: pending.thread,
                });
                self.fresh.record_confirmed_recovery(cancellation);
            } else {
                let pending = self.pending.take().expect("completed publication recovery");
                pending
                    .scope
                    .finish(&op, Ok(Prefix::RecoveredNone))
                    .map_err(recovery_error)?;
                self.fresh.record_recovery(cancellation);
            }
        }
        Ok(reached)
    }
}

pub(super) fn verify_recovery_confirmation(
    intent: &Intent,
    confirmation: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let digest = confirmation
        .digest_guest(budget)
        .map_err(|_| OriginalAuthorityError::capacity(OriginalAuthorityStage::Source))?;
    let expected = subscript(&intent.doc, intent.payload, "confirmation_digest")?;
    if !intent.doc.string_is(expected, digest.as_str()) {
        return Err(raw(
            recovery_workspace::APP_DENIED,
            "Profile publication confirmation changed",
        ));
    }
    Ok(())
}

fn incomplete_snapshot(prefix: workspace_active::ActiveSnapshotPrefix) -> RecoveryAuthorityReached {
    use workspace_active::ProfileCheck;
    let name = prefix.profile_schema;
    let legacy = prefix.legacy;
    match prefix.check {
        ProfileCheck::SourceUnavailable => {
            RecoveryAuthorityReached::LoadActiveSnapshotProfileSchema { name, legacy }
        }
        ProfileCheck::ReferencesUnavailable => {
            RecoveryAuthorityReached::CheckActiveSnapshotProfileSchema { name, legacy }
        }
        ProfileCheck::Validated => {
            RecoveryAuthorityReached::LoadActiveSnapshotLockSchema { legacy }
        }
        ProfileCheck::NeedsLegacySuccessor => {
            RecoveryAuthorityReached::BuildLegacyActivationSuccessor
        }
        ProfileCheck::LegacySuccessorCompared => {
            unreachable!("compared legacy successor retains its verification input")
        }
        ProfileCheck::NeedsArtifactReverification => {
            unreachable!("complete snapshot retains its records")
        }
        #[cfg(test)]
        ProfileCheck::RecordsValidated => {
            unreachable!("production snapshot read uses the graph validator")
        }
    }
}

async fn verify_active_snapshot(
    first: workspace_active::ActiveSnapshotRead,
    intent: &Intent,
    verify_artifact: impl FnOnce(&CoreValue) -> Result<ActiveArtifactVerification>,
    reread: impl AsyncFnOnce() -> Result<workspace_active::ActiveSnapshotRead>,
    verify_definition: impl FnOnce(&str) -> Result<()>,
    confirmation: Option<(&CoreValue, &Arc<dyn AllocationBudget>)>,
    publish: impl FnOnce(&workspace_active::ActiveSnapshot) -> Result<()>,
) -> Result<RecoveryAuthorityReached> {
    let Some(first) = first.current else {
        return Ok(incomplete_snapshot(first.prefix));
    };
    // The same Authority Store and Host publication guard remain here.
    // Hashes of selected package bytes run outside the workspace lock.
    if matches!(
        verify_artifact(&first.artifact_profile)?,
        ActiveArtifactVerification::SuccessorNeedsReconfirmation
    ) {
        return Ok(RecoveryAuthorityReached::ActiveSnapshotReconfirmationRequired);
    }
    let second = reread().await?;
    let Some(second) = second.current else {
        return Ok(incomplete_snapshot(second.prefix));
    };
    first.require_same_activation(&second)?;
    if !first.matches_candidate(intent)? {
        return Err(raw(
            recovery_workspace::APP_DENIED,
            "Profile publication candidate changed",
        ));
    }
    let digest = first.candidate_field("profile_definition_digest");
    verify_definition(digest.as_str().expect("verified Profile definition digest"))?;
    if let Some((confirmation, budget)) = confirmation {
        verify_recovery_confirmation(intent, confirmation, budget)?;
    }
    publish(&first)?;
    Ok(RecoveryAuthorityReached::RecoveredPublished)
}

#[cfg(test)]
impl PublicationRead {
    fn run_recovery_test<S: crate::BootstrapReviewOwner>(
        &mut self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<RecoveryAuthorityReached> {
        ready_test(self.run_recovery(
            owner,
            cancellation,
            budget,
            None,
            |op, store, workspace, pending, id| {
                pending.publish(op, store, workspace, id, budget, |_| Ok(()))
            },
            ActiveSnapshotChecks {
                artifact: |_: &Operation<'_, S>, _: &CoreValue, _: &str| {
                    unreachable!("no bound active snapshot schemas")
                },
                definition: |_: &Operation<'_, S>, _: &str, _: &str| {
                    unreachable!("no bound active snapshot schemas")
                },
                legacy: async |_| Ok(None),
                legacy_artifact: |_: &Operation<'_, S>, _: &CoreValue, _: &str| {
                    unreachable!("no bound legacy snapshot schemas")
                },
                legacy_identity: |_: &Operation<'_, S>, _: &CoreValue, _: &ArtifactTreeIdentity| {
                    unreachable!("no bound legacy snapshot schemas")
                },
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{
        Source, lock_free, operation, with_setup_source,
    };
    use hmac::{Hmac, Mac};
    use rusqlite::params;
    use sha2::Sha256;
    use std::os::unix::fs::symlink;
    use tobkiri_canon::CoreValue;
    include!("original_legacy_recovery_tests.rs");

    const PROFILE_ID: &str = "recovery-profile";
    const ACTIVATION_ID: &str = "activation:recovery";
    const DATABASE: &str = "authority/v4.sqlite3";
    const GUARD: &str = "authority/.v4.sqlite3.lifecycle.lock";
    const LOCK_PATH: &str = "profiles/.bootstrap-publication.lock";
    const PROFILE_SCHEMA_REACHED: RecoveryAuthorityReached =
        RecoveryAuthorityReached::LoadActiveSnapshotProfileSchema {
            name: "profile_v5.schema.json",
            legacy: false,
        };
    const PROFILE_SCHEMA_LOADED: RecoveryAuthorityReached =
        RecoveryAuthorityReached::CheckActiveSnapshotProfileSchema {
            name: "profile_v5.schema.json",
            legacy: false,
        };

    fn enter(source: &Source, read: &mut PublicationRead, cancellation: &CoreCancellation) {
        enter_candidate(
            source,
            read,
            cancellation,
            r#"{"activation_id": "activation:recovery", "profile_id": "recovery-profile"}"#,
        );
    }

    fn enter_candidate(
        source: &Source,
        read: &mut PublicationRead,
        cancellation: &CoreCancellation,
        candidate: &str,
    ) {
        enter_profile_candidate(source, read, cancellation, candidate, PROFILE_ID);
    }

    fn enter_profile_candidate(
        source: &Source,
        read: &mut PublicationRead,
        cancellation: &CoreCancellation,
        candidate: &str,
        profile_id: &str,
    ) {
        write_intent(source, candidate, "null");
        assert_eq!(
            read.enter_recovery(source, cancellation, true).unwrap(),
            Prefix::BootstrapProfileIdNotBound
        );
        read.construct_workspace(source, cancellation, profile_id)
            .unwrap();
        assert!(!lock_free(&source.root.join(LOCK_PATH)));
    }

    fn write_intent(source: &Source, candidate: &str, confirmation_digest: &str) {
        let profiles = source.root.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let key = [b'k'; 32];
        fs::write(profiles.join(KEY), key).unwrap();
        fs::set_permissions(profiles.join(KEY), fs::Permissions::from_mode(0o600)).unwrap();
        let payload = format!(
            r#"{{"candidate": {candidate}, "confirmation_digest": {confirmation_digest}, "predecessor": null, "schema": "io.tobkiri.profile-publication-intent.v1"}}"#
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        mac.update(payload.as_bytes());
        let signature = Digest::from_sha256(mac.finalize().into_bytes().into());
        let journal = profiles.join(JOURNAL);
        fs::write(
            &journal,
            format!(
                r#"{{"payload":{},"hmac":"{}"}}"#,
                payload,
                &signature.as_str()[7..],
            ),
        )
        .unwrap();
        fs::set_permissions(journal, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn confirmed_recovery_reuses_the_outer_lock_after_clearing_uncommitted_work() {
        with_setup_source(|source, read, cancellation, budget| {
            let confirmation = CoreValue::parse_guest(br#"{"review":"accepted"}"#, budget).unwrap();
            let digest = confirmation.digest_guest(budget).unwrap();
            let lock = Digest::hash(b"recorded lock");
            let plan = Digest::hash(b"recorded plan");
            let definition = Digest::hash(b"recorded definition");
            let recorded = format!(
                concat!(
                    r#"{{"activation_id": "activation:recovery", "lock_digest": "{}", "#,
                    r#""plan_digest": "{}", "profile_definition_digest": "{}", "#,
                    r#""profile_id": "recovery-profile", "profile_revision": "1", "security_epoch": 0}}"#,
                ),
                lock, plan, definition,
            );
            write_intent(source, &recorded, &format!("\"{}\"", digest.as_str()));
            assert_eq!(
                read.begin_confirmed(source, cancellation, confirmation.share(), budget)
                    .unwrap(),
                Prefix::BootstrapProfileIdNotBound
            );
            let pending = read.pending.as_ref().unwrap();
            assert!(!lock_free(&source.root.join(LOCK_PATH)));
            verify_recovery_confirmation(&pending.intent, &confirmation, budget).unwrap();
            let candidate = CoreValue::parse_guest(recorded.as_bytes(), budget).unwrap();
            read.verify_held_recovery_candidate(source, cancellation, &candidate, None, budget)
                .unwrap();
            let changed = recorded.replace(lock.as_str(), Digest::hash(b"changed lock").as_str());
            let changed = CoreValue::parse_guest(changed.as_bytes(), budget).unwrap();
            assert!(
                read.verify_held_recovery_candidate(source, cancellation, &changed, None, budget)
                    .is_err()
            );
            assert!(source.root.join("profiles").join(JOURNAL).exists());
            assert!(!source.root.join("workspaces").join(PROFILE_ID).exists());
            let changed = CoreValue::parse_guest(br#"{"review":"changed"}"#, budget).unwrap();
            assert_eq!(
                verify_recovery_confirmation(&pending.intent, &changed, budget)
                    .unwrap_err()
                    .message,
                "Profile publication confirmation changed"
            );
            read.construct_workspace(source, cancellation, PROFILE_ID)
                .unwrap();
            assert_eq!(
                read.run_recovery_test(source, cancellation, budget)
                    .unwrap(),
                RecoveryAuthorityReached::RecoveredNone
            );
            assert!(!source.root.join("profiles").join(JOURNAL).exists());
            assert!(!source.root.join("workspaces").join(PROFILE_ID).exists());
            assert!(!lock_free(&source.root.join(LOCK_PATH)));
            read.acquire_candidate_root(source, cancellation).unwrap();
            read.verify_confirmed(source, cancellation).unwrap();
            read.close_continuation().unwrap();
            assert!(lock_free(&source.root.join(LOCK_PATH)));
            assert_eq!(read.receipt().open_files, 0);
            assert_eq!(read.receipt().open_connections, 0);
        });
    }

    fn initialize(source: &Source, read: &PublicationRead, cancellation: &CoreCancellation) {
        let op = operation(read, source, cancellation);
        with_registered_store(&op, &source.root, |_| Ok(())).unwrap();
        assert!(lock_free(&source.root.join(GUARD)));
    }

    fn insert(db: &Connection, token: i64, activation_id: &str, state: &str) {
        db.execute(
            "INSERT INTO activation_reservations (
                 reservation_id, activation_id, profile_id, plan_digest,
                 profile_authority_digest, security_epoch, fencing_token,
                 state, created_at, updated_at
             ) VALUES (?, ?, 'other-profile', 'plan', 'authority', 2, ?, ?, 1.0, 2.0)",
            params![format!("reservation:{token}"), activation_id, token, state],
        )
        .unwrap();
    }

    fn verify_custody(
        source: &Source,
        read: &mut PublicationRead,
        cancellation: &CoreCancellation,
        cleared: bool,
    ) {
        assert!(lock_free(&source.root.join(GUARD)));
        assert_eq!(lock_free(&source.root.join(LOCK_PATH)), cleared);
        assert_eq!(read.receipt().open_connections, 0);
        assert_eq!(read.receipt().open_files, if cleared { 0 } else { 1 });
        assert!(!read.receipt().uncertain);
        assert_eq!(
            !source.root.join("profiles").join(JOURNAL).exists(),
            cleared
        );
        if cleared {
            assert_eq!(
                read.enter_recovery(source, cancellation, false).unwrap(),
                Prefix::NoJournal
            );
            read.acquire_candidate_root(source, cancellation).unwrap();
        }
        read.close_continuation().unwrap();
        assert!(lock_free(&source.root.join(LOCK_PATH)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_initializes_before_branching_on_the_workspace() {
        for (case, expected) in [
            ("missing", RecoveryAuthorityReached::RecoveredNone),
            ("directory", RecoveryAuthorityReached::RecoveredNone),
            ("dangling", RecoveryAuthorityReached::RecoveredNone),
            ("loop", RecoveryAuthorityReached::RecoveredNone),
        ] {
            with_setup_source(|source, read, cancellation, budget| {
                enter(source, read, cancellation);
                let workspace = source.root.join("workspaces").join(PROFILE_ID);
                fs::create_dir(workspace.parent().unwrap()).unwrap();
                match case {
                    "directory" => fs::create_dir(&workspace).unwrap(),
                    "dangling" => symlink("missing", &workspace).unwrap(),
                    "loop" => symlink(PROFILE_ID, &workspace).unwrap(),
                    "missing" => {}
                    _ => unreachable!(),
                }
                assert!(!source.root.join("authority").exists());
                assert_eq!(
                    read.run_recovery_test(source, cancellation, budget)
                        .unwrap(),
                    expected
                );
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT value FROM authority_meta WHERE key='schema_version'",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap(),
                    "4"
                );
                db.close().unwrap();
                assert!(source.root.join("authority/v4.key").is_file());
                assert!(
                    read.run_recovery_test(source, cancellation, budget)
                        .is_err()
                );
                verify_custody(
                    source,
                    read,
                    cancellation,
                    expected == RecoveryAuthorityReached::RecoveredNone,
                );
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_denies_a_missing_pending_row_without_touching_the_journal() {
        with_setup_source(|source, read, cancellation, budget| {
            enter(source, read, cancellation);
            let workspace = source.root.join("workspaces").join(PROFILE_ID);
            let state = workspace.join("activation");
            fs::create_dir_all(&state).unwrap();
            let resolved = workspace.canonicalize().unwrap();
            let digest = Digest::hash(
                &serde_json::to_vec(
                    &serde_json::json!({"workspace_root": resolved.to_str().unwrap()}),
                )
                .unwrap(),
            );
            let data = serde_json::to_vec(&serde_json::json!({
                "schema": "io.tobkiri.defaultspack-pending-activation.v1",
                "reservation_id": "not-in-sqlite",
                "activation_id": ACTIVATION_ID,
                "envelope_path": "not-on-disk.json",
                "envelope_digest": null,
                "workspace_digest": digest.as_str(),
                "fencing_token": 1,
            }))
            .unwrap();
            let pending = state.join("pending.json");
            fs::write(&pending, &data).unwrap();
            let lock = state.join(LockName::workspace(PROFILE_ID).text());

            let error = read
                .run_recovery_test(source, cancellation, budget)
                .unwrap_err();
            assert_eq!(error.class, recovery_workspace::APP_DENIED);
            assert_eq!(
                error.message,
                "pending authority reservation is unavailable"
            );
            assert_eq!(fs::read(pending).unwrap(), data);
            assert!(lock_free(&lock));
            verify_custody(source, read, cancellation, false);
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_recovery_checks_live_binding_before_branching_or_unlinking() {
        for (state, profile, fence, envelope, expected) in [
            (
                "active",
                PROFILE_ID,
                "+１",
                "pinned.json",
                Ok(PROFILE_SCHEMA_REACHED),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "reformatted.json",
                Ok(PROFILE_SCHEMA_LOADED),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "moved.json",
                Err("pending activation journal is invalid"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "replaced.json",
                Err("committed activation envelope changed"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "epoch-during-verify.json",
                Err("activation reservation is stale immediately before publish"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "artifact-moved.json",
                Err("active Profile Shell artifact changed after verification"),
            ),
            (
                "committing",
                PROFILE_ID,
                "1",
                "pinned.json",
                Ok(RecoveryAuthorityReached::RecoveredNone),
            ),
            (
                "aborted",
                PROFILE_ID,
                "1",
                "pinned.json",
                Ok(RecoveryAuthorityReached::RecoveredNone),
            ),
            (
                "active",
                "another-profile",
                "1",
                "../pinned.json",
                Err("pending activation authority binding changed"),
            ),
            (
                "active",
                PROFILE_ID,
                "2",
                "../pinned.json",
                Err("pending activation authority binding changed"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "../pinned.json",
                Err("pending activation envelope path is invalid"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "different.json",
                Err("committed activation envelope changed"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "missing.json",
                Err("committed activation envelope is unavailable: missing.json"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "stale-epoch.json",
                Err("activation reservation is stale immediately before publish"),
            ),
            (
                "active",
                PROFILE_ID,
                "1",
                "different-plan.json",
                Err("activation reservation is stale immediately before publish"),
            ),
            (
                "retired",
                PROFILE_ID,
                "1",
                "pinned.json",
                Err("pending activation has an invalid authority state"),
            ),
        ] {
            with_setup_source(|source, read, cancellation, budget| {
                enter(source, read, cancellation);
                initialize(source, read, cancellation);
                let workspace = source.root.join("workspaces").join(PROFILE_ID);
                let state_root = workspace.join("activation");
                fs::create_dir_all(state_root.join("activations")).unwrap();
                let stored_envelope = state_root.join("activations").join("pinned.json");
                let other_envelope = state_root.join("activations").join("different.json");
                let lock = state_root.join(LockName::workspace(PROFILE_ID).text());
                let digest = tobkiri_canon::digest(
                    &object([(
                        "workspace_root",
                        CanonValue::Str(
                            workspace
                                .canonicalize()
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .to_owned(),
                        ),
                    )]),
                    tobkiri_canon::Variant::StrictV1,
                )
                .unwrap();
                let contents = format!(
                    r#"{{"activation":{{"state":"active"}},"lock":{{}},"plan":{{"plan_digest":"plan","security_epoch":2}},"profile":{{"profile_api_version":"io.tobkiri.profile.v5","profile_authority_snapshot_digest":"authority"}},"schema":"io.tobkiri.defaultspack-activation-envelope.v1","workspace_digest":"{digest}"}}"#,
                );
                let envelope_digest = Digest::hash(contents.as_bytes());
                fs::write(&stored_envelope, &contents).unwrap();
                let selected_envelope = state_root.join("activations").join(envelope);
                if !matches!(
                    envelope,
                    "different.json" | "missing.json" | "../pinned.json"
                ) {
                    fs::write(&selected_envelope, &contents).unwrap();
                }
                let unrelated =
                    br#"{"activation":{"state":"active"},"plan":{},"profile":{"revision":2}}"#;
                fs::write(&other_envelope, unrelated).unwrap();
                let pointer = state_root.join("active.json");
                let previous_pointer = format!(
                    "{{\"activation_id\":\"activation:previous\",\"envelope_digest\":\"{}\",\"envelope_path\":\"different.json\",\"schema\":\"io.tobkiri.defaultspack-active-pointer.v1\",\"workspace_digest\":\"{digest}\"}}\n",
                    Digest::hash(unrelated),
                );
                if state == "active" {
                    fs::write(&pointer, &previous_pointer).unwrap();
                }
                let pending = state_root.join("pending.json");
                let data = serde_json::to_vec(&serde_json::json!({
                    "schema": "io.tobkiri.defaultspack-pending-activation.v1",
                    "reservation_id": "reservation:1",
                    "activation_id": ACTIVATION_ID,
                    "envelope_path": envelope,
                    "envelope_digest": envelope_digest.as_str(),
                    "workspace_digest": digest.as_str(),
                    "fencing_token": fence,
                }))
                .unwrap();
                fs::write(&pending, &data).unwrap();
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                insert(&db, 1, ACTIVATION_ID, state);
                db.execute("UPDATE activation_reservations SET profile_id=?", [profile])
                    .unwrap();
                if envelope == "different-plan.json" {
                    db.execute("UPDATE activation_reservations SET plan_digest='other'", [])
                        .unwrap();
                }
                let epoch = match envelope {
                    "different-plan.json" => "invalid epoch that must not be read",
                    "stale-epoch.json" => "1",
                    _ => "2",
                };
                db.execute(
                    "UPDATE authority_meta SET value=? WHERE key='security_epoch'",
                    [epoch],
                )
                .unwrap();
                let publish =
                    matches!(expected, Ok(PROFILE_SCHEMA_REACHED | PROFILE_SCHEMA_LOADED));
                if publish {
                    insert(&db, 2, "activation:abandoned", "prepared");
                    db.execute(
                        "UPDATE activation_reservations SET profile_id=? WHERE fencing_token=2",
                        [PROFILE_ID],
                    )
                    .unwrap();
                }
                db.close().unwrap();

                let mut called = false;
                let mut checked_under_lock = false;
                let schemas = (expected == Ok(PROFILE_SCHEMA_LOADED))
                    .then(workspace_active::tests::bound_fixture_schemas);
                let result = ready_test(read.run_recovery(source, cancellation, budget, schemas, |op, store, workspace, republish, id| {
                    assert_eq!(id, PROFILE_ID);
                    assert!(lock_free(&lock));
                    assert!(!lock_free(&source.root.join(LOCK_PATH)));
                    assert_eq!(
                        republish.profile
                            .get_key("profile_authority_snapshot_digest")
                            .as_ref()
                            .and_then(CoreValue::as_str),
                        Some("authority")
                    );
                    called = true;
                    match envelope {
                        "moved.json" => fs::write(&pending, b"{}").unwrap(),
                        "reformatted.json" => {
                            let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
                            fs::write(&pending, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
                        }
                        "replaced.json" => fs::write(&selected_envelope, unrelated).unwrap(),
                        "epoch-during-verify.json" => {
                            let db = Connection::open(source.root.join(DATABASE)).unwrap();
                            db.execute("UPDATE authority_meta SET value='3' WHERE key='security_epoch'", []).unwrap();
                        }
                        _ => {}
                    }
                    republish.publish(op, store, workspace, id, budget, |_| {
                        assert!(!lock_free(&lock));
                        assert!(!lock_free(&source.root.join(LOCK_PATH)));
                        checked_under_lock = true;
                        if envelope == "artifact-moved.json" {
                            return Err(raw(recovery_workspace::APP_DENIED, "active Profile Shell artifact changed after verification"));
                        }
                        Ok(())
                    })
                }, ActiveSnapshotChecks {
                    artifact: |_: &Operation<'_, Source>, _: &CoreValue, _: &str| {
                        unreachable!("no complete active snapshot schema closure")
                    },
                    definition: |_: &Operation<'_, Source>, _: &str, _: &str| {
                        unreachable!("no complete active snapshot schema closure")
                    },
                    legacy: async |_| Ok(None),
                    legacy_artifact: |_: &Operation<'_, Source>, _: &CoreValue, _: &str| {
                        unreachable!("no complete legacy snapshot schema closure")
                    },
                    legacy_identity: |_: &Operation<'_, Source>, _: &CoreValue, _: &ArtifactTreeIdentity| {
                        unreachable!("no complete legacy snapshot schema closure")
                    },
                }));
                assert_eq!(
                    called,
                    publish
                        || matches!(
                            envelope,
                            "moved.json"
                                | "replaced.json"
                                | "epoch-during-verify.json"
                                | "artifact-moved.json"
                        )
                );
                assert_eq!(
                    checked_under_lock,
                    publish || envelope == "artifact-moved.json"
                );
                let cleared = expected == Ok(RecoveryAuthorityReached::RecoveredNone);
                match expected {
                    Ok(next) => assert_eq!(result.unwrap(), next),
                    Err(message) => {
                        let error = result.unwrap_err();
                        assert_eq!(error.class, recovery_workspace::APP_DENIED);
                        assert_eq!(error.message, message);
                        if envelope == "missing.json" {
                            assert!(matches!(
                                error.cause,
                                Some(OriginalAuthorityCause::Python {
                                    class: "builtins.FileNotFoundError",
                                    ..
                                })
                            ));
                        } else {
                            assert!(error.cause.is_none());
                        }
                    }
                }
                assert_eq!(stored_envelope.exists(), !cleared);
                assert_eq!(fs::read(other_envelope).unwrap(), unrelated);
                if cleared || publish {
                    assert!(!pending.exists());
                } else if envelope == "moved.json" {
                    assert_eq!(fs::read(pending).unwrap(), b"{}");
                } else {
                    assert_eq!(fs::read(pending).unwrap(), data);
                }
                if publish {
                    assert_eq!(
                        fs::read_to_string(&pointer).unwrap(),
                        format!(
                            "{{\"activation_id\":\"{ACTIVATION_ID}\",\"envelope_digest\":\"{envelope_digest}\",\"envelope_path\":\"{envelope}\",\"schema\":\"io.tobkiri.defaultspack-active-pointer.v1\",\"workspace_digest\":\"{digest}\"}}\n"
                        )
                    );
                    assert_eq!(fs::read_to_string(&selected_envelope).unwrap(), contents);
                } else if state == "active" {
                    assert_eq!(fs::read_to_string(&pointer).unwrap(), previous_pointer);
                } else {
                    assert!(!pointer.exists());
                }
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                let (status, audit_events) = reservation_state_and_audit(&db, "reservation:1");
                let aborted = state == "committing";
                assert_eq!(status, if aborted { "aborted" } else { state });
                assert_eq!(audit_events, i64::from(aborted));
                if publish {
                    let (status, _) = reservation_state_and_audit(&db, "reservation:2");
                    assert_eq!(status, "aborted");
                }
                db.close().unwrap();
                assert!(lock_free(&lock));
                verify_custody(source, read, cancellation, cleared);
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_preserves_constructor_failure_and_closes_the_held_lock() {
        with_setup_source(|source, read, cancellation, budget| {
            enter(source, read, cancellation);
            fs::create_dir_all(source.root.join(DATABASE)).unwrap();
            assert_eq!(
                read.run_recovery_test(source, cancellation, budget)
                    .unwrap_err()
                    .class,
                "core_runtime.authority.store_contracts.AuthorityStoreError"
            );
            assert!(source.root.join(DATABASE).is_dir());
            assert!(!source.root.join("authority/v4.key").exists());
            assert!(!source.root.join(GUARD).exists());
            assert!(!lock_free(&source.root.join(LOCK_PATH)));
            assert!(source.root.join("profiles").join(JOURNAL).is_file());
            read.close_continuation().unwrap();
            assert!(lock_free(&source.root.join(LOCK_PATH)));
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn existing_workspace_aborts_its_incomplete_reservations_before_active_snapshot() {
        for state in ["active", "committing"] {
            with_setup_source(|source, read, cancellation, budget| {
                enter(source, read, cancellation);
                let workspace = source.root.join("workspaces").join(PROFILE_ID);
                fs::create_dir_all(&workspace).unwrap();
                initialize(source, read, cancellation);
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                insert(&db, 1, ACTIVATION_ID, state);
                insert(&db, 5, "separate:5", "committing");
                insert(&db, 2, "separate:2", "ready_without_authority");
                insert(&db, 3, "separate:3", "prepared");
                db.execute(
                    "UPDATE activation_reservations SET profile_id=?",
                    [PROFILE_ID],
                )
                .unwrap();
                insert(&db, 10, "separate:10", "committing");
                db.close().unwrap();

                let result = read.run_recovery_test(source, cancellation, budget);
                let cleared = state == "committing";
                if cleared {
                    assert_eq!(result.unwrap(), RecoveryAuthorityReached::RecoveredNone);
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.class, recovery_workspace::APP_DENIED);
                    assert_eq!(error.message, "active pointer is unavailable: active.json");
                }
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                let mut statement = db.prepare(
                    "SELECT event_id FROM authority_audit WHERE event_type='activation' ORDER BY sequence",
                ).unwrap();
                let ids = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                let profile_events = ["reservation:2", "reservation:3", "reservation:5"];
                let expected_ids = (state == "committing")
                    .then_some("reservation:1")
                    .into_iter()
                    .chain(profile_events)
                    .map(|id| format!("activation-aborted-{id}"))
                    .collect::<Vec<_>>();
                assert_eq!(ids, expected_ids);
                assert_eq!(
                    reservation_state_and_audit(&db, "reservation:10"),
                    ("committing".into(), 0),
                );
                drop(statement);
                db.close().unwrap();
                let lock = workspace
                    .join("activation")
                    .join(LockName::workspace(PROFILE_ID).text());
                assert!(lock_free(&lock));
                verify_custody(source, read, cancellation, cleared);
            });
        }
    }

    fn reservation_state_and_audit(db: &Connection, id: &str) -> (String, i64) {
        db.query_row(
            "SELECT state, (SELECT COUNT(*) FROM authority_audit
             WHERE event_id='activation-aborted-' || ?1
             AND event_type='activation' AND event_state='aborted')
             FROM activation_reservations WHERE reservation_id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_uses_exact_activation_id_and_active_state() {
        for matches in 0..=2 {
            with_setup_source(|source, read, cancellation, budget| {
                enter(source, read, cancellation);
                initialize(source, read, cancellation);
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                for (index, (id, state)) in [
                    ("activation:RECOVERY", "active"),
                    ("another-activation", "active"),
                    (ACTIVATION_ID, "prepared"),
                    (ACTIVATION_ID, "ready_without_authority"),
                    (ACTIVATION_ID, "committing"),
                    (ACTIVATION_ID, "retired"),
                    (ACTIVATION_ID, "aborted"),
                ]
                .into_iter()
                .enumerate()
                {
                    insert(&db, 1 + index as i64, id, state);
                }
                for i in 0..matches {
                    insert(&db, 20 + i, ACTIVATION_ID, "active");
                }
                db.close().unwrap();
                let result = read.run_recovery_test(source, cancellation, budget);
                match matches {
                    0 => assert_eq!(result.unwrap(), RecoveryAuthorityReached::RecoveredNone),
                    1 => assert_eq!(
                        result.unwrap(),
                        RecoveryAuthorityReached::MatchedReservation
                    ),
                    _ => {
                        let error = result.unwrap_err();
                        assert_eq!(error.stage, OriginalAuthorityStage::ActiveReservation);
                        assert_eq!(
                            error.class,
                            "core_runtime.authority.store_contracts.AuthorityStoreError"
                        );
                        assert_eq!(
                            error.message,
                            "multiple active authority reservations exist"
                        );
                        assert!(error.cause.is_none());
                    }
                }
                verify_custody(source, read, cancellation, matches == 0);
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_reads_signed_activation_id_after_workspace_stat() {
        use RecoveryAuthorityReached::*;
        for (id, workspace_exists, expected) in [
            ("", true, Err(("builtins.KeyError", "'activation_id'"))),
            ("", false, Err(("builtins.KeyError", "'activation_id'"))),
            (
                r#""activation_id": [], "#,
                false,
                Err((
                    "core_runtime.authority.store_contracts.AuthorityStoreError",
                    "active activation read failed",
                )),
            ),
            (r#""activation_id": 42, "#, false, Ok(MatchedReservation)),
            (r#""activation_id": true, "#, false, Ok(MatchedReservation)),
            (r#""activation_id": null, "#, false, Ok(RecoveredNone)),
        ] {
            with_setup_source(|source, read, cancellation, budget| {
                let candidate = format!(r#"{{{id}"profile_id": "{PROFILE_ID}"}}"#);
                enter_candidate(source, read, cancellation, &candidate);
                initialize(source, read, cancellation);
                let db = Connection::open(source.root.join(DATABASE)).unwrap();
                insert(&db, 1, "1", "active");
                insert(&db, 2, "42", "active");
                db.close().unwrap();
                let workspace = source.root.join("workspaces").join(PROFILE_ID);
                if workspace_exists {
                    fs::create_dir_all(workspace).unwrap();
                }
                let result = read.run_recovery_test(source, cancellation, budget);
                match expected {
                    Ok(expected) => assert_eq!(result.unwrap(), expected),
                    Err((class, message)) => {
                        let error = result.unwrap_err();
                        assert_eq!(error.class, class);
                        assert_eq!(error.message, message);
                        if message == "active activation read failed" {
                            assert!(matches!(
                                error.cause,
                                Some(OriginalAuthorityCause::Python {
                                    class: "sqlite3.ProgrammingError",
                                    ..
                                })
                            ));
                        }
                    }
                }
                verify_custody(source, read, cancellation, expected == Ok(RecoveredNone));
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recovery_authority_wraps_a_sqlite_reservation_read_failure() {
        with_setup_source(|source, read, cancellation, budget| {
            enter(source, read, cancellation);
            initialize(source, read, cancellation);
            let db = Connection::open(source.root.join(DATABASE)).unwrap();
            // A legacy table with an incomplete shape makes the actual
            // reservation prepare fail after the store constructor.
            db.execute_batch(
                "DROP TABLE activation_reservations;
                 CREATE TABLE activation_reservations (reservation_id TEXT PRIMARY KEY) STRICT;",
            )
            .unwrap();
            db.close().unwrap();
            let error = read
                .run_recovery_test(source, cancellation, budget)
                .unwrap_err();
            assert_eq!(error.stage, OriginalAuthorityStage::ActiveReservation);
            assert_eq!(
                error.class,
                "core_runtime.authority.store_contracts.AuthorityStoreError"
            );
            assert_eq!(error.message, "active activation read failed");
            assert!(error.suppressed);
            assert!(matches!(
                error.cause,
                Some(OriginalAuthorityCause::Python {
                    class: "sqlite3.OperationalError",
                    ..
                })
            ));
            verify_custody(source, read, cancellation, false);
        });
    }
}

//! Focused persistence checks for the original Setup/Core save correspondence.
use super::*;
use crate::original_authority::definitions::tests::{operation, with_setup_source};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tobkiri_canon::{
    AllocationBudget, CoreValue, Digest,
    ids::{ProfileId, RequestId},
};
use tobkiri_gate::{
    ApprovalAnswer, ApprovalPrompt, ApprovalReviewBatch, CallCx, CoreCancellation, CoreControl,
    GateEngine, GateError, HostError, HostIo, MediatorChain, PermissionSet, Principal,
    ResourceLimits, TrustedPrompt, UiEmbed,
};
use tobkiri_store::{Approvals, AuditLog, AuditQuota, DataRoot, ProfileSaveReceipt};

struct Allow;

// Keep this fixture independent of an additional async-trait dependency. The
// default Gate path does not prompt for the empty permission set used here.
impl TrustedPrompt for Allow {
    fn prompt_approval<'life0, 'async_trait>(
        &'life0 self,
        _prompt: ApprovalPrompt,
    ) -> Pin<Box<dyn Future<Output = ApprovalAnswer> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { ApprovalAnswer::Approve })
    }
}

struct CheckpointReviewHost {
    pair_path: PathBuf,
    calls: AtomicUsize,
    approve: AtomicBool,
}

impl TrustedPrompt for CheckpointReviewHost {
    fn prompt_approval<'a, 'result>(
        &'a self,
        _: ApprovalPrompt,
    ) -> Pin<Box<dyn Future<Output = ApprovalAnswer> + Send + 'result>>
    where
        'a: 'result,
        Self: 'result,
    {
        panic!("paired Setup must use the live grouped review")
    }

    fn prompt_approval_review<'a, 'b, 'content, 'result>(
        &'a self,
        batch: &'b mut ApprovalReviewBatch<'content>,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), GateError>> + Send + 'result>>
    where
        'a: 'result,
        'b: 'result,
        'content: 'result,
        Self: 'result,
    {
        Box::pin(async move {
            assert!(
                crate::original_authority::definitions::tests::lock_free(
                    &self.pair_path.parent().unwrap().join(LOCK)
                ),
                "the publication lock must be released before UI input",
            );
            let content: serde_json::Value = serde_json::from_slice(batch.content()).unwrap();
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(&self.pair_path).unwrap()).unwrap();
            let pair = &record["payload"];
            let pending = pair.get("successor").unwrap_or(pair);
            if pair.get("successor").is_some() {
                assert_eq!(pair["core_saved"], true);
            }
            assert_eq!(pending["core"]["operation"], content["save_operation"]);
            assert_eq!(pending["core_saved"], false);
            self.calls.fetch_add(1, Ordering::Relaxed);
            let count = batch.items().len();
            assert!(count > 0);
            for index in 0..count {
                let id = batch.item(index).unwrap().id().clone();
                let answer = if self.approve.load(Ordering::Relaxed) {
                    ApprovalAnswer::Approve
                } else {
                    ApprovalAnswer::Deny
                };
                batch.answer(&id, answer)?;
            }
            Ok(())
        })
    }
}

impl HostIo for CheckpointReviewHost {
    fn display(&self, _: &str, _: &CanonValue) {}

    fn terminal_read_line<'a, 'b, 'result>(
        &'a self,
        _: &'b str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, HostError>> + Send + 'result>>
    where
        'a: 'result,
        'b: 'result,
        Self: 'result,
    {
        panic!("paired Setup must not ask for terminal input")
    }

    fn terminal_write(&self, _: &str) {}

    fn embed_ui(
        &self,
        _: UiEmbed,
    ) -> std::result::Result<tobkiri_canon::ids::UiSessionId, HostError> {
        panic!("staging Setup must not start a session")
    }

    fn pick_directory<'a, 'b, 'result>(
        &'a self,
        _: &'b str,
    ) -> Pin<Box<dyn Future<Output = Option<PathBuf>> + Send + 'result>>
    where
        'a: 'result,
        'b: 'result,
        Self: 'result,
    {
        panic!("paired Setup fixture does not select directories")
    }
}

struct StoreSave {
    _temporary: tempfile::TempDir,
    _root: DataRoot,
    _approvals: std::sync::Arc<Approvals>,
    _audit: std::sync::Arc<AuditLog>,
    _gate: GateEngine,
    _context: CallCx,
    _cancellation: CoreCancellation,
    receipt: ProfileSaveReceipt,
}

async fn store_save(name: &str) -> StoreSave {
    let temporary = tempfile::tempdir().unwrap();
    let root = DataRoot::open(temporary.path().canonicalize().unwrap()).unwrap();
    let profile = ProfileId::parse(&format!("setup-{name}")).unwrap();
    let approvals = std::sync::Arc::new(Approvals::open(&root, &profile).unwrap());
    let audit =
        std::sync::Arc::new(AuditLog::open(&root, &profile, AuditQuota::default()).unwrap());
    let control = CoreControl::default();
    let gate = GateEngine::new_with_control(
        approvals.clone(),
        audit.clone(),
        std::sync::Arc::new(Allow),
        MediatorChain::default(),
        control.clone(),
    );
    let cancellation = CoreCancellation::new_with_control(&control).unwrap();
    let plan_digest = Digest::hash(format!("setup-plan-{name}").as_bytes());
    let context = CallCx::try_root_with_control(
        profile.clone(),
        Principal::User,
        RequestId::parse(&format!("request_setup_{name}")).unwrap(),
        cancellation.clone(),
        Instant::now() + Duration::from_secs(30),
        ResourceLimits::default(),
        control,
    )
    .unwrap()
    .with_revision(plan_digest.clone());
    let profile_bytes = format!("genuine Core Profile candidate: {name}").into_bytes();
    let revision = Digest::hash(&profile_bytes);
    root.write_profile_file_atomic(
        &profile,
        &format!("revisions/{}.json", revision.hex()),
        &profile_bytes,
    )
    .unwrap();

    let prepared = gate
        .prepare_user_permissions(
            &context,
            &revision,
            &plan_digest,
            1,
            &PermissionSet::default(),
        )
        .await
        .unwrap();
    let mut receipt = None;
    tobkiri_gate::PreparedPermissionApproval::commit_all_with(vec![prepared], |batch| {
        receipt = Some(root.commit_prepared_profile(batch, None, &revision)?);
        Ok::<(), tobkiri_store::StoreError>(())
    })
    .unwrap();

    StoreSave {
        _temporary: temporary,
        _root: root,
        _approvals: approvals,
        _audit: audit,
        _gate: gate,
        _context: context,
        _cancellation: cancellation,
        receipt: receipt.expect("the real Store API returned its save receipt"),
    }
}

fn core_save(receipt: &ProfileSaveReceipt) -> CoreSetupSave {
    CoreSetupSave {
        profile_id: receipt.profile().clone(),
        operation: receipt.operation().clone(),
        revision: receipt.revision().clone(),
        plan_digest: receipt.plan().clone(),
        security_epoch: receipt.epoch(),
    }
}

async fn commit_successor(saved: &StoreSave) -> ProfileSaveReceipt {
    let bytes = b"genuine updated Core Profile candidate";
    let revision = Digest::hash(bytes);
    let plan = Digest::hash(b"registered Core successor plan");
    let predecessor = &saved.receipt;
    saved
        ._root
        .write_profile_file_atomic(
            predecessor.profile(),
            &format!("revisions/{}.json", revision.hex()),
            bytes,
        )
        .unwrap();
    let cx = CallCx::try_root_with_control(
        predecessor.profile().clone(),
        Principal::User,
        RequestId::parse("request_setup_registered_successor").unwrap(),
        saved._cancellation.clone(),
        Instant::now() + Duration::from_secs(30),
        ResourceLimits::default(),
        saved._gate.control().clone(),
    )
    .unwrap()
    .with_revision(plan.clone())
    .with_security_epoch(predecessor.epoch());
    let prepared = saved
        ._gate
        .prepare_user_permissions(
            &cx,
            &revision,
            &plan,
            predecessor.epoch() + 1,
            &PermissionSet::default(),
        )
        .await
        .unwrap();
    let mut receipt = None;
    tobkiri_gate::PreparedPermissionApproval::commit_all_with(vec![prepared], |batch| {
        receipt = Some(saved._root.commit_prepared_profile(
            batch,
            Some(predecessor.revision()),
            &revision,
        )?);
        Ok::<(), tobkiri_store::StoreError>(())
    })
    .unwrap();
    receipt.unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn registered_pair_preserves_both_targets_until_core_and_host_publication_settle() {
    let saved = store_save("paired-registered").await;
    let receipt = commit_successor(&saved).await;
    let wrong_core = store_save("unrelated-registered").await;
    with_setup_source(|owner, read, cancellation, budget| {
        definitions::candidate_selection_tests::seed_candidate(owner, true);
        let root = &owner.root;
        let profiles = root.join("profiles");
        for path in [root, &profiles] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let op = operation(read, owner, cancellation);
        let before = active_profile::load_existing_verified(&op, root, budget)
            .unwrap()
            .unwrap();
        let pointer = |field| before.pointer.text(&before.doc, field).unwrap();
        let parse = |value: &serde_json::Value| {
            CoreValue::parse_guest(&serde_json::to_vec(value).unwrap(), budget).unwrap()
        };
        let mut original = serde_json::json!({
            "profile_id": pointer("profile_id"),
            "profile_revision": pointer("profile_revision"),
            "activation_id": pointer("activation_id"),
            "plan_digest": pointer("plan_digest"),
            "lock_digest": pointer("lock_digest"),
            "profile_definition_digest": Digest::hash(b"original definition").as_str(),
            "security_epoch": 1
        });
        let predecessor = parse(&original);
        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        let old_target = core_save(&saved.receipt);
        stage(&op, &scope, &predecessor, &old_target, budget).unwrap();
        record_commit(&op, &scope, &saved.receipt, budget).unwrap();
        assert!(
            super::read(&op, &scope, budget)
                .unwrap()
                .unwrap()
                .successor
                .is_none()
        );

        original["profile_revision"] =
            serde_json::json!(Digest::hash(b"new original Profile").as_str());
        original["activation_id"] = serde_json::json!("activation:defaults-successor");
        original["plan_digest"] = serde_json::json!(Digest::hash(b"new original plan").as_str());
        let successor = parse(&original);
        let new_target = core_save(&receipt);
        let wrong_target = core_save(&wrong_core.receipt);
        assert!(
            stage_registered(
                &op,
                &scope,
                successor.share(),
                &wrong_target,
                &new_target,
                None,
                budget
            )
            .is_err()
        );
        assert!(
            stage_registered(
                &op,
                &scope,
                successor.share(),
                &old_target,
                &wrong_target,
                None,
                budget
            )
            .is_err()
        );
        stage_registered(
            &op,
            &scope,
            successor.share(),
            &old_target,
            &new_target,
            None,
            budget,
        )
        .unwrap();
        let pending = super::read(&op, &scope, budget).unwrap().unwrap();
        assert!(
            pending
                .active
                .candidate
                .eq_guest(&predecessor, budget)
                .unwrap()
        );
        assert!(!pending.successor.unwrap().core_saved);
        let expected_core = new_target.data(budget).unwrap();
        let predecessor_core = old_target.data(budget).unwrap();
        assert!(require_exact_ready(&op, &scope, &successor, &expected_core, budget).is_err());
        assert!(require_exact_ready(&op, &scope, &predecessor, &predecessor_core, budget).is_err());
        assert!(record_commit(&op, &scope, &saved.receipt, budget).is_err());
        assert!(record_commit(&op, &scope, &wrong_core.receipt, budget).is_err());
        drop(scope);
        assert_eq!(
            for_active(&op, root, &predecessor, &before, budget)
                .unwrap()
                .unwrap()
                .target()
                .operation,
            old_target.operation
        );
        let pair = OriginalSetupCorePair::new(&read.invocation).unwrap();
        let successor_bytes = successor.encode_guest(budget).unwrap();
        let recovery = pair
            .reconcile_registered_candidate(
                owner,
                cancellation,
                successor_bytes.as_bytes(),
                budget,
                |target| {
                    assert_eq!(target.operation, new_target.operation);
                    Ok(saved
                        ._root
                        .recover_profile_save_for_operation(
                            &target.profile_id,
                            &target.operation,
                            saved._gate.control(),
                        )
                        .unwrap())
                },
            )
            .unwrap();
        assert!(
            matches!(recovery, SetupCoreReconciliation::Saved(receipt) if receipt.operation() == &new_target.operation)
        );

        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        require_exact_ready(&op, &scope, &successor, &expected_core, budget).unwrap();
        assert!(require_ready(&op, &scope, &successor, budget).is_err());
        let previous = serde_json::from_slice::<serde_json::Value>(
            &fs::read(profiles.join("active.json")).unwrap(),
        )
        .unwrap();
        let intent = parse(&serde_json::json!({
            "schema": "io.tobkiri.profile-publication-intent.v1",
            "predecessor": previous, "candidate": original,
            "confirmation_digest": Digest::hash(b"successor confirmation").as_str()
        }));
        publication_begin::persist_initial_intent(&op, &scope, intent, budget).unwrap();
        let intent = read_intent(&op, &profiles).unwrap().unwrap();
        require_intent_ready_for_core(&op, &scope, &intent, &expected_core, budget).unwrap();
        assert!(require_intent_ready(&op, &scope, &intent, budget).is_err());
        assert!(require_intent_ready_strict(&op, &scope, &intent, budget).is_err());
        assert!(promote_published_successor(&op, &scope, &intent, budget).is_err());

        let relative = "workspaces/defaults/activation/activations/defaults-successor.json";
        let catalog = Digest::hash(b"source catalog");
        let bytes = serde_json::to_vec(&serde_json::json!({
            "profile": {"profile_id": original["profile_id"]},
            "lock": {"lock_digest": original["lock_digest"]},
            "plan": {"profile_revision": original["profile_revision"], "plan_digest": original["plan_digest"],
                "catalog_revision": catalog.as_str()},
            "activation": {
                "profile_id": original["profile_id"], "profile_revision": original["profile_revision"],
                "activation_id": original["activation_id"], "plan_digest": original["plan_digest"],
                "lock_digest": original["lock_digest"], "state": "active"
            }
        })).unwrap();
        fs::write(root.join(relative), &bytes).unwrap();
        fs::set_permissions(root.join(relative), fs::Permissions::from_mode(0o600)).unwrap();
        let snapshot_digest = CoreValue::parse_guest(&bytes, budget)
            .unwrap()
            .digest_guest(budget)
            .unwrap();
        let request = parse(&serde_json::json!({
            "profile_id": original["profile_id"], "profile_revision": original["profile_revision"],
            "activation_id": original["activation_id"], "plan_digest": original["plan_digest"],
            "lock_digest": original["lock_digest"], "activation_snapshot_path": relative,
            "activation_snapshot_digest": snapshot_digest.as_str(),
            "catalog_revision": catalog.as_str()
        }));
        active_profile::commit_verified(
            &op,
            root,
            &request,
            Some((&before.doc, &before.pointer)),
            || Ok(20),
            budget,
        )
        .unwrap();
        drop(scope);
        let after = active_profile::load_existing_verified(&op, root, budget)
            .unwrap()
            .unwrap();
        assert!(for_active(&op, root, &predecessor, &before, budget).is_err());
        assert_eq!(
            for_active(&op, root, &successor, &after, budget)
                .unwrap()
                .unwrap()
                .target()
                .operation,
            new_target.operation
        );

        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        promote_published_successor(&op, &scope, &intent, budget).unwrap();
        promote_published_successor(&op, &scope, &intent, budget).unwrap();
        require_exact_ready(&op, &scope, &successor, &expected_core, budget).unwrap();
        assert!(
            super::read(&op, &scope, budget)
                .unwrap()
                .unwrap()
                .successor
                .is_none()
        );
        assert!(profiles.join(JOURNAL).is_file());
    });
}

fn candidate(
    receipt: &ProfileSaveReceipt,
    budget: &std::sync::Arc<dyn AllocationBudget>,
) -> CoreValue {
    let plan = receipt.plan().as_str();
    let value = serde_json::json!({
        "profile_id": receipt.profile().as_str(),
        "profile_revision": receipt.revision().as_str(),
        "activation_id": format!("activation:{}-{}", receipt.profile().as_str(), &plan[7..23]),
        "plan_digest": plan,
        "lock_digest": Digest::hash(b"setup candidate lock").as_str(),
        "profile_definition_digest": Digest::hash(b"setup candidate definition").as_str(),
        "security_epoch": receipt.epoch(),
    });
    CoreValue::parse_guest(&serde_json::to_vec(&value).unwrap(), budget).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_without_pair_is_allowed_but_pending_pair_is_not_ready() {
    let saved = store_save("pending").await;
    with_setup_source(|owner, read, cancellation, budget| {
        let op = operation(read, owner, cancellation);
        let profiles = owner.root.join("profiles");
        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        let candidate = candidate(&saved.receipt, budget);
        let expected_core = core_save(&saved.receipt).data(budget).unwrap();

        require_ready(&op, &scope, &candidate, budget)
            .expect("legacy Setup without a pairing record remains compatible");
        assert!(require_exact_ready(&op, &scope, &candidate, &expected_core, budget).is_err());
        stage(&op, &scope, &candidate, &core_save(&saved.receipt), budget).unwrap();
        assert!(require_ready(&op, &scope, &candidate, budget).is_err());
        assert!(require_exact_ready(&op, &scope, &candidate, &expected_core, budget).is_err());
        assert!(profiles.join(PATH).is_file());

        // Retain the same fence on the original recovery route if a legacy
        // intent is already durable when the worker restarts.
        let legacy_intent = CoreValue::object_shared(
            [
                (
                    "schema",
                    CoreValue::string("io.tobkiri.profile-publication-intent.v1", budget).unwrap(),
                ),
                ("predecessor", CoreValue::null(budget).unwrap()),
                ("candidate", candidate.share()),
                (
                    "confirmation_digest",
                    CoreValue::string(
                        Digest::hash(b"recorded Setup confirmation").as_str(),
                        budget,
                    )
                    .unwrap(),
                ),
            ]
            .into_iter()
            .map(Ok),
            budget,
        )
        .unwrap();
        publication_begin::persist_initial_intent(&op, &scope, legacy_intent, budget).unwrap();
        let intent = read_intent(&op, &profiles).unwrap().unwrap();
        assert!(require_intent_ready(&op, &scope, &intent, budget).is_err());
        assert!(
            require_intent_ready_for_core(&op, &scope, &intent, &expected_core, budget,).is_err()
        );
        record_commit(&op, &scope, &saved.receipt, budget).unwrap();
        require_intent_ready(&op, &scope, &intent, budget).unwrap();
        require_exact_ready(&op, &scope, &candidate, &expected_core, budget).unwrap();
        require_intent_ready_strict(&op, &scope, &intent, budget).unwrap();
        require_intent_ready_for_core(&op, &scope, &intent, &expected_core, budget).unwrap();

        let candidate_bytes = candidate.encode_guest(budget).unwrap();
        let mut changed_candidate: serde_json::Value =
            serde_json::from_slice(candidate_bytes.as_bytes()).unwrap();
        changed_candidate["profile_revision"] =
            serde_json::json!(Digest::hash(b"different Setup candidate").as_str());
        let changed_candidate =
            CoreValue::parse_guest(&serde_json::to_vec(&changed_candidate).unwrap(), budget)
                .unwrap();
        assert!(
            require_exact_ready(&op, &scope, &changed_candidate, &expected_core, budget).is_err()
        );

        let mut changed_core: serde_json::Value =
            serde_json::from_slice(expected_core.encode_guest(budget).unwrap().as_bytes()).unwrap();
        changed_core["security_epoch"] = serde_json::json!(saved.receipt.epoch() + 1);
        let changed_core =
            CoreValue::parse_guest(&serde_json::to_vec(&changed_core).unwrap(), budget).unwrap();
        assert!(require_exact_ready(&op, &scope, &candidate, &changed_core, budget).is_err());
        assert!(
            require_intent_ready_for_core(&op, &scope, &intent, &changed_core, budget,).is_err()
        );

        // Legacy recovery retains optional-pair behavior, while the v4 path
        // rejects this same authenticated intent when its pair is missing.
        fs::remove_file(profiles.join(PATH)).unwrap();
        require_intent_ready(&op, &scope, &intent, budget).unwrap();
        assert!(require_intent_ready_strict(&op, &scope, &intent, budget).is_err());
        scope.directory.clear_journal(&op).unwrap();
        assert!(read_intent(&op, &profiles).unwrap().is_none());
        assert!(super::read(&op, &scope, budget).unwrap().is_none());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn paired_review_listing_rejects_a_pairless_intent_before_recovery() {
    let saved = store_save("pairless-recovery").await;
    with_setup_source(|owner, read, cancellation, budget| {
        let op = operation(read, owner, cancellation);
        let profiles = owner.root.join("profiles");
        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        let candidate = candidate(&saved.receipt, budget);
        let intent = CoreValue::object_shared(
            [
                (
                    "schema",
                    CoreValue::string("io.tobkiri.profile-publication-intent.v1", budget).unwrap(),
                ),
                ("predecessor", CoreValue::null(budget).unwrap()),
                ("candidate", candidate),
                (
                    "confirmation_digest",
                    CoreValue::string(
                        Digest::hash(b"pairless recovery confirmation").as_str(),
                        budget,
                    )
                    .unwrap(),
                ),
            ]
            .into_iter()
            .map(Ok),
            budget,
        )
        .unwrap();
        publication_begin::persist_initial_intent(&op, &scope, intent, budget).unwrap();
        drop(scope);

        assert!(
            read.enter_recovery_metered_with_paired_intent(owner, cancellation, true, budget)
                .is_err()
        );
        assert!(profiles.join(JOURNAL).is_file());
        assert!(
            !owner
                .root
                .join("workspaces")
                .join(saved.receipt.profile().as_str())
                .exists()
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn only_the_exact_committed_save_survives_reopen_and_authentication_tampering_fails() {
    let saved = store_save("expected").await;
    let other = store_save("other").await;
    with_setup_source(|owner, read, cancellation, budget| {
        let op = operation(read, owner, cancellation);
        let profiles = owner.root.join("profiles");
        let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
        let candidate = candidate(&saved.receipt, budget);
        stage(&op, &scope, &candidate, &core_save(&saved.receipt), budget).unwrap();

        assert!(record_commit(&op, &scope, &other.receipt, budget).is_err());
        assert!(require_ready(&op, &scope, &candidate, budget).is_err());

        let encoded = candidate.encode_guest(budget).unwrap();
        let mut changed_json: serde_json::Value =
            serde_json::from_slice(encoded.as_bytes()).unwrap();
        drop(encoded);
        changed_json["profile_revision"] =
            serde_json::json!(Digest::hash(b"changed setup attempt").as_str());
        let changed =
            CoreValue::parse_guest(&serde_json::to_vec(&changed_json).unwrap(), budget).unwrap();
        assert!(require_ready(&op, &scope, &changed, budget).is_err());
        assert!(stage(&op, &scope, &changed, &core_save(&saved.receipt), budget,).is_err());

        record_commit(&op, &scope, &saved.receipt, budget).unwrap();
        require_ready(&op, &scope, &candidate, budget).unwrap();
        drop(scope);

        let reopened = RecoveryScope::acquire(&op, &profiles).unwrap();
        require_ready(&op, &reopened, &candidate, budget)
            .expect("the exact committed pair remains authenticated after reopening");
        drop(reopened);

        let pair_path = profiles.join(PATH);
        let mut envelope: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&pair_path).unwrap()).unwrap();
        envelope["payload"]["core"]["security_epoch"] =
            serde_json::json!(saved.receipt.epoch() + 1);
        std::fs::write(&pair_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        let corrupted = RecoveryScope::acquire(&op, &profiles).unwrap();
        assert!(require_ready(&op, &corrupted, &candidate, budget).is_err());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_launch_requires_the_settled_pair_for_the_same_activation() {
    let saved = store_save("launch").await;
    with_setup_source(|owner, read, cancellation, budget| {
        definitions::candidate_selection_tests::seed_candidate(owner, false);
        let op = operation(read, owner, cancellation);
        let root = &owner.root;
        let profiles = root.join("profiles");
        for directory in [root, &profiles] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let capture = active_profile::load_existing_verified(&op, root, budget)
            .unwrap()
            .unwrap();
        let pointer = |field| capture.pointer.text(&capture.doc, field).unwrap();
        let mut fields = serde_json::json!({
            "profile_id": pointer("profile_id"),
            "profile_revision": pointer("profile_revision"),
            "activation_id": pointer("activation_id"),
            "plan_digest": pointer("plan_digest"),
            "lock_digest": pointer("lock_digest"),
            "profile_definition_digest": Digest::hash(b"setup definition").as_str(),
            "security_epoch": 1
        });
        let parse = |fields: &serde_json::Value| {
            CoreValue::parse_guest(&serde_json::to_vec(fields).unwrap(), budget).unwrap()
        };
        let candidate = parse(&fields);
        let observe = |identity: &CoreValue| for_active(&op, root, identity, &capture, budget);
        assert!(!is_present(&op, root).unwrap());
        assert!(observe(&candidate).unwrap().is_none());
        assert!(!profiles.join(LOCK).exists());
        fs::write(profiles.join(PATH), b"unexpected pair without a lock").unwrap();
        assert!(is_present(&op, root).is_err());
        assert!(observe(&candidate).is_err());
        fs::remove_file(profiles.join(PATH)).unwrap();

        {
            let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
            stage(&op, &scope, &candidate, &core_save(&saved.receipt), budget).unwrap();
        }
        assert!(observe(&candidate).is_err());
        {
            let scope = RecoveryScope::acquire(&op, &profiles).unwrap();
            record_commit(&op, &scope, &saved.receipt, budget).unwrap();
        }
        let expected = observe(&candidate).unwrap().unwrap();
        let expected = expected.target();
        assert_eq!(&expected.operation, saved.receipt.operation());
        assert_eq!(&expected.profile_id, saved.receipt.profile());
        assert_eq!(&expected.revision, saved.receipt.revision());
        assert_eq!(&expected.plan_digest, saved.receipt.plan());
        assert_eq!(expected.security_epoch, saved.receipt.epoch());
        fields["lock_digest"] = serde_json::json!(Digest::hash(b"changed lock").as_str());
        assert!(observe(&parse(&fields)).is_err());
        fs::remove_file(profiles.join("active.json")).unwrap();
        assert!(observe(&candidate).is_err());
        assert!(is_present(&op, root).unwrap());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn worker_candidate_can_reconcile_only_the_exact_recorded_core_save() {
    let saved = store_save("worker").await;
    let unrelated = store_save("unrelated").await;
    with_setup_source(|owner, read, cancellation, budget| {
        let pair = OriginalSetupCorePair::new(&read.invocation).unwrap();
        let expected = core_save(&saved.receipt);
        let candidate = candidate(&saved.receipt, budget);
        let worker = candidate.encode_guest(budget).unwrap();
        let mut changed: serde_json::Value = serde_json::from_slice(worker.as_bytes()).unwrap();
        changed["security_epoch"] = serde_json::json!(saved.receipt.epoch() + 1);
        let changed = serde_json::to_vec(&changed).unwrap();

        assert!(pair.read(owner, cancellation, budget).unwrap().is_none());
        assert!(matches!(
            pair.reconcile_review_candidate(owner, cancellation, worker.as_bytes(), budget, |_| {
                panic!("absent pair must not enter Core recovery")
            })
            .unwrap(),
            SetupCoreReconciliation::Absent
        ));
        assert!(
            pair.stage_review_candidate(owner, cancellation, b"{}", &expected, budget)
                .is_err()
        );
        assert!(!owner.root.join("profiles").exists());

        pair.stage_review_candidate(owner, cancellation, worker.as_bytes(), &expected, budget)
            .unwrap();
        assert!(
            pair.reconcile_review_candidate(owner, cancellation, &changed, budget, |_| {
                panic!("different candidate must not enter Core recovery")
            })
            .is_err()
        );
        assert!(matches!(
            pair.reconcile_review_candidate(
                owner,
                cancellation,
                worker.as_bytes(),
                budget,
                |core| {
                    assert_eq!(core.operation, expected.operation);
                    Ok(None)
                }
            )
            .unwrap(),
            SetupCoreReconciliation::AwaitingDecision
        ));
        let recovery = CoreControl::default();
        assert!(
            pair.reconcile_review_candidate(owner, cancellation, worker.as_bytes(), budget, |_| {
                Ok(unrelated
                    ._root
                    .profile_save_outcome(
                        unrelated.receipt.profile(),
                        unrelated.receipt.operation(),
                        &recovery,
                    )
                    .unwrap())
            })
            .is_err()
        );
        assert!(
            !pair
                .read(owner, cancellation, budget)
                .unwrap()
                .unwrap()
                .core_saved()
        );
        let receipt = pair
            .reconcile_review_candidate(owner, cancellation, worker.as_bytes(), budget, |core| {
                Ok(saved
                    ._root
                    .profile_save_outcome(&core.profile_id, &core.operation, &recovery)
                    .unwrap())
            })
            .unwrap();
        let SetupCoreReconciliation::Saved(receipt) = receipt else {
            panic!("Core must have settled this exact save");
        };
        assert_eq!(receipt.operation(), saved.receipt.operation());
        assert!(
            pair.read(owner, cancellation, budget)
                .unwrap()
                .unwrap()
                .core_saved()
        );
        assert!(
            pair.reconcile_review_candidate(owner, cancellation, worker.as_bytes(), budget, |_| {
                Ok(None)
            })
            .is_err()
        );
        assert!(pair.close_receipt().verified());
    });
}

fn review_profile_definition() -> Vec<u8> {
    let permissions = PermissionSet {
        audit_append: true,
        wasm: ResourceLimits {
            fuel_per_call: 100_000,
            memory_mib: 8,
            wall_ms: 5_000,
            table_elements: 1024,
            output_bytes: 1024 * 1024,
        },
        loops: tobkiri_gate::LoopLimits {
            max_iterations: 16,
            max_wall_ms: 300_000,
            max_cost_units: 100_000,
        },
        ..PermissionSet::default()
    };
    serde_json::to_vec(&serde_json::json!({
        "format": "tobkiri.published-profile/1",
        "packs": [],
        "publishers": {},
        "ceiling": permissions,
        "user_permissions": permissions,
        "pack_limits": {},
        "bindings": {},
        "overlay_order": [],
        "user_overlays": [],
        "startup": {"inputs": [], "ui": null}
    }))
    .unwrap()
}

fn review_checkpoint_target(
    checkpoint: &tobkiri_core::NativeProfileSaveCheckpoint<'_>,
) -> CoreSetupSave {
    CoreSetupSave {
        profile_id: checkpoint.profile_id.clone(),
        operation: checkpoint.operation.clone(),
        revision: checkpoint.revision.clone(),
        plan_digest: checkpoint.plan_digest.clone(),
        security_epoch: checkpoint.security_epoch,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn denied_setup_review_can_retry_and_recover_its_replacement_receipt() {
    use crate::original_authority::definitions::tests::Source;
    use tobkiri_core::{Core, CoreError, RuntimeOwner};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let source = Source::new(root.clone());
    let host = Arc::new(CheckpointReviewHost {
        pair_path: root.join("profiles").join(PATH),
        calls: AtomicUsize::new(0),
        approve: AtomicBool::new(false),
    });
    let runtime = RuntimeOwner::open(root.join("core")).unwrap();
    let invocation = runtime.begin_native_setup().unwrap();
    let engine = tobkiri_wasm::WasmEngine::new_with_control(runtime.control()).unwrap();
    let store = engine.native_setup_store(invocation.clone(), ()).unwrap();
    let cancellation = store.cancellation();
    let budget = store.allocation_owners().graph();
    let core = Core::from_runtime_owner(runtime, host.clone()).unwrap();
    let pair = OriginalSetupCorePair::new(&invocation).unwrap();
    let confirmation = CoreValue::parse_guest(
        &serde_json::to_vec(&serde_json::json!({
            "profile_id": "defaults",
            "profile_revision": Digest::hash(b"original defaults").as_str(),
            "plan_digest": Digest::hash(b"original plan").as_str(),
            "security_epoch": 1
        }))
        .unwrap(),
        budget,
    )
    .unwrap();
    let candidate = publication_begin::activation_candidate_from_confirmation(
        &confirmation,
        &Digest::hash(b"original lock"),
        &Digest::hash(b"original definition"),
        budget,
    )
    .unwrap()
    .encode_guest(budget)
    .unwrap();
    let definition = review_profile_definition();
    let core_retry = |target: &CoreSetupSave| {
        Ok(core
            .profile_save_retry_proof(
                &target.profile_id,
                &target.operation,
                &target.revision,
                &target.plan_digest,
                target.security_epoch,
            )
            .unwrap())
    };
    let mut previous = None;
    let refused = core
        .create_profile_with_native_review_and_checkpoint(
            &definition,
            "Tobkiri Harness".into(),
            |checkpoint| {
                let target = review_checkpoint_target(checkpoint);
                pair.stage_review_candidate(
                    &source,
                    cancellation,
                    candidate.as_bytes(),
                    &target,
                    budget,
                )
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
                assert!(
                    pair.review_retry_proof(
                        &source,
                        cancellation,
                        candidate.as_bytes(),
                        budget,
                        core_retry,
                    )
                    .unwrap()
                    .is_none()
                );
                previous = Some(target);
                Ok(())
            },
        )
        .await;
    assert!(matches!(
        refused,
        Err(CoreError::Gate(GateError::Denied(_)))
    ));
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
    let previous = previous.expect("the cancelled review was staged before display");
    let abandoned = pair
        .review_retry_proof(
            &source,
            cancellation,
            candidate.as_bytes(),
            budget,
            core_retry,
        )
        .unwrap()
        .expect("Core recorded the abandoned reservation before use");
    assert!(
        pair.retry_review_candidate(
            &source,
            cancellation,
            candidate.as_bytes(),
            &previous,
            &abandoned,
            budget,
        )
        .is_err()
    );

    let unrelated = RuntimeOwner::open(root.join("other-core")).unwrap();
    let unrelated_invocation = unrelated.begin_native_setup().unwrap();
    let unrelated_pair = OriginalSetupCorePair::new(&unrelated_invocation).unwrap();
    host.approve.store(true, Ordering::Relaxed);
    let saved = core
        .create_profile_with_native_review_and_checkpoint(
            &definition,
            "Tobkiri Harness".into(),
            |checkpoint| {
                let target = review_checkpoint_target(checkpoint);
                assert_ne!(target.operation, previous.operation);
                match unrelated_pair.retry_review_candidate(
                    &source,
                    cancellation,
                    candidate.as_bytes(),
                    &target,
                    &abandoned,
                    budget,
                ) {
                    Err(error) => assert_eq!(
                        error.message,
                        "Setup abandonment belongs to a different Core root"
                    ),
                    Ok(()) => panic!("a proof for another physical Core root was accepted"),
                }
                assert!(
                    pair.stage_review_candidate(
                        &source,
                        cancellation,
                        candidate.as_bytes(),
                        &target,
                        budget,
                    )
                    .is_err()
                );
                pair.retry_review_candidate(
                    &source,
                    cancellation,
                    candidate.as_bytes(),
                    &target,
                    &abandoned,
                    budget,
                )
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
                assert!(
                    pair.retry_review_candidate(
                        &source,
                        cancellation,
                        candidate.as_bytes(),
                        &target,
                        &abandoned,
                        budget,
                    )
                    .is_err()
                );
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(host.calls.load(Ordering::Relaxed), 2);
    assert!(
        core.profile_save_retry_proof(
            saved.profile(),
            saved.operation(),
            saved.revision(),
            saved.plan(),
            saved.epoch(),
        )
        .unwrap()
        .is_none()
    );
    assert!(
        !pair
            .read(&source, cancellation, budget)
            .unwrap()
            .unwrap()
            .core_saved()
    );

    // Simulate returning from a worker that never recorded the successful
    // receipt. Only the exact Core operation can close the persisted pair.
    let operation = saved.operation().clone();
    drop(saved);
    let recovered = pair
        .reconcile_review_candidate(
            &source,
            cancellation,
            candidate.as_bytes(),
            budget,
            |expected| {
                assert_eq!(expected.operation, operation);
                let current = core
                    .settled_profile_start(&expected.profile_id, &expected.operation)
                    .unwrap()
                    .unwrap();
                assert_eq!(current.head, expected.revision);
                assert_eq!(current.plan_digest, expected.plan_digest);
                assert_eq!(current.security_epoch, expected.security_epoch);
                Ok(core
                    .recover_profile_save_receipt_for_operation(
                        &expected.profile_id,
                        &expected.operation,
                    )
                    .unwrap())
            },
        )
        .unwrap();
    let SetupCoreReconciliation::Saved(receipt) = recovered else {
        panic!("Core must provide the exact saved receipt after the interrupted delivery");
    };
    assert_eq!(receipt.operation(), &operation);
    assert!(
        pair.read(&source, cancellation, budget)
            .unwrap()
            .unwrap()
            .core_saved()
    );
    assert!(pair.close_receipt().verified());
}

#[tokio::test(flavor = "current_thread")]
async fn registered_core_review_can_retry_without_replacing_the_saved_profile_or_its_predecessor() {
    use crate::original_authority::definitions::tests::Source;
    use tobkiri_core::{Core, CoreError, RuntimeOwner};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = Source::new(root.clone());
    definitions::candidate_selection_tests::seed_candidate(&source, true);
    let profiles = root.join("profiles");
    for path in [&root, &profiles] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let host = Arc::new(CheckpointReviewHost {
        pair_path: profiles.join(PATH),
        calls: AtomicUsize::new(0),
        approve: AtomicBool::new(true),
    });
    let runtime = RuntimeOwner::open(root.join("core")).unwrap();
    let invocation = runtime.begin_native_setup().unwrap();
    let engine = tobkiri_wasm::WasmEngine::new_with_control(runtime.control()).unwrap();
    let store = engine.native_setup_store(invocation.clone(), ()).unwrap();
    let cancellation = store.cancellation();
    let budget = store.allocation_owners().graph();
    let core = Core::from_runtime_owner(runtime, host.clone()).unwrap();
    let pair = OriginalSetupCorePair::new(&invocation).unwrap();
    let inspect = PublicationRead::new(&invocation).unwrap();
    let op =
        PublicationRead::operation(&invocation, &inspect.cleanup, &source, cancellation).unwrap();
    let active = active_profile::load_existing_verified(&op, &root, budget)
        .unwrap()
        .unwrap();
    let pointer = |field| active.pointer.text(&active.doc, field).unwrap();
    let encode = |value: &serde_json::Value| {
        CoreValue::parse_guest(&serde_json::to_vec(value).unwrap(), budget)
            .unwrap()
            .encode_guest(budget)
            .unwrap()
    };
    let mut original = serde_json::json!({
        "profile_id": pointer("profile_id"),
        "activation_id": pointer("activation_id"),
        "profile_revision": pointer("profile_revision"),
        "plan_digest": pointer("plan_digest"),
        "lock_digest": pointer("lock_digest"),
        "profile_definition_digest": Digest::hash(b"registered original definition").as_str(),
        "security_epoch": 1,
    });
    let previous_candidate = encode(&original);
    original["activation_id"] = serde_json::json!("activation:defaults-reconcile-reviewed");
    original["plan_digest"] = serde_json::json!(Digest::hash(b"registered additive plan").as_str());
    let successor_candidate = encode(&original);
    let definition = review_profile_definition();
    let previous_save = core
        .create_profile_with_native_review_and_checkpoint(
            &definition,
            "Configured Harness".into(),
            |checkpoint| {
                pair.stage_review_candidate(
                    &source,
                    cancellation,
                    previous_candidate.as_bytes(),
                    &review_checkpoint_target(checkpoint),
                    budget,
                )
                .map_err(|error| CoreError::Invalid(error.to_string()))
            },
        )
        .await
        .unwrap();
    pair.record_commit(&source, cancellation, &previous_save, budget)
        .unwrap();
    let predecessor = pair
        .registered_predecessor(&source, cancellation, budget)
        .unwrap();
    let predecessor = predecessor.target();
    assert_eq!(predecessor.operation, *previous_save.operation());
    let (profile, revision) = core.profile(previous_save.profile()).unwrap();
    let profile_data = serde_json::to_value(&profile).unwrap();
    let precondition = core
        .profile_save_precondition(previous_save.profile())
        .unwrap();
    assert_eq!(Some(&revision), precondition.head.as_ref());

    host.approve.store(false, Ordering::Relaxed);
    let denied = core
        .save_profile_with_native_review_and_checkpoint(
            profile.clone(),
            precondition.clone(),
            |checkpoint| {
                pair.stage_registered_candidate(
                    &source,
                    cancellation,
                    successor_candidate.as_bytes(),
                    predecessor,
                    &review_checkpoint_target(checkpoint),
                    None,
                    budget,
                )
                .map_err(|error| CoreError::Invalid(error.to_string()))
            },
        )
        .await;
    assert!(matches!(denied, Err(CoreError::Gate(GateError::Denied(_)))));
    assert_eq!(host.calls.load(Ordering::Relaxed), 2);
    let unchanged = core
        .profile_save_precondition(previous_save.profile())
        .unwrap();
    assert_eq!(unchanged.head, precondition.head);
    assert_eq!(unchanged.security_epoch, precondition.security_epoch);

    let proof = pair
        .registered_retry_proof(
            &source,
            cancellation,
            successor_candidate.as_bytes(),
            budget,
            |pending| {
                Ok(core
                    .profile_save_retry_proof(
                        &pending.profile_id,
                        &pending.operation,
                        &pending.revision,
                        &pending.plan_digest,
                        pending.security_epoch,
                    )
                    .unwrap())
            },
        )
        .unwrap()
        .unwrap();
    host.approve.store(true, Ordering::Relaxed);
    let approved = core
        .save_profile_with_native_review_and_checkpoint(profile, precondition, |checkpoint| {
            let successor = review_checkpoint_target(checkpoint);
            assert_ne!(&successor.operation, proof.operation());
            pair.stage_registered_candidate(
                &source,
                cancellation,
                successor_candidate.as_bytes(),
                predecessor,
                &successor,
                Some(&proof),
                budget,
            )
            .map_err(|error| CoreError::Invalid(error.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(host.calls.load(Ordering::Relaxed), 3);
    assert_eq!(approved.profile(), previous_save.profile());
    assert_eq!(approved.epoch(), previous_save.epoch() + 1);
    assert_eq!(
        serde_json::to_value(core.profile(approved.profile()).unwrap().0).unwrap(),
        profile_data
    );

    let recovered = pair
        .reconcile_registered_candidate(
            &source,
            cancellation,
            successor_candidate.as_bytes(),
            budget,
            |pending| {
                assert_eq!(&pending.operation, approved.operation());
                let live = core
                    .settled_profile_start(&pending.profile_id, &pending.operation)
                    .unwrap()
                    .unwrap();
                assert_eq!(live.head, pending.revision);
                assert_eq!(live.plan_digest, pending.plan_digest);
                assert_eq!(live.security_epoch, pending.security_epoch);
                Ok(core
                    .recover_profile_save_receipt_for_operation(
                        &pending.profile_id,
                        &pending.operation,
                    )
                    .unwrap())
            },
        )
        .unwrap();
    assert!(matches!(recovered, SetupCoreReconciliation::Saved(receipt)
        if receipt.operation() == approved.operation()));
    assert_eq!(host.calls.load(Ordering::Relaxed), 3);
    let current = active_profile::load_existing_verified(&op, &root, budget)
        .unwrap()
        .unwrap();
    assert!(
        active
            .pointer
            .matches(&active.doc, &current.pointer, &current.doc)
    );
    assert!(pair.close_receipt().verified());
}

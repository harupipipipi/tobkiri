use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tobkiri_canon::{
    Digest,
    ids::{PackId, ProfileId, RequestId, ShapeRef},
};
use tobkiri_gate::{
    ApprovalAnswer, ApprovalPrompt, ApprovalStore, CallCx, CoreControl, FrozenPortTarget,
    GateEngine, GrantId, HostIo, MediatorChain, PackPolicy, PermissionSet, PortBindings, Principal,
    TrustedPrompt,
};
use tobkiri_manifest::VerifiedPack;
use tobkiri_profile::{CompiledProfile, Profile, compile};
#[cfg(test)]
use tobkiri_store::DataRoot;
use tobkiri_store::{Approvals, AuditLog, AuditQuota, ProfileSaveReceipt};

use crate::{
    AuditRunJournal, CoreError, RuntimeOwner, Session,
    profiles::{Profiles, load_packs, old_hashes, published},
};

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[path = "runtime_owner_tests.rs"]
mod runtime_owner_tests;

/// Generic Core configuration. Pack initialization is bound to verified artifact bytes.
#[derive(Default)]
pub struct CoreConfig {
    test_data_root: Option<PathBuf>,
}
impl CoreConfig {
    /// A test-only data root override is available in debug/test builds.
    #[cfg(debug_assertions)]
    pub fn for_test_data_root(path: PathBuf) -> Self {
        Self {
            test_data_root: Some(path),
        }
    }
}

/// Core owns runtime and Profile data; hosts only render trusted surfaces.
pub struct Core {
    host: Arc<dyn HostIo>,
    profiles: Profiles,
    admissions: crate::admission::Admissions,
    capacity: tobkiri_gate::CapacityLedger,
    /// One bounded native-control account shared by all Profile Gates,
    /// contexts, retained catalogs and execution records owned by this Core.
    control: CoreControl,
    filesystem: Option<Arc<crate::filesystem_registry::CoreFilesystem>>,
    /// Per-Core trusted process descriptor catalog: one bounded owner holding
    /// the append-only entry slots, the move-only launch key and every
    /// retained descriptor. Absent when initialization or the platform fails
    /// closed; its absence never weakens other Core services.
    processes: Option<crate::process_catalog::ProcessCatalog>,
    recovery: BTreeMap<ProfileId, ProfileRecoveryStatus>,
    #[cfg(test)]
    audit_timing: Option<Arc<crate::test_support::AuditTiming>>,
}

/// Read-only evidence from synchronous recovery. This never authorizes work;
/// startup still requires the asynchronous barrier and current durable status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileRecoveryStatus {
    Dormant,
    IntegrityFault {
        code: tobkiri_gate::IntegrityFaultCode,
    },
    RecoveryUnavailable {
        code: &'static str,
    },
}

/// Exact Core inputs expected by a trusted activation that starts a Session.
/// The digests identify the Core Profile and resolved native plan. Legacy
/// activation identifiers and approval authority are owned by their caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileStartBinding {
    pub profile_id: ProfileId,
    pub head: Digest,
    pub plan_digest: Digest,
    pub security_epoch: u64,
}

/// Exact proposal facts available while a native Profile save is awaiting its
/// grouped review. The operation is the live User reservation which keys the
/// eventual Store decision. This borrowed checkpoint carries no consent or
/// execution authority and is valid only during the caller callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeProfileSaveCheckpoint<'a> {
    pub profile_id: &'a ProfileId,
    pub operation: &'a GrantId,
    pub revision: &'a Digest,
    pub plan_digest: &'a Digest,
    pub security_epoch: u64,
}

impl ProfileStartBinding {
    pub(crate) fn from_save(receipt: &tobkiri_store::ProfileSaveReceipt) -> Self {
        Self {
            profile_id: receipt.profile().clone(),
            head: receipt.revision().clone(),
            plan_digest: receipt.plan().clone(),
            security_epoch: receipt.epoch(),
        }
    }
}

fn start_binding_changed() -> CoreError {
    tobkiri_store::StoreError::Conflict("Profile start binding changed".into()).into()
}

fn recovery_status(error: &CoreError) -> ProfileRecoveryStatus {
    match error {
        CoreError::Gate(tobkiri_gate::GateError::Integrity(code))
        | CoreError::Store(tobkiri_store::StoreError::Integrity(code)) => {
            ProfileRecoveryStatus::IntegrityFault { code: *code }
        }
        CoreError::Gate(error) => ProfileRecoveryStatus::RecoveryUnavailable { code: error.code() },
        _ => ProfileRecoveryStatus::RecoveryUnavailable {
            code: "persistence",
        },
    }
}

struct Prompt(Arc<dyn HostIo>);
#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveApprovalMode {
    Individual,
    NativeReview,
}

fn has_duplicate_permission_keys(permissions: &PermissionSet) -> bool {
    let mut roots = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    permissions
        .fs
        .iter()
        .any(|entry| !roots.insert(&entry.root))
        || permissions
            .secrets
            .iter()
            .any(|entry| !secrets.insert(&entry.name))
}

#[async_trait::async_trait]
impl TrustedPrompt for Prompt {
    async fn prompt_approval(&self, prompt: ApprovalPrompt) -> ApprovalAnswer {
        self.0.prompt_approval(prompt).await
    }
    async fn prompt_approval_review(
        &self,
        review: &mut tobkiri_gate::ApprovalReviewBatch<'_>,
    ) -> Result<(), tobkiri_gate::GateError> {
        self.0.prompt_approval_review(review).await
    }
}

impl Core {
    /// Begin native DATA with this actual runtime owner. Source/effect policy is
    /// separate; this cannot reset another invocation's Store claim or limits.
    pub fn begin_native_setup(&self) -> Result<tobkiri_gate::NativeSetupInvocation, CoreError> {
        crate::runtime_owner::begin(&self.profiles.root, &self.capacity, &self.control)
    }

    /// Retain verified installer Pack archives after the native owner is
    /// adopted. The invocation continues to use that same owner's limits.
    pub fn native_setup_archives<'a>(
        &self,
        invocation: &'a tobkiri_gate::NativeSetupInvocation,
    ) -> Result<crate::NativeSetupArchives<'a>, CoreError> {
        crate::NativeSetupArchives::new(&self.profiles.root, &self.control, invocation)
    }

    #[cfg(unix)]
    pub(crate) fn native_artifact_invocation(
        &self,
    ) -> Result<tobkiri_gate::NativeSetupInvocation, CoreError> {
        self.begin_native_setup()
    }

    pub(crate) fn load_profile_packs(
        &self,
        profile: &Profile,
    ) -> Result<Vec<VerifiedPack>, CoreError> {
        load_packs(profile, &self.control, &self.profiles.root)
    }

    /// Open the in-process Core with no listener and no provider-specific route.
    pub fn open(config: CoreConfig, host: Arc<dyn HostIo>) -> Result<Self, CoreError> {
        let default = dirs::data_local_dir()
            .ok_or_else(|| CoreError::Invalid("platform data directory is unavailable".into()))?
            .join("Tobkiri");
        let owner = RuntimeOwner::open(config.test_data_root.as_ref().unwrap_or(&default))?;
        Self::from_runtime_owner(owner, host)
    }

    /// Adopt the actual bootstrap owner, including all live native reservations.
    /// Root descriptors, ledger and control are moved, never reopened/replaced.
    /// The original Core recovery and service initialization then run normally.
    pub fn from_runtime_owner(
        owner: RuntimeOwner,
        host: Arc<dyn HostIo>,
    ) -> Result<Self, CoreError> {
        let RuntimeOwner {
            root,
            capacity,
            control,
        } = owner;
        let filesystem =
            crate::filesystem_registry::CoreFilesystem::new(&root, control.clone()).ok();
        // The process owner shares THIS SAME CoreControl account; entropy or
        // platform failure leaves the component absent without weakening Core.
        let processes = crate::process_catalog::ProcessCatalog::new(control.clone()).ok();
        let mut core = Self {
            capacity,
            control,
            filesystem,
            processes,
            host,
            profiles: Profiles { root },
            admissions: crate::admission::Admissions::default(),
            recovery: BTreeMap::new(),
            #[cfg(test)]
            audit_timing: None,
        };
        let profiles = core.profile_ids()?;
        for profile in profiles {
            // Expire only fully verified persisted deadlines before opening the
            // audit sink. A corrupt record is never guessed or repaired here.
            let recovered = (|| {
                core.profiles
                    .root
                    .recover_profile_save(&profile, &core.control)?;
                let approvals = Approvals::open(&core.profiles.root, &profile)?;
                let now = u64::try_from(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| CoreError::Gate(tobkiri_gate::GateError::Unavailable))?
                        .as_millis(),
                )
                .map_err(|_| CoreError::Gate(tobkiri_gate::GateError::Unavailable))?;
                approvals.expire_terminal(&profile, now)?;
                if let tobkiri_gate::AdmissionStatus::IntegrityFault { code } =
                    approvals.admission_status(&profile)?
                {
                    return Err(tobkiri_gate::GateError::Integrity(code).into());
                }
                let (gate, _) = core.authority_for_id(&profile)?;
                core.admissions.install(profile.clone(), gate)?;
                Ok::<(), CoreError>(())
            })();
            let status = match recovered {
                Ok(()) => ProfileRecoveryStatus::Dormant,
                Err(error) => recovery_status(&error),
            };
            // Faulted profiles have no Gate/barrier here. Hosts may inspect
            // immutable profile documents while all effect routes stay denied.
            core.recovery.insert(profile, status);
        }
        Ok(core)
    }

    /// Register a trusted already-open directory for explicit configuration.
    /// This creates only an identity and rights ceiling, never an approval.
    /// Configure and approve that exact ID in the Profile before guest use.
    /// Native directory-selection/configuration UI is a separate host concern.
    pub fn register_filesystem_root(
        &self,
        directory: std::fs::File,
        rights: crate::FilesystemRights,
    ) -> Result<crate::FilesystemRoot, CoreError> {
        self.filesystem
            .as_ref()
            .ok_or(tobkiri_gate::GateError::Unavailable)?
            .register(directory, rights)
            .map_err(|error| CoreError::Runtime(error.to_string()))
    }

    /// Register a trusted already-open executable descriptor and a separate
    /// already-open working-directory descriptor under a bounded program id.
    /// Registration retains the original `File` objects, derives stat facts
    /// and a bounded streamed SHA-256 checked against the required expected
    /// digest, then re-observes both descriptors for drift.
    ///
    /// This records catalog facts only - never a launch, approval, jail, or
    /// exec-readiness proof. Descriptor custody, digest equality and a
    /// before/after sample do not prove immutable bytes, freedom from
    /// concurrent writers, effective access, caller liveness, current policy,
    /// or format/interpreter support. An absent cwd is not representable and
    /// is never substituted; `proc`/`pty` remain `Unavailable`.
    pub fn register_process_catalog_entry(
        &self,
        program_id: &str,
        executable: std::fs::File,
        expected_executable_digest: &Digest,
        catalog_label: &str,
        cwd: std::fs::File,
        cwd_label: &str,
    ) -> Result<(), crate::ProcessRegistrationError> {
        self.processes
            .as_ref()
            .ok_or(crate::ProcessRegistrationError::Unavailable)?
            .register(
                program_id,
                executable,
                expected_executable_digest,
                catalog_label,
                cwd,
                cwd_label,
            )
    }

    fn authority(&self, profile: &Profile) -> Result<(Arc<GateEngine>, Arc<AuditLog>), CoreError> {
        self.authority_for_id(&profile.id)
    }
    #[cfg(test)]
    pub(crate) fn set_audit_timing(&mut self, timing: Arc<crate::test_support::AuditTiming>) {
        self.audit_timing = Some(timing);
    }
    fn authority_for_id(
        &self,
        id: &ProfileId,
    ) -> Result<(Arc<GateEngine>, Arc<AuditLog>), CoreError> {
        self.authority_for_host(id, self.host.clone())
    }

    fn authority_for_host(
        &self,
        id: &ProfileId,
        host: Arc<dyn HostIo>,
    ) -> Result<(Arc<GateEngine>, Arc<AuditLog>), CoreError> {
        let approvals = Arc::new(Approvals::open(&self.profiles.root, id)?);
        if let tobkiri_gate::AdmissionStatus::IntegrityFault { code } =
            approvals.admission_status(id)?
        {
            return Err(tobkiri_gate::GateError::Integrity(code).into());
        }
        let audit = match AuditLog::open(&self.profiles.root, id, AuditQuota::default()) {
            Ok(audit) => Arc::new(audit),
            Err(tobkiri_store::StoreError::Integrity(code)) => {
                // The domain latch precedes Gate construction so another Core
                // cannot admit work after audit-chain verification failed here.
                approvals.latch_integrity(id, code)?;
                return Err(tobkiri_store::StoreError::Integrity(code).into());
            }
            Err(error) => return Err(error.into()),
        };
        // The diagnostic wrapper exists only in unit tests and delegates to
        // this exact real sink. The journal still receives the concrete log.
        #[cfg(test)]
        let gate_audit: Arc<dyn tobkiri_gate::AuditSink> = match &self.audit_timing {
            Some(timing) => crate::test_support::timed_audit_sink(audit.clone(), timing.clone()),
            None => audit.clone(),
        };
        #[cfg(not(test))]
        let gate_audit = audit.clone();
        let gate = Arc::new(GateEngine::new_with_control(
            approvals,
            gate_audit,
            Arc::new(Prompt(host)),
            MediatorChain::default(),
            self.control.clone(),
        ));
        Ok((gate, audit))
    }

    async fn ensure_admission(&self, id: &ProfileId) -> Result<(), CoreError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(CoreError::Gate(tobkiri_gate::GateError::Unavailable));
        }
        self.profiles.root.recover_profile_save(id, &self.control)?;
        let (gate, _) = self.authority_for_id(id)?;
        self.admissions
            .install(id.clone(), gate)?
            .ensure_ready()
            .await
    }

    /// Inspect recovery without creating a Gate, Session, or guest authority.
    pub fn profile_recovery_status(
        &self,
        id: &ProfileId,
    ) -> Result<ProfileRecoveryStatus, CoreError> {
        let approvals = match Approvals::open(&self.profiles.root, id) {
            Ok(approvals) => approvals,
            Err(error) => {
                return self
                    .recovery
                    .get(id)
                    .copied()
                    .map_or_else(|| Err(error.into()), Ok);
            }
        };
        if let tobkiri_gate::AdmissionStatus::IntegrityFault { code } =
            approvals.admission_status(id)?
        {
            return Ok(ProfileRecoveryStatus::IntegrityFault { code });
        }
        Ok(self
            .recovery
            .get(id)
            .copied()
            .unwrap_or(ProfileRecoveryStatus::Dormant))
    }

    /// Capture save conditions for an exact target, without a Gate or Session.
    /// A fresh target may initialize its native directory/authority schema.
    /// This does not write a revision, grant permissions, run a Pack or recover
    /// a pending decision. A headless target may have a nonzero epoch.
    /// Retain the target and exact candidate with these facts, then pass the
    /// head/epoch to save_profile_at_epoch. This is not approval or readiness.
    pub fn profile_save_precondition(
        &self,
        id: &ProfileId,
    ) -> Result<crate::ProfileSavePrecondition, CoreError> {
        let (head, security_epoch) = self.profiles.root.profile_save_snapshot(id)?;
        Ok(crate::ProfileSavePrecondition {
            profile_id: id.clone(),
            head,
            security_epoch,
        })
    }

    fn user_context(&self, profile: &Profile, gate: &GateEngine) -> Result<CallCx, CoreError> {
        let control = gate.control().clone();
        let cancellation = tobkiri_gate::CancellationToken::new_with_control(&control)
            .map_err(tobkiri_gate::GateError::from)?;
        Ok(CallCx::try_root_with_control(
            profile.id.clone(),
            Principal::User,
            RequestId::new(format!("req_{}", ulid::Ulid::new()))?,
            cancellation,
            Instant::now()
                .checked_add(Duration::from_millis(profile.ceiling.wasm.wall_ms))
                .ok_or_else(|| {
                    CoreError::Invalid("wall ceiling exceeds the supported clock range".into())
                })?,
            profile.ceiling.wasm.clone(),
            control,
        )?
        .with_security_epoch(gate.epoch(&profile.id)?))
    }

    /// Validate conflicts and obtain all required native approvals before
    /// installing any of this save's permission effects. A refusal during
    /// preparation leaves earlier approvals unapplied. Permission-effect commit
    /// and head/epoch commit use the coordinated durable Store decision;
    /// an error after that decision does not establish rollback.
    pub async fn save_profile(
        &self,
        profile: Profile,
        expected: Option<Digest>,
    ) -> Result<Digest, CoreError> {
        self.save_profile_bound(
            profile,
            expected,
            None,
            SaveApprovalMode::Individual,
            |_| Ok(()),
        )
        .await
        .map(|receipt| receipt.revision().clone())
    }

    /// Save only against the authority epoch shown in an existing native review.
    /// This precondition is data, not approval or a final activation receipt.
    /// Ordinary native permission preparation and durable commit still apply.
    /// A caller must also bind the candidate and expected head to that review;
    /// this method does not certify an application-specific confirmation.
    pub async fn save_profile_at_epoch(
        &self,
        profile: Profile,
        expected: Option<Digest>,
        expected_epoch: u64,
    ) -> Result<Digest, CoreError> {
        self.save_profile_bound(
            profile,
            expected,
            Some(expected_epoch),
            SaveApprovalMode::Individual,
            |_| Ok(()),
        )
        .await
        .map(|receipt| receipt.revision().clone())
    }

    /// Retain one exact native save operation across its complete review.
    /// The native Host must implement the separate trusted grouped surface;
    /// unsupported surfaces fail closed, without individual-prompt fallback.
    /// A precondition or renderer response is never consent. The Host must bind
    /// actual trusted input and complete display to this live call before use.
    /// After commit starts, retain its typed outcome independently of UI close.
    pub async fn save_profile_with_native_review(
        &self,
        profile: Profile,
        precondition: crate::ProfileSavePrecondition,
    ) -> Result<Digest, CoreError> {
        self.save_profile_with_native_review_for_start(profile, precondition)
            .await
            .map(|binding| binding.head)
    }

    /// Save through the same native review and return the exact durable inputs
    /// for a subsequent bound start. The Store decision supplies the Profile,
    /// revision, resolved plan and security epoch. The eventual start checks
    /// that this approved version and epoch are still current.
    pub async fn save_profile_with_native_review_for_start(
        &self,
        profile: Profile,
        precondition: crate::ProfileSavePrecondition,
    ) -> Result<ProfileStartBinding, CoreError> {
        let receipt = self
            .save_profile_with_native_review_and_checkpoint(profile, precondition, |_| Ok(()))
            .await?;
        Ok(ProfileStartBinding::from_save(&receipt))
    }

    /// Save through the native grouped review and synchronously checkpoint its
    /// exact proposal before the Host can display or resolve the review. The
    /// callback is not consent; its error aborts before display and drops every
    /// pending reservation. Success returns the actual durable Store receipt.
    pub async fn save_profile_with_native_review_and_checkpoint<F>(
        &self,
        profile: Profile,
        precondition: crate::ProfileSavePrecondition,
        checkpoint: F,
    ) -> Result<ProfileSaveReceipt, CoreError>
    where
        F: for<'checkpoint> FnOnce(
                &NativeProfileSaveCheckpoint<'checkpoint>,
            ) -> Result<(), CoreError>
            + Send,
    {
        if profile.id != precondition.profile_id {
            return Err(CoreError::Invalid("native review target differs".into()));
        }
        self.save_profile_bound(
            profile,
            precondition.head,
            Some(precondition.security_epoch),
            SaveApprovalMode::NativeReview,
            checkpoint,
        )
        .await
    }

    async fn save_profile_bound<F>(
        &self,
        profile: Profile,
        expected: Option<Digest>,
        expected_epoch: Option<u64>,
        approval_mode: SaveApprovalMode,
        checkpoint: F,
    ) -> Result<ProfileSaveReceipt, CoreError>
    where
        F: for<'checkpoint> FnOnce(
                &NativeProfileSaveCheckpoint<'checkpoint>,
            ) -> Result<(), CoreError>
            + Send,
    {
        self.ensure_admission(&profile.id).await?;
        let current = self.profiles.head(&profile.id)?;
        if current != expected {
            return Err(CoreError::Invalid(
                "Profile head changed; reload before applying the edit".into(),
            ));
        }
        let previous = if current.is_some() {
            Some(self.profiles.load(&profile.id)?.0)
        } else {
            None
        };
        let packs = self.load_profile_packs(&profile)?;
        let compiled = compile(&profile, &packs).map_err(CoreError::Conflicts)?;
        let (gate, _) = self.authority(&profile)?;
        register_policies(&gate, &profile, &packs)?;
        register_views(&gate, &compiled)?;
        let cx = self
            .user_context(&profile, &gate)?
            .with_revision(compiled.plan_digest.clone());
        if expected_epoch.is_some_and(|epoch| epoch != cx.security_epoch()) {
            return Err(CoreError::Invalid(
                "Profile authority changed; reload before applying the edit".into(),
            ));
        }
        let old = old_hashes(previous.as_ref());
        // Admit the complete retention array before constructing it. Each
        // preparation separately retains its original reservation and the
        // actual owned policy capacities under this SAME CoreControl account.
        let approval_count = packs
            .len()
            .checked_add(1)
            .ok_or(tobkiri_gate::GateError::Unavailable)?;
        let grouped = approval_mode == SaveApprovalMode::NativeReview;
        let mut pack_approvals = crate::native_profile_review::FundedArray::new(
            &self.control,
            if grouped { 0 } else { approval_count },
        )?;
        let mut pending = crate::native_profile_review::FundedArray::new(
            &self.control,
            if grouped { approval_count } else { 0 },
        )?;
        for pack in &packs {
            if grouped {
                pending.values.push(
                    gate.review_pack_permissions(
                        &cx,
                        &pack.manifest.id,
                        old.get(&pack.manifest.id),
                        &pack.hash,
                    )
                    .await?,
                );
            } else {
                pack_approvals.values.push(
                    gate.prepare_pack_permissions(
                        &cx,
                        &pack.manifest.id,
                        old.get(&pack.manifest.id),
                        &pack.hash,
                    )
                    .await?,
                );
            }
        }
        let digest = self.profiles.write_revision(&profile)?;
        let target_epoch = cx
            .security_epoch()
            .checked_add(1)
            .ok_or_else(|| CoreError::Invalid("security epoch exhausted".into()))?;
        let maximum = profile
            .user_permissions
            .clone()
            .unwrap_or_default()
            .intersect(&profile.ceiling);
        let native_user_review = if grouped {
            Some(
                gate.review_user_permissions(
                    &cx,
                    &digest,
                    &compiled.plan_digest,
                    target_epoch,
                    &maximum,
                )
                .await?,
            )
        } else {
            pack_approvals.values.push(
                gate.prepare_user_permissions(
                    &cx,
                    &digest,
                    &compiled.plan_digest,
                    target_epoch,
                    &maximum,
                )
                .await?,
            );
            None
        };
        // The pending/prepared value owns its separately charged narrowed
        // policy. Do not retain this temporary copy across native UI await.
        drop(maximum);
        let native_content = if let Some(user_review) = native_user_review {
            // The durable Store decision is keyed by this User reservation,
            // even when the permission lattice requires no User prompt.
            let checkpoint_data = NativeProfileSaveCheckpoint {
                profile_id: &profile.id,
                operation: user_review.reservation_id(),
                revision: &digest,
                plan_digest: &compiled.plan_digest,
                security_epoch: target_epoch,
            };
            let content = crate::native_profile_review::capture(
                &profile,
                &packs,
                &digest,
                &compiled.plan_digest,
                &crate::ProfileSavePrecondition {
                    profile_id: profile.id.clone(),
                    head: expected.clone(),
                    security_epoch: cx.security_epoch(),
                },
                checkpoint_data.operation,
                &self.control,
            )?;
            checkpoint(&checkpoint_data)?;
            pending.values.push(user_review);
            Some(content)
        } else {
            None
        };
        let completed_review = if let Some(content) = &native_content {
            Some(
                tobkiri_gate::PendingPermissionReview::request_all(
                    pending.values,
                    content.as_bytes(),
                )
                .await?,
            )
        } else {
            None
        };
        let mut committed = None;
        let commit = |batch: &tobkiri_gate::PermissionApprovalBatch<'_, '_>| {
            committed = Some(self.profiles.root.commit_prepared_profile(
                batch,
                expected.as_ref(),
                &digest,
            )?);
            Ok(())
        };
        // This section contains no await: native close/cancellation must retain
        // the exact durable outcome and uncertainty identity after it starts.
        let result: Result<(), tobkiri_store::StoreError> = match completed_review {
            Some(review) => review.commit_all_with(commit),
            None => tobkiri_gate::PreparedPermissionApproval::commit_all_with(
                pack_approvals.values,
                commit,
            ),
        };
        if let Err(error) = result {
            if let Some(receipt) = committed {
                // The durable decision/head succeeded before audit delivery
                // failed. Preserve its exact identity instead of implying a
                // rejected/rolled-back save or authorizing another attempt.
                return Err(receipt.delivery_uncertainty(error).into());
            }
            return Err(match error {
                tobkiri_store::StoreError::Gate(error) => CoreError::Gate(error),
                error => error.into(),
            });
        }
        committed.ok_or_else(|| tobkiri_gate::GateError::Unavailable.into())
    }

    /// Finish only an already-decided save without creating a Session or
    /// replaying activation/approval effects. Native recovery may then inspect
    /// the exact outcome; matching the current head alone is never a receipt.
    pub fn recover_profile_save(
        &self,
        profile: &ProfileId,
    ) -> Result<Option<tobkiri_store::ProfileSaveReceipt>, CoreError> {
        Ok(self
            .profiles
            .root
            .recover_profile_save(profile, &self.control)?)
    }

    /// Recover the exact Core start binding named by a recorded native review.
    /// An absent decision returns no binding. A committed but stale binding
    /// returns a conflict. The caller still owns product activation and must
    /// revalidate its own activation before passing this result to `start_bound`.
    pub fn recover_profile_start_for_operation(
        &self,
        profile: &ProfileId,
        operation: &tobkiri_gate::GrantId,
    ) -> Result<Option<ProfileStartBinding>, CoreError> {
        let Some(receipt) = self.recover_profile_save_receipt_for_operation(profile, operation)?
        else {
            return Ok(None);
        };
        let binding = ProfileStartBinding::from_save(&receipt);
        self.check_profile_start_snapshot(&binding)?;
        Ok(Some(binding))
    }

    /// Recover the actual receipt for one recorded operation, without treating
    /// its revision as current or authorizing a Session. Store recovery verifies
    /// the exact operation and only completes an already-decided save.
    pub fn recover_profile_save_receipt_for_operation(
        &self,
        profile: &ProfileId,
        operation: &GrantId,
    ) -> Result<Option<ProfileSaveReceipt>, CoreError> {
        Ok(self.profiles.root.recover_profile_save_for_operation(
            profile,
            operation,
            &self.control,
        )?)
    }

    /// Prove that this exact review ended before use and has no save
    /// decision. Retrying the application Setup still requires a new review.
    pub fn profile_save_retry_proof(
        &self,
        profile: &ProfileId,
        operation: &GrantId,
        revision: &Digest,
        plan: &Digest,
        epoch: u64,
    ) -> Result<Option<tobkiri_store::ProfileSaveRetryProof>, CoreError> {
        Ok(self.profiles.root.profile_save_retry_proof(
            profile,
            operation,
            revision,
            plan,
            epoch,
            &self.control,
        )?)
    }

    /// Read the exact native outcome named by an uncertain save error. This
    /// never claims that the saved revision is still current or permits replay.
    pub fn profile_save_outcome(
        &self,
        profile: &ProfileId,
        operation: &tobkiri_gate::GrantId,
    ) -> Result<Option<tobkiri_store::ProfileSaveReceipt>, CoreError> {
        Ok(self
            .profiles
            .root
            .profile_save_outcome(profile, operation, &self.control)?)
    }

    /// Check the current start inputs for one settled save, without finishing
    /// a pending save or selecting a product activation.
    pub fn settled_profile_start(
        &self,
        profile: &ProfileId,
        operation: &tobkiri_gate::GrantId,
    ) -> Result<Option<ProfileStartBinding>, CoreError> {
        crate::runtime_owner::settled_profile_start(
            &self.profiles.root,
            &self.control,
            profile,
            operation,
        )
    }

    /// Load a Profile and its current revision digest.
    pub fn profile(&self, id: &ProfileId) -> Result<(Profile, Digest), CoreError> {
        self.profiles.load(id)
    }

    /// Enumerate sorted Profile directory identities within the existing
    /// 4096-entry recovery bound. This read-only inventory does not load or
    /// approve a revision, create a Session, select an active Profile or prove
    /// readiness. Call `profile` separately to inspect each current revision.
    pub fn profile_ids(&self) -> Result<Vec<ProfileId>, CoreError> {
        self.profiles
            .root
            .list_profiles_bounded(4096)
            .map_err(|error| match error {
                tobkiri_store::StoreError::Quota => {
                    CoreError::Invalid("Profile recovery registry is full".into())
                }
                error => error.into(),
            })
    }

    /// Create a fresh Profile from a structural definition, with no inherited
    /// authority or data even if the definition contains a previous identity.
    pub async fn create_profile(&self, bytes: &[u8], name: String) -> Result<ProfileId, CoreError> {
        let profile = Self::fresh_profile_definition(bytes, name)?;
        let id = profile.id.clone();
        self.save_profile(profile, None).await?;
        Ok(id)
    }

    /// Create a fresh identity through one bound native review and one save.
    /// The incoming definition never transfers its previous authority or data.
    /// A failed or uncertain save is not a successful creation or Session start.
    pub async fn create_profile_with_native_review(
        &self,
        bytes: &[u8],
        name: String,
    ) -> Result<ProfileId, CoreError> {
        self.create_profile_with_native_review_for_start(bytes, name)
            .await
            .map(|binding| binding.profile_id)
    }

    /// Create a fresh Profile through one native review and return the start
    /// binding for the revision committed by that review.
    pub async fn create_profile_with_native_review_for_start(
        &self,
        bytes: &[u8],
        name: String,
    ) -> Result<ProfileStartBinding, CoreError> {
        let receipt = self
            .create_profile_with_native_review_and_checkpoint(bytes, name, |_| Ok(()))
            .await?;
        Ok(ProfileStartBinding::from_save(&receipt))
    }

    /// Create a fresh Profile through one grouped native review and checkpoint
    /// its exact proposal before display. Success returns the actual Store
    /// receipt, not a reconstructed start binding.
    pub async fn create_profile_with_native_review_and_checkpoint<F>(
        &self,
        bytes: &[u8],
        name: String,
        checkpoint: F,
    ) -> Result<ProfileSaveReceipt, CoreError>
    where
        F: for<'checkpoint> FnOnce(
                &NativeProfileSaveCheckpoint<'checkpoint>,
            ) -> Result<(), CoreError>
            + Send,
    {
        let profile = Self::fresh_profile_definition(bytes, name)?;
        let precondition = self.profile_save_precondition(&profile.id)?;
        if precondition.head.is_some() || precondition.security_epoch != 0 {
            return Err(CoreError::Invalid(
                "fresh Profile target already exists".into(),
            ));
        }
        self.save_profile_with_native_review_and_checkpoint(profile, precondition, checkpoint)
            .await
    }

    /// Assign a fresh identity to a structural Definition before any review
    /// or disk write. Its ID can be recorded for Setup recovery. This only
    /// constructs data and does not copy authority or storage from the source.
    pub fn fresh_profile_definition(bytes: &[u8], name: String) -> Result<Profile, CoreError> {
        let id = ProfileId::new(format!("prof_{}", ulid::Ulid::new()))?;
        Ok(match tobkiri_profile::parse_profile(bytes) {
            Ok(mut profile) => {
                profile.id = id;
                profile.name = name;
                profile
            }
            Err(_) => published(bytes)?.to_profile(id, name),
        })
    }

    /// Add or update an independently verified artifact pin. Conflict checking
    /// happens before permissions or the current head can change.
    pub async fn add_pack(
        &self,
        id: &ProfileId,
        source: String,
        update: bool,
    ) -> Result<Digest, CoreError> {
        self.add_pack_with_limits(id, source, update, None).await
    }

    /// Add or update a pin with explicit limits for that Pack only. Omitting
    /// limits keeps the existing entry on update and defaults to deny on add.
    /// The normal Profile save verifies the candidate and obtains approval for
    /// additional effects before committing the new head and permission grants.
    pub async fn add_pack_with_limits(
        &self,
        id: &ProfileId,
        source: String,
        update: bool,
        limits: Option<PermissionSet>,
    ) -> Result<Digest, CoreError> {
        self.save_pack_edit(id, source, update, limits, &[]).await
    }

    /// Install a new Pack and include selected exact ports that it defines
    /// and provides in the Profile ceiling. The ceiling does not grant calls.
    pub async fn add_pack_with_provided_ports(
        &self,
        id: &ProfileId,
        source: String,
        limits: Option<PermissionSet>,
        allowed_ports: &[ShapeRef],
    ) -> Result<Digest, CoreError> {
        self.save_pack_edit(id, source, false, limits, allowed_ports)
            .await
    }

    async fn save_pack_edit(
        &self,
        id: &ProfileId,
        source: String,
        update: bool,
        limits: Option<PermissionSet>,
        allowed_ports: &[ShapeRef],
    ) -> Result<Digest, CoreError> {
        let (mut profile, head) = self.profile(id)?;
        let path = std::path::Path::new(source.strip_prefix("file:").unwrap_or(&source));
        let source_catalog = tobkiri_manifest::source::SourceCatalog::new(&self.control)?;
        let pack = if path.is_dir() {
            tobkiri_manifest::verify_directory_in_catalog(
                path,
                &profile.publishers,
                &source_catalog,
            )?
        } else {
            tobkiri_manifest::verify_tpk_file_in_catalog(
                path,
                &profile.publishers,
                &source_catalog,
            )?
        };
        let existing = profile
            .packs
            .iter()
            .position(|pin| pin.id == pack.manifest.id);
        if existing.is_some() != update {
            return Err(CoreError::Invalid(
                if update {
                    "Pack is not installed; use profile add"
                } else {
                    "Pack is already installed; use profile update"
                }
                .into(),
            ));
        }
        let pin = tobkiri_profile::PackPin {
            id: pack.manifest.id.clone(),
            version: pack.manifest.version.clone(),
            sha256: pack.hash.clone(),
            source,
        };
        for port in allowed_ports {
            if !pack.shapes.iter().any(|shape| {
                shape.reference == *port && shape.kind == tobkiri_manifest::ShapeKind::Port
            }) || !pack
                .manifest
                .ports
                .provides
                .iter()
                .any(|entry| entry.shape == port.name && entry.version == port.version)
            {
                return Err(CoreError::Invalid(format!(
                    "New Pack must define and provide the exact port {port}"
                )));
            }
            profile.ceiling.ports.insert(port.to_string());
        }
        if let Some(limits) = limits {
            if has_duplicate_permission_keys(&limits)
                || !limits.is_subset_of(&pack.manifest.permissions)
                || !limits.is_subset_of(&profile.ceiling)
            {
                return Err(CoreError::Invalid(
                    "Pack limits must narrow both the verified declaration and Profile ceiling"
                        .into(),
                ));
            }
            profile.pack_limits.insert(pin.id.clone(), limits);
        }
        if let Some(index) = existing {
            profile.packs[index] = pin;
        } else {
            profile.packs.push(pin);
        }
        self.save_profile(profile, Some(head)).await
    }

    /// Remove a pin only when the resulting required ports remain satisfied.
    pub async fn remove_pack(&self, id: &ProfileId, pack: &PackId) -> Result<Digest, CoreError> {
        let (mut profile, head) = self.profile(id)?;
        let before = profile.packs.len();
        profile.packs.retain(|pin| &pin.id != pack);
        if before == profile.packs.len() {
            return Err(CoreError::NotFound("Pack is not installed".into()));
        }
        profile.bindings.retain(|_, provider| provider != pack);
        for providers in profile.provider_bindings.values_mut() {
            providers.retain(|provider| provider != pack);
        }
        // The removed Pack's own narrowing entry must go with it; compilation
        // rejects limits that belong to no selected Pack.
        profile.pack_limits.remove(pack);
        // A ceiling may include views owned by the departing Pack. Existing
        // callers, bindings and required ports still go through compilation.
        profile.ceiling.ports.retain(|reference| {
            !ShapeRef::parse(reference).is_ok_and(|port| port.name.owner() == *pack)
        });
        self.save_profile(profile, Some(head)).await
    }

    /// Revisit the trusted approval surface for the current, validated Pack set.
    pub async fn approve_profile(&self, id: &ProfileId) -> Result<(), CoreError> {
        self.ensure_admission(id).await?;
        let (profile, profile_hash) = self.profile(id)?;
        let packs = self.load_profile_packs(&profile)?;
        let compiled = compile(&profile, &packs).map_err(CoreError::Conflicts)?;
        let (gate, _) = self.authority(&profile)?;
        register_policies(&gate, &profile, &packs)?;
        register_views(&gate, &compiled)?;
        let cx = self
            .user_context(&profile, &gate)?
            .with_revision(compiled.plan_digest.clone());
        for pack in &packs {
            gate.approve_pack_permissions(&cx, &pack.manifest.id, Some(&pack.hash), &pack.hash)
                .await?;
        }
        gate.approve_user_permissions(
            &cx,
            &profile_hash,
            &compiled.plan_digest,
            cx.security_epoch(),
            &profile
                .user_permissions
                .clone()
                .unwrap_or_default()
                .intersect(&profile.ceiling),
        )
        .await?;
        Ok(())
    }

    /// Set a per-Profile secret through the Core user API. Plaintext is absent
    /// from Profile revisions, exports, approval prompts and run journals.
    pub async fn set_secret(
        &self,
        id: &ProfileId,
        name: &str,
        bytes: &[u8],
    ) -> Result<(), CoreError> {
        self.ensure_admission(id).await?;
        self.profile(id)?;
        tobkiri_store::Vault::open_default(&self.profiles.root, id)?.set(name, bytes)?;
        Ok(())
    }

    /// Produce a bounded, structural conflict report for a proposed revision.
    pub fn check_profile(
        &self,
        profile: &Profile,
    ) -> Result<tobkiri_profile::ConflictReport, CoreError> {
        let packs = self.load_profile_packs(profile)?;
        let conflicts = compile(profile, &packs).err().unwrap_or_default();
        Ok(tobkiri_profile::ConflictReport {
            repair_pack_available: !conflicts.is_empty(),
            conflicts,
        })
    }
    /// Publish only the explicit structural Profile fields.
    pub fn export_profile(&self, id: &ProfileId) -> Result<Vec<u8>, CoreError> {
        self.profiles.export(id)
    }
    /// Import with a fresh identity and fresh authority. The chosen ceiling must
    /// be a subset of the published ceiling before any approval can occur.
    /// Explicit Pack limits are bounded by the chosen ceiling after validating
    /// the original published Profile.
    pub async fn import_profile(
        &self,
        bytes: &[u8],
        name: String,
        narrowing: Option<PermissionSet>,
    ) -> Result<ProfileId, CoreError> {
        let document = published(bytes)?;
        let id = ProfileId::new(format!("prof_{}", ulid::Ulid::new()))?;
        let mut profile = document.to_profile(id.clone(), name);
        if let Some(ceiling) = narrowing.filter(|ceiling| ceiling != &profile.ceiling) {
            if !ceiling.is_subset_of(&profile.ceiling) {
                return Err(CoreError::Invalid(
                    "import cannot widen the published permission ceiling".into(),
                ));
            }
            // Intersection uses the first matching root or secret name, while
            // the subset check accepts any match. Require unambiguous ceilings.
            if [&profile.ceiling, &ceiling]
                .into_iter()
                .any(has_duplicate_permission_keys)
            {
                return Err(CoreError::Invalid(
                    "import narrowing requires unique filesystem roots and secret names in both ceilings"
                        .into(),
                ));
            }
            {
                // Validate the original policy operands and release their source
                // catalog before the ordinary save checks the narrowed candidate.
                let packs = self.load_profile_packs(&profile)?;
                compile(&profile, &packs).map_err(CoreError::Conflicts)?;
            }
            for limits in profile.pack_limits.values_mut() {
                if !limits.is_subset_of(&ceiling) {
                    // Keep the Gate's first-match lookup of original Pack limits.
                    *limits = ceiling.intersect(limits);
                }
            }
            profile.ceiling = ceiling;
        }
        self.save_profile(profile, None).await?;
        Ok(id)
    }

    /// Capture the native start conditions for a specific saved Profile head.
    /// Pack pins are verified and the plan is resolved without starting guests
    /// or installing permissions. A trusted activation retains these expected
    /// values and uses `start_bound` to reject later replacement.
    pub fn profile_start_binding(
        &self,
        id: &ProfileId,
        expected_head: &Digest,
    ) -> Result<ProfileStartBinding, CoreError> {
        let (head, security_epoch) = self.profiles.root.profile_head_snapshot(id)?;
        if &head != expected_head {
            return Err(start_binding_changed());
        }
        let profile = self.profiles.load_revision(id, &head)?;
        let packs = self.load_profile_packs(&profile)?;
        let compiled = compile(&profile, &packs).map_err(CoreError::Conflicts)?;
        let binding = ProfileStartBinding {
            profile_id: id.clone(),
            head,
            plan_digest: compiled.plan_digest,
            security_epoch,
        };
        self.check_profile_start_snapshot(&binding)?;
        Ok(binding)
    }

    /// Recheck the durable head and epoch before a Host publishes a Session
    /// that Core has started with this binding.
    pub fn check_profile_start_snapshot(
        &self,
        binding: &ProfileStartBinding,
    ) -> Result<(), CoreError> {
        let (head, epoch) = self
            .profiles
            .root
            .profile_head_snapshot(&binding.profile_id)?;
        if head != binding.head || epoch != binding.security_epoch {
            return Err(start_binding_changed());
        }
        Ok(())
    }

    /// Instantiate all verified components, freeze bindings and start a Session.
    pub async fn start(&self, id: &ProfileId) -> Result<Session, CoreError> {
        self.start_profile(id, None, None).await
    }

    /// Start through the ordinary Gate using only the expected Core Profile
    /// revision, compiled plan and security epoch. A stale binding is a conflict.
    pub async fn start_bound(&self, binding: &ProfileStartBinding) -> Result<Session, CoreError> {
        self.start_profile(&binding.profile_id, Some(binding), None)
            .await
    }

    /// Start the exact bound Profile for a desktop presentation. Success
    /// requires Core to register the Profile's verified startup UI with the
    /// trusted native Host supplied for this Session. The Session uses that
    /// same Host for IO and Gate prompts. Core keeps its original Setup Host,
    /// Store and accounting. Only in-process application composition calls
    /// this method and supplies the Host.
    pub async fn start_bound_for_presentation(
        &self,
        binding: &ProfileStartBinding,
        host: Arc<dyn HostIo>,
    ) -> Result<Session, CoreError> {
        self.start_profile(&binding.profile_id, Some(binding), Some(host))
            .await
    }

    async fn start_profile(
        &self,
        id: &ProfileId,
        binding: Option<&ProfileStartBinding>,
        presentation_host: Option<Arc<dyn HostIo>>,
    ) -> Result<Session, CoreError> {
        let require_startup_ui = presentation_host.is_some();
        let host = presentation_host.unwrap_or_else(|| self.host.clone());
        self.ensure_admission(id).await?;
        let (head, epoch) = self.profiles.root.profile_head_snapshot(id)?;
        if let Some(binding) = binding
            && (head != binding.head || epoch != binding.security_epoch)
        {
            return Err(start_binding_changed());
        }
        let profile = self.profiles.load_revision(id, &head)?;
        if require_startup_ui && profile.startup.ui.is_none() {
            return Err(CoreError::Invalid(
                "the saved Profile has no startup UI".into(),
            ));
        }
        let packs = self.load_profile_packs(&profile)?;
        let compiled = compile(&profile, &packs).map_err(CoreError::Conflicts)?;
        if let Some(binding) = binding {
            if compiled.plan_digest != binding.plan_digest {
                return Err(start_binding_changed());
            }
            self.check_profile_start_snapshot(binding)?;
        }
        let (gate, audit) = self.authority_for_host(id, host.clone())?;
        register_policies(&gate, &profile, &packs)?;
        register_views(&gate, &compiled)?;
        register_port_bindings(&gate, &compiled, &packs)?;
        gate.register_user_policy_for_revision(
            &profile.id,
            &head,
            &compiled.plan_digest,
            epoch,
            profile.user_permissions.clone().unwrap_or_default(),
            profile.ceiling.clone(),
        )?;
        let cx = self
            .user_context(&profile, &gate)?
            .with_security_epoch(epoch)
            .with_revision(compiled.plan_digest.clone());
        let effective_limits = packs
            .iter()
            .map(|pack| {
                let pack_cx = cx.try_child(Principal::Pack {
                    pack: pack.manifest.id.clone(),
                    hash: pack.hash.clone(),
                })?;
                Ok((
                    (pack.manifest.id.clone(), pack.hash.clone()),
                    gate.effective_permissions(&pack_cx)?.wasm,
                ))
            })
            .collect::<Result<BTreeMap<_, _>, CoreError>>()?;
        gate.register_revision(&profile.id, &compiled.plan_digest, effective_limits.clone())?;
        // Flow endpoints are a separate immutable catalog from physical port
        // bindings. Register only after the revision's verified owner budgets
        // and exact operation views exist, and keep the handle alive while
        // NativeInput ingress policies are derived from it.
        let _flow_endpoint_registration =
            crate::execution_frames::register_flow_endpoints(&compiled, &gate)?;
        let native_ingress = crate::inputs::register_inputs(&gate, &compiled, &packs, &cx)?;
        let startup_ui = profile
            .startup
            .ui
            .as_ref()
            .map(|id| {
                let pack = packs
                    .iter()
                    .find(|pack| &pack.manifest.id == id)
                    .ok_or_else(|| CoreError::NotFound("startup UI Pack is missing".into()))?;
                let ui = pack.manifest.ui.as_ref().ok_or_else(|| {
                    CoreError::Invalid("startup UI Pack does not declare a UI".into())
                })?;
                Ok::<_, CoreError>((
                    pack.manifest.id.clone(),
                    pack.hash.clone(),
                    ui.ports_used.clone(),
                ))
            })
            .transpose()?;
        let materials: Vec<_> = packs
            .iter()
            .filter_map(|pack| {
                pack.manifest.ui.as_ref().map(|ui| {
                    (
                        pack.manifest.id.clone(),
                        pack.hash.clone(),
                        crate::session::UiMaterial {
                            entry: ui.entry.clone(),
                            files: pack.files.clone(),
                        },
                    )
                })
            })
            .collect();
        // One canonical compiled-profile Arc backs both the Core factory and
        // FlowEngine. The two layers borrow exact Flow keys; neither clones
        // Flow ASTs into an independently owned catalog.
        let compiled = Arc::new(compiled);
        let pack_host = Arc::new(
            tobkiri_wasm::PackHost::new(
                gate.clone(),
                self.capacity.clone(),
                host.clone(),
                self.profiles.root.clone(),
                compiled.bindings.clone(),
                compiled.views.clone(),
                packs,
                effective_limits,
                &cx,
            )
            .await
            .map_err(|error| CoreError::Runtime(error.to_string()))?,
        );
        if let Some(filesystem) = &self.filesystem {
            pack_host
                .set_filesystem_access(
                    filesystem
                        .for_gate(gate.clone())
                        .map_err(|error| CoreError::Runtime(error.to_string()))?,
                )
                .map_err(|error| CoreError::Runtime(error.to_string()))?;
        }
        let invoker: Arc<dyn tobkiri_flow::PortInvoker> = pack_host.clone();
        let execution_factory = crate::execution_frames::ExecutionFactory::new_with_context(
            compiled.clone(),
            gate.clone(),
            invoker.clone(),
            &cx,
        )
        .await?;
        let provider_bridge =
            crate::session::provider_entry::CoreProviderEntryBridge::allocate_shared(
                execution_factory.provider_authority(),
                cx.control(),
            )?;
        pack_host
            .set_provider_entry_bridge(provider_bridge.clone())
            .map_err(|error| CoreError::Runtime(error.to_string()))?;
        let session = Session::new_with_ingress(
            crate::session::SessionServices {
                compiled,
                gate,
                invoker: invoker.clone(),
                journal: Arc::new(AuditRunJournal(audit)),
                host,
            },
            epoch,
            head.clone(),
            cx.cancel().clone(),
            native_ingress,
            execution_factory,
            provider_bridge,
        );
        session.ensure_started().await?;
        if let Some(binding) = binding
            && let Err(original) = self.check_profile_start_snapshot(binding)
        {
            return Err(close_failed_start(&session, original).await);
        }
        let attached = (|| {
            pack_host.set_flow_runner(session.weak_runner())?;
            for (pack, hash, material) in materials {
                session.install_ui_material(pack, hash, material)?;
            }
            if let Some((pack, hash, ports)) = startup_ui {
                let request = tobkiri_gate::UiEmbed {
                    profile: profile.id.clone(),
                    pack: pack.clone(),
                    hash: hash.clone(),
                    slot: "startup".into(),
                };
                match session.host.embed_ui(request) {
                    Ok(host_session) => {
                        let token = tobkiri_canon::ids::UiSessionId::new(format!(
                            "ui_{}",
                            ulid::Ulid::new()
                        ))?;
                        session.register_ui(
                            token,
                            host_session,
                            pack,
                            hash,
                            ports.into_iter().collect(),
                        )?;
                    }
                    Err(error) if require_startup_ui => {
                        return Err(CoreError::Runtime(format!(
                            "startup UI attachment failed: {error}"
                        )));
                    }
                    Err(_) => session.host.terminal_write(
                        "Tobkiri: this host cannot embed the selected UI; input Packs are running.\n",
                    ),
                }
            }
            Ok(())
        })();
        if let Err(original) = attached {
            return Err(close_failed_start(&session, original).await);
        }
        if require_startup_ui
            && let Some(binding) = binding
            && let Err(original) = self.check_profile_start_snapshot(binding)
        {
            return Err(close_failed_start(&session, original).await);
        }
        Ok(session)
    }
}

async fn close_failed_start(session: &Session, original: CoreError) -> CoreError {
    match session.close().await {
        Ok(()) => original,
        Err(cleanup) => CoreError::Cleanup {
            original: Box::new(original),
            cleanup: Box::new(cleanup),
        },
    }
}

/// Freeze the exact verified provider endpoints before PackHost initialization
/// or any guest entry. This installs topology only; Gate derives rights from
/// the independently registered declarations and approvals.
fn register_port_bindings(
    gate: &GateEngine,
    compiled: &CompiledProfile,
    packs: &[VerifiedPack],
) -> Result<(), CoreError> {
    let mut bindings = PortBindings::new();
    for (requested, providers) in &compiled.bindings {
        let targets = bindings.entry(requested.clone()).or_default();
        for provider in providers {
            let pack = packs
                .iter()
                .find(|pack| &pack.manifest.id == provider)
                .ok_or_else(|| {
                    CoreError::Invalid("compiled port provider is not verified".into())
                })?;
            let provided = pack
                .manifest
                .ports
                .provides
                .iter()
                .filter(|port| {
                    port.shape == requested.name
                        && port.version.major == requested.version.major
                        && port.version.minor >= requested.version.minor
                })
                .max_by_key(|port| port.version.minor)
                .ok_or_else(|| {
                    CoreError::Invalid("compiled provider has no compatible frozen view".into())
                })?;
            targets.insert(FrozenPortTarget {
                pack: pack.manifest.id.clone(),
                hash: pack.hash.clone(),
                provided: ShapeRef::new(provided.shape.clone(), provided.version),
            });
        }
    }
    gate.register_port_bindings(&compiled.profile.id, &compiled.plan_digest, bindings)?;
    Ok(())
}

pub(crate) fn register_policies(
    gate: &GateEngine,
    profile: &Profile,
    packs: &[tobkiri_manifest::VerifiedPack],
) -> Result<(), CoreError> {
    for pack in packs {
        // Each original policy is independent. Bindings and port declarations
        // describe compatibility; neither can manufacture effect authority.
        gate.register_pack(
            &profile.id,
            &pack.manifest.id,
            &pack.hash,
            PackPolicy {
                declaration: pack.manifest.permissions.clone(),
                ceiling: profile.ceiling.clone(),
                pack_limits: profile
                    .pack_limits
                    .get(&pack.manifest.id)
                    .cloned()
                    .unwrap_or_default(),
            },
        )?;
    }
    // Explicit revision-bound User policy is registered separately after its
    // committed document is known. A ceiling-only default carries no authority.
    Ok(())
}

fn register_views(
    gate: &GateEngine,
    compiled: &tobkiri_profile::CompiledProfile,
) -> Result<(), CoreError> {
    gate.register_operation_views(
        &compiled.profile.id,
        &compiled.plan_digest,
        compiled
            .views
            .iter()
            .map(|(reference, view)| (reference.clone(), view.functions.keys().cloned().collect()))
            .collect(),
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "core_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "filesystem_registry_tests.rs"]
mod filesystem_registry_tests;

#[cfg(all(test, unix))]
#[path = "filesystem_guest_tests.rs"]
mod filesystem_guest_tests;

#[cfg(test)]
#[path = "audit_guest_tests.rs"]
mod audit_guest_tests;

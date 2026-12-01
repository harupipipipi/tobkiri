//! Persistent correspondence between the original Setup and its exact Core save.
use super::*;
use crate::BootstrapActivationCandidate;
use tobkiri_canon::{AllocationBudget, AllocationError, CoreRef, CoreValue, ids::ProfileId};
use tobkiri_gate::GrantId;
use tobkiri_store::{ProfileSaveReceipt, ProfileSaveRetryProof};

const PATH: &str = "bootstrap-core-pair.json";
const SCHEMA: &str = "io.tobkiri.setup-core-pair.v1";
const SUCCESSOR_SCHEMA: &str = "io.tobkiri.setup-core-pair.v2";
const ENTRY_FIELDS: [&str; 3] = ["candidate", "core", "core_saved"];
const MAX_RECORD: usize = 16 * 1024;
const CORE_FIELDS: [&str; 5] = [
    "profile_id",
    "operation",
    "revision",
    "plan_digest",
    "security_epoch",
];

/// Exact target described by Core's live native Profile review. These facts
/// identify the expected save and carry no approval or execution authority.
pub struct CoreSetupSave {
    pub profile_id: ProfileId,
    pub operation: GrantId,
    pub revision: Digest,
    pub plan_digest: Digest,
    pub security_epoch: u64,
}

impl CoreSetupSave {
    /// Convert the typed expected target to the exact signed-pair DATA shape.
    pub(crate) fn data(&self, budget: &Arc<dyn AllocationBudget>) -> Result<CoreValue> {
        encode_core_save(self, budget)
    }
}

/// Authenticated pairing data and its retained native allocation.
pub struct ObservedSetupCoreSave(Funded<CoreSetupSave>);

impl ObservedSetupCoreSave {
    /// Exact Core target to verify on the same native RuntimeOwner.
    pub fn target(&self) -> &CoreSetupSave {
        &self.0
    }
}

/// What an authenticated Setup pair says about this worker's candidate after
/// consulting the Core Store for the exact recorded operation.
pub enum SetupCoreReconciliation {
    /// There is no recorded Core review for the requested Setup step.
    Absent,
    /// The recorded operation has no proven commit. Keep its record in place.
    AwaitingDecision,
    /// Core furnished the exact Store receipt and the correspondence is saved.
    Saved(ProfileSaveReceipt),
}

/// Owner of the bounded IO and cleanup evidence for Setup correspondence.
/// Each call borrows the selected native root and takes the original
/// publication lock only for synchronous persistence.
pub struct OriginalSetupCorePair(PublicationRead);

impl OriginalSetupCorePair {
    /// Admit record IO on the Launcher's original native invocation.
    pub fn new(
        invocation: &NativeSetupInvocation,
    ) -> std::result::Result<Self, OriginalAuthorityAdmission> {
        PublicationRead::new(invocation).map(Self)
    }

    /// Record the exact review before Core can commit. The caller retains the
    /// actual live grouped review and answers it only after this call succeeds.
    pub fn stage<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        candidate: &BootstrapActivationCandidate,
        core: &CoreSetupSave,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<()> {
        let candidate = publication_begin::activation_candidate(candidate, budget)?;
        self.with_scope(owner, cancellation, |op, scope| {
            stage(op, scope, &candidate, core, budget)
        })
    }

    /// Stage the exact candidate retained from the completed Setup review
    /// worker. The bytes are descriptive data and must stay with the trusted
    /// Launcher; the record does not answer Core's live approval request.
    pub fn stage_review_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        core: &CoreSetupSave,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<()> {
        let candidate = publication_begin::parse_activation_candidate(worker_candidate, budget)?;
        self.with_scope(owner, cancellation, |op, scope| {
            stage(op, scope, &candidate, core, budget)
        })
    }

    /// Observe the current paired target before proposing a registered update.
    /// The Core caller still has to prove that its saved target is current.
    pub fn registered_predecessor<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<ObservedSetupCoreSave> {
        self.with_existing(owner, cancellation, None, |op, scope| {
            let record = read(op, scope, budget)?.ok_or_else(invalid)?;
            verify_registered_predecessor(op, scope, &record.active, budget)?;
            let capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
            Ok(Some(ObservedSetupCoreSave(Funded {
                value: decode_core_save(&record.active)?,
                _capacity: capacity,
            })))
        })?
        .ok_or_else(invalid)
    }

    /// Checkpoint a successor while the previous paired Setup is still active.
    /// An unsettled successor can only be replaced with its Core retry proof.
    #[expect(
        clippy::too_many_arguments,
        reason = "Bind both Core targets to the same Setup checkpoint"
    )]
    pub fn stage_registered_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        predecessor: &CoreSetupSave,
        core: &CoreSetupSave,
        abandoned: Option<&ProfileSaveRetryProof>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<()> {
        let candidate = publication_begin::parse_activation_candidate(worker_candidate, budget)?;
        if let Some(proof) = abandoned {
            self.check_retry_root(proof)?;
        }
        self.with_existing(owner, cancellation, false, |op, scope| {
            stage_registered(op, scope, candidate, predecessor, core, abandoned, budget)?;
            Ok(true)
        })?
        .then_some(())
        .ok_or_else(invalid)
    }

    /// Ask this Setup's Core about the exact persisted review. The caller can
    /// use a matching proof to checkpoint a new review, including after the
    /// original worker and its in-memory checkpoint are gone.
    pub fn review_retry_proof<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        lookup: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveRetryProof>>,
    ) -> Result<Option<ProfileSaveRetryProof>> {
        self.candidate_retry_proof(owner, cancellation, worker_candidate, budget, false, lookup)
    }

    /// Request proof that the registered successor stopped before use.
    pub fn registered_retry_proof<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        lookup: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveRetryProof>>,
    ) -> Result<Option<ProfileSaveRetryProof>> {
        self.candidate_retry_proof(owner, cancellation, worker_candidate, budget, true, lookup)
    }

    fn candidate_retry_proof<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        registered: bool,
        lookup: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveRetryProof>>,
    ) -> Result<Option<ProfileSaveRetryProof>> {
        let candidate = publication_begin::parse_activation_candidate(worker_candidate, budget)?;
        self.with_existing(owner, cancellation, None, |op, scope| {
            let Some(record) = read(op, scope, budget)? else {
                return Ok(None);
            };
            let Some(entry) = retry_entry(op, scope, &record, &candidate, registered, budget)?
            else {
                return Ok(None);
            };
            let _old_capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
            let previous = decode_core_save(entry)?;
            let Some(proof) = lookup(&previous)? else {
                return Ok(None);
            };
            self.check_retry_root(&proof)?;
            check_retry_proof(&previous, &proof)?;
            Ok(Some(proof))
        })
    }

    /// Stage a new live review for the same Setup candidate after Core has
    /// proved that the previous operation ended before use. The replacement
    /// is atomic and needs its own grouped approval before it can commit.
    pub fn retry_review_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        core: &CoreSetupSave,
        abandoned: &ProfileSaveRetryProof,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<()> {
        let candidate = publication_begin::parse_activation_candidate(worker_candidate, budget)?;
        self.check_retry_root(abandoned)?;
        self.with_existing(owner, cancellation, false, |op, scope| {
            let existing =
                read_retry_candidate(op, scope, &candidate, budget)?.ok_or_else(invalid)?;
            let _old_capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
            let previous = decode_core_save(&existing.active)?;
            check_retry_proof(&previous, abandoned)?;
            if core.operation == previous.operation {
                return Err(value("Setup retry must use a new Core review"));
            }
            let core = encode_core_save(core, budget)?;
            write(
                op,
                scope,
                StoredSetupCorePair::single(existing.active.candidate, core, false),
                false,
                budget,
            )?;
            Ok(true)
        })?
        .then_some(())
        .ok_or_else(invalid)
    }

    fn check_retry_root(&self, proof: &ProfileSaveRetryProof) -> Result<()> {
        let domain = self
            .0
            .invocation
            .allocation_domain()
            .map_err(|_| OriginalAuthorityError::unavailable())?;
        if proof.allocation_domain() != &domain {
            return Err(value("Setup abandonment belongs to a different Core root"));
        }
        Ok(())
    }

    /// Advance the recorded review using the exact issued Core Store receipt.
    pub fn record_commit<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        receipt: &ProfileSaveReceipt,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<()> {
        self.with_scope(owner, cancellation, |op, scope| {
            record_commit(op, scope, receipt, budget)
        })
    }

    /// Reopen the exact pair after an interrupted delivery. The trusted caller
    /// consults its own Core for that operation and returns only an actual
    /// current Store receipt. An absent decision does not authorize retrying
    /// the operation or discarding the record.
    pub fn reconcile_review_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        recover: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveReceipt>>,
    ) -> Result<SetupCoreReconciliation> {
        self.reconcile_candidate(
            owner,
            cancellation,
            worker_candidate,
            budget,
            false,
            recover,
        )
    }

    /// Reconcile a pending successor with the exact receipt in the same Core.
    pub fn reconcile_registered_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        recover: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveReceipt>>,
    ) -> Result<SetupCoreReconciliation> {
        self.reconcile_candidate(owner, cancellation, worker_candidate, budget, true, recover)
    }

    fn reconcile_candidate<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        worker_candidate: &[u8],
        budget: &Arc<dyn AllocationBudget>,
        registered: bool,
        recover: impl FnOnce(&CoreSetupSave) -> Result<Option<ProfileSaveReceipt>>,
    ) -> Result<SetupCoreReconciliation> {
        let candidate = publication_begin::parse_activation_candidate(worker_candidate, budget)?;
        self.with_existing(
            owner,
            cancellation,
            SetupCoreReconciliation::Absent,
            |op, scope| {
                let Some(record) = read(op, scope, budget)? else {
                    return Ok(SetupCoreReconciliation::Absent);
                };
                let Some(entry) = record.review_entry(registered)? else {
                    return Ok(SetupCoreReconciliation::Absent);
                };
                if !entry
                    .candidate
                    .eq_guest(&candidate, budget)
                    .map_err(capacity)?
                {
                    return Err(value("Setup Core review belongs to a different activation"));
                }
                let _target_capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
                let expected = decode_core_save(entry)?;
                let Some(receipt) = recover(&expected)? else {
                    // A previously recorded commit must still be confirmed by
                    // Core. Loss of its receipt is an error, not a new review.
                    return if entry.core_saved {
                        Err(value("Recorded Setup Core save is unavailable"))
                    } else {
                        Ok(SetupCoreReconciliation::AwaitingDecision)
                    };
                };
                mark_committed(op, scope, record, &receipt, budget)?;
                Ok(SetupCoreReconciliation::Saved(receipt))
            },
        )
    }

    /// Read the authenticated record for reconciliation, including an attempt
    /// whose Core decision or original activation has yet to be observed.
    pub fn read<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<StoredSetupCorePair>> {
        self.with_existing(owner, cancellation, None, |op, scope| {
            read(op, scope, budget)
        })
    }

    fn with_existing<S: crate::BootstrapReviewOwner, T>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        absent: T,
        action: impl FnOnce(&Operation<'_, S>, &RecoveryScope) -> Result<T>,
    ) -> Result<T> {
        if !self.0.receipt().verified() {
            return Err(invalid());
        }
        let op =
            PublicationRead::operation(&self.0.invocation, &self.0.cleanup, owner, cancellation)?;
        owner.with_original_review_user_data(|root| {
            with_existing_scope(&op, root, absent, |scope| action(&op, scope))
        })?
    }

    /// Observe closure of all descriptors used by completed record operations.
    pub fn close_receipt(&self) -> OriginalAuthorityCloseReceipt {
        self.0.receipt()
    }

    /// Retain original custody when any native close remains uncertain.
    pub fn uncertain_cleanup(&self) -> Option<OriginalAuthorityCleanup> {
        self.0.uncertain_cleanup()
    }

    fn with_scope<S: crate::BootstrapReviewOwner, T>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        action: impl FnOnce(&Operation<'_, S>, &RecoveryScope) -> Result<T>,
    ) -> Result<T> {
        if !self.0.receipt().verified() {
            return Err(invalid());
        }
        let op =
            PublicationRead::operation(&self.0.invocation, &self.0.cleanup, owner, cancellation)?;
        owner.with_original_review_user_data(|root| {
            let _path = op.reserve(
                OriginalAuthorityStage::Path,
                root.as_os_str().len().saturating_add(64),
            )?;
            let mut scope = RecoveryScope::acquire(&op, &root.join("profiles"))?;
            let result = action(&op, &scope);
            let result = result.and_then(|value| scope.validate(&op).map(|()| value));
            finish_scope(result, scope.guard.close())
        })?
    }
}

/// Authenticated pairing metadata. The actual Core and legacy outcomes still
/// require current observations at Session start.
pub struct StoredSetupCorePair {
    active: SetupCorePairEntry,
    successor: Option<SetupCorePairEntry>,
}

struct SetupCorePairEntry {
    candidate: CoreValue,
    core: CoreValue,
    core_saved: bool,
}

impl StoredSetupCorePair {
    fn single(candidate: CoreValue, core: CoreValue, core_saved: bool) -> Self {
        Self {
            active: SetupCorePairEntry {
                candidate,
                core,
                core_saved,
            },
            successor: None,
        }
    }

    fn review_entry(&self, registered: bool) -> Result<Option<&SetupCorePairEntry>> {
        if registered {
            Ok(self.successor.as_ref())
        } else if self.successor.is_none() {
            Ok(Some(&self.active))
        } else {
            Err(value("Setup Core successor is already staged"))
        }
    }

    /// Original activation identity with all seven publication fields.
    pub fn candidate(&self) -> &CoreValue {
        &self.active.candidate
    }

    /// The Core target, including the exact operation to look up in Core.
    pub fn core(&self) -> &CoreValue {
        &self.active.core
    }

    /// Whether the matching Core save receipt has been observed and recorded.
    pub fn core_saved(&self) -> bool {
        self.active.core_saved
    }
}

fn invalid() -> OriginalAuthorityError {
    value("Setup Core pairing record is invalid")
}

fn capacity(_: AllocationError) -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(OriginalAuthorityStage::Source)
}

fn field(value: &CoreValue, name: &str) -> Result<CoreValue> {
    value.get_key(name).ok_or_else(invalid)
}

fn has_fields(value: &CoreValue, fields: &[&str]) -> bool {
    matches!(value.inspect(), CoreRef::Obj(entries) if entries.len() == fields.len())
        && fields.iter().all(|name| value.get_key(name).is_some())
}

fn candidate_valid(candidate: &CoreValue) -> Result<()> {
    publication_begin::validate_activation_candidate(candidate).map_err(|_| invalid())
}

fn core_valid(core: &CoreValue) -> Result<()> {
    if !has_fields(core, &CORE_FIELDS)
        || field(core, "profile_id")?
            .as_str()
            .is_none_or(|value| ProfileId::parse(value).is_err())
        || !field(core, "operation")?
            .as_str()
            .is_some_and(GrantId::is_canonical)
        || field(core, "security_epoch")?
            .as_i64()
            .is_none_or(|epoch| epoch < 1)
    {
        return Err(invalid());
    }
    for name in ["revision", "plan_digest"] {
        if field(core, name)?
            .as_str()
            .is_none_or(|value| Digest::parse(value).is_err())
        {
            return Err(invalid());
        }
    }
    Ok(())
}

// Presence can prevent legacy fallback but never authenticates a record.
// The successful path still reads and verifies it under the publication lock.
pub(super) fn is_present<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    root: &Path,
) -> Result<bool> {
    with_existing_scope(op, root, false, |scope| scope.directory.exists(op, PATH))
}

fn decode_core_save(record: &SetupCorePairEntry) -> Result<CoreSetupSave> {
    let core = &record.core;
    let parse = |name| field(core, name);
    let profile = parse("profile_id")?;
    let operation = parse("operation")?;
    let revision = parse("revision")?;
    let plan = parse("plan_digest")?;
    let epoch = parse("security_epoch")?;
    fn text(value: &CoreValue) -> Result<&str> {
        value.as_str().ok_or_else(invalid)
    }
    Ok(CoreSetupSave {
        profile_id: ProfileId::parse(text(&profile)?).map_err(|_| invalid())?,
        operation: GrantId::parse(text(&operation)?).map_err(|_| invalid())?,
        revision: Digest::parse(text(&revision)?).map_err(|_| invalid())?,
        plan_digest: Digest::parse(text(&plan)?).map_err(|_| invalid())?,
        security_epoch: epoch
            .as_i64()
            .and_then(|epoch| u64::try_from(epoch).ok())
            .ok_or_else(invalid)?,
    })
}

/// Select the saved Core target for the authenticated legacy activation.
/// A missing record preserves the pre-pairing route. Once present, an
/// unfinished or different pairing cannot admit an ordinary Launch.
pub(super) fn for_active<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    root: &Path,
    active: &CoreValue,
    before: &active_profile::LoadedPointer,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<ObservedSetupCoreSave>> {
    with_existing_scope(op, root, None, |scope| {
        let Some(record) = read(op, scope, budget)? else {
            return Ok(None);
        };
        let entry = ready_entry(&record, active, budget)?;
        let after =
            active_profile::load_existing_verified(op, root, budget)?.ok_or_else(invalid)?;
        if !before
            .pointer
            .matches(&before.doc, &after.pointer, &after.doc)
        {
            return Err(value(
                "Profile activation changed during Setup pair inspection",
            ));
        }
        let capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
        let target = decode_core_save(entry)?;
        Ok(Some(ObservedSetupCoreSave(Funded {
            value: target,
            _capacity: capacity,
        })))
    })
}

fn with_existing_scope<S: OriginalAuthorityOwner, T>(
    op: &Operation<'_, S>,
    root: &Path,
    absent: T,
    inspect: impl FnOnce(&RecoveryScope) -> Result<T>,
) -> Result<T> {
    let _path = op.reserve(
        OriginalAuthorityStage::Path,
        root.as_os_str().len().saturating_add(64),
    )?;
    let profiles = root.join("profiles");
    match fs::symlink_metadata(&profiles) {
        Ok(_) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(absent),
        Err(error) => return Err(raw_io(error, Some("profiles"))),
    }
    let directory = Directory::capture_existing_private(op, &profiles)?;
    if !directory.exists(op, LOCK)? {
        let pair_exists = directory.exists(op, PATH)?;
        // A first writer creates the lock before it stages the pair.
        // If that happened during inspection, use the same writer fence.
        if !directory.exists(op, LOCK)? {
            return if pair_exists {
                Err(invalid())
            } else {
                Ok(absent)
            };
        }
    }
    let guard = PublicationLock::acquire_existing(op, &directory, LockName::Publication)?;
    let mut scope = RecoveryScope { directory, guard };
    let result = (|| {
        scope.validate(op)?;
        let result = inspect(&scope)?;
        scope.validate(op)?;
        Ok(result)
    })();
    finish_scope(result, scope.guard.close())
}

fn read<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<StoredSetupCorePair>> {
    scope.validate(op)?;
    let directory = &scope.directory;
    if !directory.exists(op, PATH)? {
        return Ok(None);
    }
    let bytes = directory.read_bounded(op, PATH, MAX_RECORD)?;
    let mut doc = json::decode_strict(&bytes, op)?;
    if !exact(&doc, doc.root, &["payload", "hmac"]) {
        return Err(invalid());
    }
    let payload = subscript(&doc, doc.root, "payload")?;
    let hmac = subscript(&doc, doc.root, "hmac")?;
    let schema = subscript(&doc, payload, "schema")?;
    let successor = doc.string_is(schema, SUCCESSOR_SCHEMA);
    let fields: &[&str] = if successor {
        &["schema", "candidate", "core", "core_saved", "successor"]
    } else {
        &["schema", "candidate", "core", "core_saved"]
    };
    if !matches!(doc.node(hmac), Node::String(_))
        || (!successor && !doc.string_is(schema, SCHEMA))
        || !exact(&doc, payload, fields)
        || (!successor && bytes.len() > 8 * 1024)
    {
        return Err(invalid());
    }
    let key = directory.publication_key_path(op)?;
    let bytes = authenticate_publication_payload(op, &mut doc, payload, hmac, &key)?;
    let value = CoreValue::parse_guest(&bytes, budget).map_err(capacity)?;
    let active = read_entry(&value)?;
    let successor = if successor {
        let pending = field(&value, "successor")?;
        if !has_fields(&pending, &ENTRY_FIELDS) {
            return Err(invalid());
        }
        let pending = read_entry(&pending)?;
        validate_successor(&active, &pending, budget)?;
        Some(pending)
    } else {
        None
    };
    Ok(Some(StoredSetupCorePair { active, successor }))
}

fn read_entry(value: &CoreValue) -> Result<SetupCorePairEntry> {
    let candidate = field(value, "candidate")?;
    let core = field(value, "core")?;
    let core_saved = field(value, "core_saved")?.as_bool().ok_or_else(invalid)?;
    candidate_valid(&candidate)?;
    core_valid(&core)?;
    Ok(SetupCorePairEntry {
        candidate,
        core,
        core_saved,
    })
}

fn read_retry_candidate<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    candidate: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<StoredSetupCorePair>> {
    let Some(record) = read(op, scope, budget)? else {
        return Ok(None);
    };
    retry_entry(op, scope, &record, candidate, false, budget)?;
    Ok(Some(record))
}

fn retry_entry<'a, S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    record: &'a StoredSetupCorePair,
    candidate: &CoreValue,
    registered: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<&'a SetupCorePairEntry>> {
    let Some(entry) = record.review_entry(registered)? else {
        return Ok(None);
    };
    if entry.core_saved
        || !entry
            .candidate
            .eq_guest(candidate, budget)
            .map_err(capacity)?
        || scope.directory.exists(op, JOURNAL)?
    {
        return Err(value("Setup Core review cannot be replaced"));
    }
    Ok(Some(entry))
}

fn verify_registered_predecessor<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    active: &SetupCorePairEntry,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let root = scope.directory.profiles_user_data().ok_or_else(invalid)?;
    let current = active_profile::load_existing_verified(op, root, budget)?.ok_or_else(invalid)?;
    if !active.core_saved || !current.matches_activation(&active.candidate) {
        return Err(value(
            "Setup Core predecessor differs from the active activation",
        ));
    }
    Ok(())
}

fn validate_successor(
    active: &SetupCorePairEntry,
    successor: &SetupCorePairEntry,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    if !active.core_saved
        || field(&active.candidate, "profile_id")?.as_str()
            != field(&successor.candidate, "profile_id")?.as_str()
        || active
            .candidate
            .eq_guest(&successor.candidate, budget)
            .map_err(capacity)?
        || field(&active.core, "profile_id")?.as_str()
            != field(&successor.core, "profile_id")?.as_str()
        || field(&active.core, "operation")?.as_str()
            == field(&successor.core, "operation")?.as_str()
        || field(&active.core, "security_epoch")?
            .as_i64()
            .and_then(|epoch| epoch.checked_add(1))
            != field(&successor.core, "security_epoch")?.as_i64()
    {
        return Err(value("Setup successor does not follow the saved pair"));
    }
    Ok(())
}

fn stage_registered<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    candidate: CoreValue,
    predecessor: &CoreSetupSave,
    core: &CoreSetupSave,
    abandoned: Option<&ProfileSaveRetryProof>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let mut record = read(op, scope, budget)?.ok_or_else(invalid)?;
    verify_registered_predecessor(op, scope, &record.active, budget)?;
    let predecessor = encode_core_save(predecessor, budget)?;
    if !record
        .active
        .core
        .eq_guest(&predecessor, budget)
        .map_err(capacity)?
        || scope.directory.exists(op, JOURNAL)?
    {
        return Err(value("Setup Core predecessor changed before checkpoint"));
    }
    let core = encode_core_save(core, budget)?;
    match (record.successor.as_ref(), abandoned) {
        (None, None) => {}
        (Some(prior), None)
            if !prior.core_saved
                && prior
                    .candidate
                    .eq_guest(&candidate, budget)
                    .map_err(capacity)?
                && prior.core.eq_guest(&core, budget).map_err(capacity)? =>
        {
            return Ok(());
        }
        (Some(prior), Some(abandoned)) => {
            retry_entry(op, scope, &record, &candidate, true, budget)?;
            let _old_capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
            check_retry_proof(&decode_core_save(prior)?, abandoned)?;
            if field(&prior.core, "operation")?.as_str() == field(&core, "operation")?.as_str() {
                return Err(value("Setup retry must use a new Core review"));
            }
        }
        _ => return Err(value("Setup successor still has an unsettled review")),
    }
    let successor = SetupCorePairEntry {
        candidate,
        core,
        core_saved: false,
    };
    validate_successor(&record.active, &successor, budget)?;
    record.successor = Some(successor);
    write(op, scope, record, false, budget)
}

fn check_retry_proof(previous: &CoreSetupSave, proof: &ProfileSaveRetryProof) -> Result<()> {
    if proof.profile() != &previous.profile_id
        || proof.operation() != &previous.operation
        || proof.revision() != &previous.revision
        || proof.plan() != &previous.plan_digest
        || proof.epoch() != previous.security_epoch
    {
        return Err(value("Setup abandonment differs from the recorded review"));
    }
    Ok(())
}

fn write<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    record: StoredSetupCorePair,
    create: bool,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let encode_entry = |entry: SetupCorePairEntry| {
        [
            Ok(("candidate", entry.candidate)),
            Ok(("core", entry.core)),
            CoreValue::bool(entry.core_saved, budget).map(|saved| ("core_saved", saved)),
        ]
    };
    let [candidate, core, saved] = encode_entry(record.active);
    let (payload, maximum) = if let Some(successor) = record.successor {
        let schema = CoreValue::string(SUCCESSOR_SCHEMA, budget).map(|value| ("schema", value));
        let successor = CoreValue::object_shared(encode_entry(successor).into_iter(), budget)
            .map(|value| ("successor", value));
        (
            CoreValue::object_shared(
                [schema, candidate, core, saved, successor].into_iter(),
                budget,
            ),
            MAX_RECORD,
        )
    } else {
        let schema = CoreValue::string(SCHEMA, budget).map(|value| ("schema", value));
        (
            CoreValue::object_shared([schema, candidate, core, saved].into_iter(), budget),
            8 * 1024,
        )
    };
    let payload = payload.map_err(capacity)?;
    let key = publication_begin::synced_publication_key(op, &scope.directory)?;
    let bytes = publication_begin::encode(op, payload, &key, budget)?;
    if bytes.len() > maximum {
        return Err(invalid());
    }
    scope.validate(op)?;
    scope
        .directory
        .write_setup_core_pair(op, bytes.as_bytes(), create)
}

fn stage<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    candidate: &CoreValue,
    expected: &CoreSetupSave,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    candidate_valid(candidate)?;
    let core = encode_core_save(expected, budget)?;
    if let Some(existing) = read(op, scope, budget)? {
        return if existing.successor.is_none()
            && existing
                .active
                .candidate
                .eq_guest(candidate, budget)
                .map_err(capacity)?
            && existing
                .active
                .core
                .eq_guest(&core, budget)
                .map_err(capacity)?
        {
            Ok(())
        } else {
            Err(value("Setup already has a different Core review"))
        };
    }
    if scope.directory.exists(op, JOURNAL)? {
        return Err(value("Setup publication already has an unfinished intent"));
    }
    write(
        op,
        scope,
        StoredSetupCorePair::single(candidate.share(), core, false),
        true,
        budget,
    )
}

fn encode_core_save(
    expected: &CoreSetupSave,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    let epoch = i64::try_from(expected.security_epoch).map_err(|_| invalid())?;
    let core = CoreValue::object_shared(
        [
            (
                "profile_id",
                CoreValue::string(expected.profile_id.as_str(), budget).map_err(capacity)?,
            ),
            (
                "operation",
                CoreValue::string(expected.operation.as_str(), budget).map_err(capacity)?,
            ),
            (
                "revision",
                CoreValue::string(expected.revision.as_str(), budget).map_err(capacity)?,
            ),
            (
                "plan_digest",
                CoreValue::string(expected.plan_digest.as_str(), budget).map_err(capacity)?,
            ),
            (
                "security_epoch",
                CoreValue::int(epoch, budget).map_err(capacity)?,
            ),
        ]
        .into_iter()
        .map(Ok),
        budget,
    )
    .map_err(capacity)?;
    core_valid(&core)?;
    Ok(core)
}

fn record_commit<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    receipt: &ProfileSaveReceipt,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let record = read(op, scope, budget)?.ok_or_else(invalid)?;
    mark_committed(op, scope, record, receipt, budget)
}

fn mark_committed<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    mut record: StoredSetupCorePair,
    receipt: &ProfileSaveReceipt,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let entry = record.successor.as_mut().unwrap_or(&mut record.active);
    for (name, expected) in [
        ("profile_id", receipt.profile().as_str()),
        ("operation", receipt.operation().as_str()),
        ("revision", receipt.revision().as_str()),
        ("plan_digest", receipt.plan().as_str()),
    ] {
        if field(&entry.core, name)?.as_str() != Some(expected) {
            return Err(value("Setup Core receipt differs from the recorded review"));
        }
    }
    if field(&entry.core, "security_epoch")?
        .as_i64()
        .and_then(|epoch| u64::try_from(epoch).ok())
        != Some(receipt.epoch())
    {
        return Err(value("Setup Core receipt differs from the recorded review"));
    }
    if entry.core_saved {
        return Ok(());
    }
    entry.core_saved = true;
    write(op, scope, record, false, budget)
}

/// Fence publication whenever a native Setup review has recorded a Core pair.
pub(super) fn require_ready<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    candidate: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    if let Some(record) = read(op, scope, budget)? {
        // A registered successor must supply its exact Core target from the
        // verified paired review. It cannot use the unpaired writer.
        if record.successor.is_some() {
            return Err(value("Setup successor requires its exact Core target"));
        }
        ready_entry(&record, candidate, budget)?;
    }
    Ok(())
}

/// Require the authenticated, completed pair to match both exact targets.
pub(super) fn require_exact_ready<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    candidate: &CoreValue,
    expected_core: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    core_valid(expected_core)?;
    let record = read(op, scope, budget)?
        .ok_or_else(|| value("Setup Core save pairing record is missing"))?;
    require_record_matches(&record, candidate, Some(expected_core), budget)
}

/// Keep the same fence across interruption and recovery of the legacy intent.
pub(super) fn require_intent_ready<S: crate::BootstrapReviewOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    intent: &Intent,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    if let Some(record) = read(op, scope, budget)? {
        let candidate = intent.candidate_data(op, budget)?;
        verify_recovery_target(op, &record, &candidate, budget)?;
    }
    Ok(())
}

/// Require a completed pair before a strict v4 review can recover an intent.
pub(super) fn require_intent_ready_strict<S: crate::BootstrapReviewOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    intent: &Intent,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<bool> {
    let candidate = intent.candidate_data(op, budget)?;
    let record = read(op, scope, budget)?
        .ok_or_else(|| value("Setup Core save pairing record is missing"))?;
    verify_recovery_target(op, &record, &candidate, budget)?;
    Ok(record.successor.is_some())
}

fn verify_recovery_target<S: crate::BootstrapReviewOwner>(
    op: &Operation<'_, S>,
    record: &StoredSetupCorePair,
    candidate: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let entry = ready_for_publication(record, candidate, budget)?;
    if record.successor.is_some() {
        let _capacity = op.reserve(OriginalAuthorityStage::Source, 1024)?;
        op.check(OriginalAuthorityStage::Source)?;
        op.owner.verify_setup_core_save(&decode_core_save(entry)?)?;
        op.check(OriginalAuthorityStage::Source)?;
    }
    Ok(())
}

/// Require the in-lock intent and stored pair to agree with a fresh Core target.
pub(super) fn require_intent_ready_for_core<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    intent: &Intent,
    expected_core: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    core_valid(expected_core)?;
    let candidate = intent.candidate_data(op, budget)?;
    let record = read(op, scope, budget)?
        .ok_or_else(|| value("Setup Core save pairing record is missing"))?;
    require_record_matches(&record, &candidate, Some(expected_core), budget)
}

/// Finish a registered successor only after the caller has published and
/// verified its matching workspace snapshot under this same publication lock.
pub(super) fn promote_published_successor<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    scope: &RecoveryScope,
    intent: &Intent,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let Some(record) = read(op, scope, budget)? else {
        return Ok(());
    };
    let Some(successor) = record.successor else {
        return Ok(());
    };
    let candidate = intent.candidate_data(op, budget)?;
    if !successor.core_saved
        || !successor
            .candidate
            .eq_guest(&candidate, budget)
            .map_err(capacity)?
    {
        return Err(value(
            "Published activation differs from the Setup Core successor",
        ));
    }
    // The durable Host pointer must already name the successor. Until this
    // point the previous pair remains available to check the old pointer.
    verify_registered_predecessor(op, scope, &successor, budget)?;
    write(
        op,
        scope,
        StoredSetupCorePair {
            active: successor,
            successor: None,
        },
        false,
        budget,
    )
}

fn require_record_matches(
    record: &StoredSetupCorePair,
    candidate: &CoreValue,
    expected_core: Option<&CoreValue>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let entry = ready_for_publication(record, candidate, budget)?;
    if let Some(expected_core) = expected_core {
        if !entry
            .core
            .eq_guest(expected_core, budget)
            .map_err(capacity)?
        {
            return Err(value("Setup Core save differs from the expected target"));
        }
    }
    Ok(())
}

fn ready_for_publication<'a>(
    record: &'a StoredSetupCorePair,
    candidate: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<&'a SetupCorePairEntry> {
    let entry = record.successor.as_ref().unwrap_or(&record.active);
    candidate_valid(candidate)?;
    if entry.core_saved
        && entry
            .candidate
            .eq_guest(candidate, budget)
            .map_err(capacity)?
    {
        return Ok(entry);
    }
    Err(value(
        "Setup publication does not match the saved Core target",
    ))
}

fn ready_entry<'a>(
    record: &'a StoredSetupCorePair,
    candidate: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<&'a SetupCorePairEntry> {
    candidate_valid(candidate)?;
    for entry in [&record.active].into_iter().chain(record.successor.iter()) {
        if entry.core_saved
            && entry
                .candidate
                .eq_guest(candidate, budget)
                .map_err(capacity)?
        {
            return Ok(entry);
        }
    }
    Err(value(
        "Setup Core save is unconfirmed or belongs to a different activation",
    ))
}

#[cfg(test)]
#[path = "original_setup_core_pair_tests.rs"]
mod tests;

//! Original recovery and fresh Setup candidate callers on the same Pack Store.
//! Recovery and confirmed capture retain their respective publication guards.
use super::catalog::ResolverCatalog;
use super::*;
use crate::app_bootstrap_identity::{BootstrapIdentityInput, validate_bootstrap_identity};
use crate::bootstrap_review::{Review, original_failure};
use crate::original_authority::{CandidateSelection, PublicationPrefix};
use crate::unicode15_1::UnicodeWork as _;
use crate::{BootstrapReviewFailure, BootstrapReviewReachpoint, NativeErrorGraph, NativeErrorKind};
use tobkiri_canon::{AllocationError, AllocationKind, AllocationRequest};

struct Meter<'a>(&'a Arc<dyn AllocationBudget>);
impl crate::unicode15_1::UnicodeWork for Meter<'_> {
    type Error = AllocationError;
    fn charge_work(&mut self, work: u64) -> std::result::Result<(), Self::Error> {
        // Same Store's original 2B native work account, cancellation and
        // absolute deadline (including preparation). No local/reset meter.
        self.0.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes: 0,
            elements: 0,
            depth: 0,
            work,
        })
    }
}

pub(super) struct Scratch {
    points: Vec<u32>,
    normalized: Vec<u32>,
    _capacity: NativeSetupReservation,
}
impl Scratch {
    fn new<S: BootstrapInputOwner>(
        pack: &ReviewPackBorrow<'_, S>,
        value: &BootstrapIdentityValue,
    ) -> Result<Self> {
        let len = value
            .string_length()
            .filter(|length| *length <= 128)
            .unwrap_or(0);
        let scratch = crate::unicode15_1::nfc_scratch_len(len)
            .context("bootstrap identity scratch overflow")?;
        let bytes = len
            .checked_add(scratch)
            .and_then(|v| v.checked_mul(std::mem::size_of::<u32>()))
            .and_then(|v| v.checked_add(1024))
            .context("bootstrap identity scratch overflow")?;
        let capacity = pack
            .work
            .get()
            .invocation
            .reserve(CapacityKind::VfsBuffer, u64::try_from(bytes)?)?;
        let mut points = Vec::new();
        points.try_reserve_exact(len)?;
        if points.capacity() != len {
            bail!("bootstrap identity input capacity differs");
        }
        if len != 0 {
            let observed = value
                .codepoints()
                .context("raw identity codepoints missing")?;
            let observed = observed
                .array()
                .context("raw identity codepoints invalid")?;
            if observed.len() != len {
                bail!("raw identity codepoint count differs");
            }
            for index in 0..len {
                let point = observed
                    .get(index)
                    .and_then(|v| v.as_i64())
                    .context("raw identity codepoint missing")?;
                points.push(u32::try_from(point)?);
            }
        }
        let mut normalized = Vec::new();
        normalized.try_reserve_exact(scratch)?;
        if normalized.capacity() != scratch {
            bail!("bootstrap identity scratch capacity differs");
        }
        normalized.resize(scratch, 0);
        Ok(Self {
            points,
            normalized,
            _capacity: capacity,
        })
    }

    pub(super) fn ascii_identity<'a>(&self, ascii: &'a mut [u8; 128]) -> Result<&'a str> {
        for (out, point) in ascii.iter_mut().zip(&self.points) {
            *out = u8::try_from(*point)?;
        }
        Ok(std::str::from_utf8(&ascii[..self.points.len()])?)
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReviewCaller {
    Recovery,
    RecoveryTemplate,
    #[cfg(unix)]
    ConfirmedSourcePrecheck,
    Candidate,
    Resolver,
    Publication,
    PublicationTemplate,
}

impl ReviewCaller {
    pub(super) fn check<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
        self,
        review: &Review,
        pack: &ReviewPackBorrow<'_, S>,
    ) -> std::result::Result<(), crate::OriginalAuthorityError> {
        match self {
            Self::Recovery | Self::RecoveryTemplate => review.read.check_continuation_thread(),
            #[cfg(unix)]
            Self::ConfirmedSourcePrecheck => review
                .read
                .check_before_confirmed(&pack.work.get().source, pack.cancellation),
            Self::Candidate => review
                .read
                .check_candidate_root(&pack.work.get().source, pack.cancellation),
            Self::Resolver => review
                .read
                .check_resolver_root(&pack.work.get().source, pack.cancellation),
            Self::Publication | Self::PublicationTemplate => {
                let owner = &pack.work.get().source;
                review.read.check_candidate_root(owner, pack.cancellation)?;
                review.read.verify_confirmed(owner, pack.cancellation)
            }
        }
    }

    pub(super) fn getter(self, review: &mut Review) -> &mut Option<BootstrapIdentityOutcome> {
        match self {
            Self::Recovery | Self::Candidate => &mut review.actual.getter,
            Self::RecoveryTemplate => &mut review.actual.recovery_template_getter,
            #[cfg(unix)]
            Self::ConfirmedSourcePrecheck => &mut review.actual.confirmed_source_getter,
            Self::Resolver => &mut review.actual.resolver_getter,
            Self::Publication | Self::PublicationTemplate => {
                &mut review.actual.publication_template_getter
            }
        }
    }

    pub(super) fn is_recovery(self) -> bool {
        matches!(self, Self::Recovery | Self::RecoveryTemplate)
    }
}

pub(super) enum SetupReview {
    Listing(CoreValue),
    RecoveredPublication,
    RecoveredRegisteredListing { source_additions: bool },
}

#[cfg(unix)]
async fn confirmed_source_update<'a, S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    ascii: &'a mut [u8; 128],
) -> Result<std::result::Result<&'a str, BootstrapReviewFailure>> {
    let owner = &pack.work.get().source;
    if let Err(error) =
        review
            .read
            .check_confirmed_source_handover(owner, pack.cancellation, pack.input_budget)
    {
        return Ok(Err(original_failure(error)));
    }
    let caller = ReviewCaller::ConfirmedSourcePrecheck;
    let identity = match validated_identity(review, pack, caller).await? {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    let profile_id = identity.ascii_identity(ascii)?;
    drop(identity);
    match review.read.confirmed_source_pointer_is_file(
        &pack.work.get().source,
        pack.cancellation,
        profile_id,
    ) {
        Ok(true) => Ok(Ok(profile_id)),
        Ok(false) => Ok(Err(denied(
            review,
            pack,
            caller,
            "source update requires an active Profile",
            BootstrapDeniedRaise::Plain,
        )
        .await?)),
        Err(error) => Ok(Err(original_failure(error))),
    }
}

pub(super) async fn run<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    confirmation: Option<CoreValue>,
    expected_candidate: Option<&CoreValue>,
    expected_core: Option<&CoreValue>,
    require_paired_recovery: bool,
) -> Result<std::result::Result<SetupReview, BootstrapReviewFailure>> {
    if expected_core.is_some() && expected_candidate.is_none() {
        bail!("Setup Core target is missing its publication candidate");
    }
    if review.attempted {
        return Ok(Err(BootstrapReviewFailure::Admission(
            crate::OriginalAuthorityAdmission::AlreadyAttempted,
        )));
    }
    review.attempted = true;
    if let Some(confirmation) = confirmation {
        #[cfg(unix)]
        let mut ascii = [0_u8; 128];
        let source_update_profile = if review.include_source_additions {
            #[cfg(unix)]
            match confirmed_source_update(review, pack, &mut ascii).await? {
                Ok(profile_id) => Some(profile_id),
                Err(error) => return Ok(Err(error)),
            }
            #[cfg(not(unix))]
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveCandidateAuthorityNotBound,
            )));
        } else {
            None
        };
        match review.read.begin_confirmed(
            &pack.work.get().source,
            pack.cancellation,
            confirmation,
            pack.input_budget,
        ) {
            Err(error) => return Ok(Err(original_failure(error))),
            Ok(PublicationPrefix::NoIntent) => {}
            Ok(PublicationPrefix::BootstrapProfileIdNotBound) => {
                if let Some(candidate) = expected_candidate
                    && let Err(error) = review.read.verify_held_recovery_candidate(
                        &pack.work.get().source,
                        pack.cancellation,
                        candidate,
                        expected_core,
                        pack.input_budget,
                    )
                {
                    return Ok(Err(original_failure(error)));
                }
                match nonstale(review, pack).await? {
                    Err(error) => return Ok(Err(error)),
                    Ok(catalog::RecoveryCompletion::NoActivation) => {}
                    Ok(catalog::RecoveryCompletion::Published) => {
                        return Ok(Ok(SetupReview::RecoveredPublication));
                    }
                }
            }
            Ok(_) => bail!("confirmed publication entered an unexpected recovery state"),
        }
        return Ok(fresh_candidate(review, pack, true, source_update_profile)
            .await?
            .map(SetupReview::Listing));
    }
    for discard in [true, false] {
        let recovery = if require_paired_recovery {
            review.read.enter_recovery_metered_with_paired_intent(
                &pack.work.get().source,
                pack.cancellation,
                discard,
                pack.input_budget,
            )
        } else {
            review.read.enter_recovery_metered(
                &pack.work.get().source,
                pack.cancellation,
                discard,
                pack.input_budget,
            )
        };
        match recovery {
            Err(error) => return Ok(Err(original_failure(error))),
            Ok(
                PublicationPrefix::NoJournal
                | PublicationPrefix::NoIntent
                | PublicationPrefix::RecoveredNone,
            ) => {}
            Ok(PublicationPrefix::BootstrapProfileIdNotBound) => {
                #[cfg(unix)]
                let source_additions = review.read.pending_registered_successor();
                match nonstale(review, pack).await? {
                    Err(error) => return Ok(Err(error)),
                    #[cfg(unix)]
                    Ok(catalog::RecoveryCompletion::Published)
                        if require_paired_recovery
                            && pack.work.get().source.existing_setup_capture().is_some() =>
                    {
                        return Ok(Ok(SetupReview::RecoveredRegisteredListing {
                            source_additions,
                        }));
                    }
                    Ok(_) => {}
                }
                #[cfg(test)]
                if review.recovery_only {
                    return Ok(Err(BootstrapReviewFailure::NotBound(
                        BootstrapReviewReachpoint::RecoveryCompleted,
                    )));
                }
            }
        }
    }
    Ok(fresh_candidate(review, pack, false, None)
        .await?
        .map(SetupReview::Listing))
}

async fn nonstale<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
) -> super::catalog::RecoveryOutcome {
    let caller = ReviewCaller::Recovery;
    let identity = match validated_identity(review, pack, caller).await? {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    match review.read.candidate_matches_identity(&identity.points) {
        Err(error) => return Ok(Err(original_failure(error))),
        Ok(false) => {
            return Ok(Err(denied(
                review,
                pack,
                caller,
                "Profile publication identity changed",
                BootstrapDeniedRaise::Plain,
            )
            .await?));
        }
        Ok(true) => {}
    }
    // App policy has already proved this very sequence is canonical ASCII.
    let mut ascii = [0_u8; 128];
    let profile_id = identity.ascii_identity(&mut ascii)?;
    if let Err(error) =
        review
            .read
            .construct_workspace(&pack.work.get().source, pack.cancellation, profile_id)
    {
        return Ok(Err(original_failure(error)));
    }
    pack.require_same_runtime()?;
    if review.identity_prefix {
        return Ok(Err(BootstrapReviewFailure::NotBound(
            BootstrapReviewReachpoint::HostProfileCatalogNotBound,
        )));
    }
    super::catalog::run_recovery(review, pack).await
}

async fn fresh_candidate<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    confirmed: bool,
    source_update_profile: Option<&str>,
) -> super::listing::Outcome {
    #[cfg(not(unix))]
    let _ = confirmed;
    // The original candidate enters the exact Host user-data scope before
    // evaluating the root, the actual App loader, then the bootstrap getter.
    if let Err(error) = review
        .read
        .acquire_candidate_root(&pack.work.get().source, pack.cancellation)
    {
        return Ok(Err(original_failure(error)));
    }
    let caller = ReviewCaller::Candidate;
    if let Err(error) = super::catalog::load(review, pack, caller).await? {
        return Ok(Err(error));
    }
    let identity = match validated_identity(review, pack, caller).await? {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    let mut ascii = [0_u8; 128];
    let profile_id = identity.ascii_identity(&mut ascii)?;
    if source_update_profile.is_some_and(|expected| expected != profile_id) {
        bail!("source-update Profile identity changed after the precheck");
    }
    #[cfg(unix)]
    let existing = match pack.work.get().source.existing_setup_capture() {
        Some((selected, state))
            if selected == profile_id
                && review.active == state.presents_active(review.include_source_additions) =>
        {
            Some(state)
        }
        None if !review.active => None,
        _ => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveSetupListingCaptureNotBound,
            )));
        }
    };
    #[cfg(unix)]
    let require_registered = existing.is_some();
    #[cfg(not(unix))]
    let require_registered = review.active;
    let selection = review.read.candidate_selection(
        &pack.work.get().source,
        pack.cancellation,
        profile_id,
        review.include_source_additions,
        pack.input_budget,
    );
    drop(identity);
    Ok(Err(match selection {
        Ok(CandidateSelection::BundledCatalog) if require_registered => {
            BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveSetupListingCaptureNotBound,
            )
        }
        Ok(CandidateSelection::BundledCatalog) => {
            return resolve_candidate(review, pack, &ResolverCatalog::Bundled).await;
        }
        #[cfg(unix)]
        Ok(CandidateSelection::ActiveAuthority) if !confirmed || existing.is_some() => {
            pack.require_same_runtime()?;
            return review_registered_candidate(review, pack, existing).await;
        }
        Ok(CandidateSelection::ActiveAuthority) => BootstrapReviewFailure::NotBound(
            BootstrapReviewReachpoint::ActiveCandidateAuthorityNotBound,
        ),
        Ok(CandidateSelection::Denied(message)) => {
            denied(review, pack, caller, message, BootstrapDeniedRaise::Plain).await?
        }
        Err(error) => original_failure(error),
    }))
}

#[cfg(unix)]
async fn review_registered_candidate<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    existing: Option<crate::ExistingSetupState>,
) -> super::listing::Outcome {
    use crate::original_authority::{
        RegisteredCatalogSelection, RegisteredDefinitionCandidate, RegisteredPackRoots,
        RegisteredSnapshotReached, RegisteredSourceUpdate,
    };
    let work = (*pack.work).clone();
    let work = work.get();
    let reached = review
        .read
        .review_registered_activation(
            &work.source,
            pack.cancellation,
            pack.input_budget,
            &work.catalog,
            work.profile_schemas,
            existing,
        )
        .await;
    let records = match reached {
        Ok(RegisteredSnapshotReached::CatalogPolicy(records)) => records,
        Ok(RegisteredSnapshotReached::SnapshotSchemas) => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveCandidateSnapshotSchemasNotBound,
            )));
        }
        Ok(RegisteredSnapshotReached::LegacySuccessor) => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveCandidateLegacySuccessorNotBound,
            )));
        }
        Ok(RegisteredSnapshotReached::SetupCaptureMismatch) => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveSetupListingCaptureNotBound,
            )));
        }
        Err(error) => return Ok(Err(original_failure(error))),
    };
    if let Some(diagnostic) = records.reconfirmation_diagnostic {
        review.denial_diagnostic = Some(CoreBuffer::copy_from(
            diagnostic.as_bytes(),
            pack.input_budget,
        )?);
    }
    let binding_renewal_required = match review.read.review_registered_catalog(
        &work.source,
        pack.cancellation,
        pack.input_budget,
        &work.catalog,
        &records,
    ) {
        Ok(RegisteredCatalogSelection::Bundled {
            binding_renewal_required,
        }) => binding_renewal_required,
        Ok(RegisteredCatalogSelection::AdmittedClosure) => {
            if let Err(error) =
                extend_candidate_packs(review, pack, &records, RegisteredPackRoots::Active).await?
            {
                return Ok(Err(error));
            }
            match review.read.review_registered_binding_renewal(
                &work.source,
                pack.cancellation,
                &work.catalog,
                &records,
            ) {
                Ok(renewal) => renewal,
                Err(error) => return Ok(Err(original_failure(error))),
            }
        }
        Err(error) => return Ok(Err(original_failure(error))),
    };
    let candidate = match review.read.review_registered_definition_candidate(
        &work.source,
        pack.cancellation,
        pack.input_budget,
        &work.catalog,
        &records,
        RegisteredSourceUpdate {
            binding_renewal_required,
            include_source_additions: review.include_source_additions,
        },
    ) {
        Ok(RegisteredDefinitionCandidate::Profile(candidate)) => candidate,
        Ok(RegisteredDefinitionCandidate::PackPinPredecessor) => {
            if let Err(error) =
                extend_candidate_packs(review, pack, &records, RegisteredPackRoots::Declared)
                    .await?
            {
                return Ok(Err(error));
            }
            match review.read.review_registered_pin_predecessor(
                &work.source,
                pack.cancellation,
                pack.input_budget,
                &work.catalog,
                &records,
            ) {
                Ok(candidate) => candidate,
                Err(error) => return Ok(Err(original_failure(error))),
            }
        }
        Ok(RegisteredDefinitionCandidate::SourceAdditionsConflict(error)) => {
            let cause = NativeErrorGraph::from_source_additions_conflict(
                &error.message,
                pack.input_budget,
            )?;
            return Ok(Err(denied(
                review,
                pack,
                ReviewCaller::Candidate,
                "source update conflicts with the registered Profile",
                BootstrapDeniedRaise::ExplicitFrom(cause),
            )
            .await?));
        }
        Ok(RegisteredDefinitionCandidate::SourceAdditionsReconfirmation) => {
            return Ok(Err(denied(
                review,
                pack,
                ReviewCaller::Candidate,
                "source update requires reconfirmation",
                BootstrapDeniedRaise::Plain,
            )
            .await?));
        }
        Err(error) => return Ok(Err(original_failure(error))),
    };
    let optional = match review.read.review_registered_optional_roots(
        &work.source,
        pack.cancellation,
        pack.input_budget,
        &work.catalog,
        &records.active_profile,
        &candidate,
    ) {
        Ok(optional) => optional,
        Err(error) => return Ok(Err(original_failure(error))),
    };
    let roots = optional
        .array()
        .context("verified optional Setup Pack IDs must be an array")?;
    let admitted_roots = if roots.is_empty() {
        optional
    } else {
        let admitted = if existing.is_some() {
            match review
                .read
                .review_registered_optional_approvals(
                    &work.source,
                    pack.cancellation,
                    pack.input_budget,
                    &work.catalog,
                    roots,
                )
                .await
            {
                Ok(admitted) => admitted,
                Err(error) => return Ok(Err(original_failure(error))),
            }
        } else {
            None
        };
        let Some(admitted) = admitted else {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ActiveCandidateOptionalReceiptsNotBound,
            )));
        };
        admitted
    };
    review.actual.registered_candidate = Some((candidate, admitted_roots));
    let catalog = match super::catalog::replace_registered_profile(review, pack).await? {
        Ok(catalog) => ResolverCatalog::Registered(catalog),
        Err(error) => return Ok(Err(error)),
    };
    if let Err(error) = review.read.select_registered_resolver_catalog() {
        return Ok(Err(original_failure(error)));
    }
    resolve_candidate(review, pack, &catalog).await
}

#[cfg(unix)]
async fn extend_candidate_packs<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    records: &crate::original_authority::RegisteredCatalogPolicy,
    roots: crate::original_authority::RegisteredPackRoots,
) -> Result<std::result::Result<(), BootstrapReviewFailure>> {
    use crate::original_authority::RegisteredPackClosure;
    let work = pack.work.get();
    let rows = match review.read.read_registered_pack_closure(
        &work.source,
        pack.cancellation,
        pack.input_budget,
        &work.catalog,
        records,
        roots,
    ) {
        Ok(RegisteredPackClosure::Rows(rows)) => rows,
        Ok(RegisteredPackClosure::BundledSource) => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::ClosureBundledPackRootNotBound,
            )));
        }
        Ok(RegisteredPackClosure::HostExtension) => {
            return Ok(Err(BootstrapReviewFailure::NotBound(
                BootstrapReviewReachpoint::AdmittedHostExtensionProjectionNotBound,
            )));
        }
        Err(error) => return Ok(Err(original_failure(error))),
    };
    super::catalog::extend_registered_packs(review, pack, rows).await
}

async fn resolve_candidate<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    catalog: &ResolverCatalog,
) -> super::listing::Outcome {
    let mut ascii = [0_u8; 128];
    let profile_id = match resolve_source_profile(review, pack, catalog, &mut ascii).await? {
        Ok(profile_id) => profile_id,
        Err(error) => return Ok(Err(error)),
    };
    super::resolver_edges::bind_edges(review, pack, catalog, profile_id).await
}

async fn resolve_source_profile<'id, S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    catalog: &ResolverCatalog,
    ascii: &'id mut [u8; 128],
) -> Result<std::result::Result<&'id str, BootstrapReviewFailure>> {
    let source = &pack.work.get().source;
    if let Err(error) = review.read.acquire_resolver_root(source, pack.cancellation) {
        return Ok(Err(original_failure(error)));
    }
    let bundle_lock = match super::catalog::resolver_lock_digest(review, pack).await? {
        Ok(digest) => digest,
        Err(error) => return Ok(Err(error)),
    };
    let caller = ReviewCaller::Resolver;
    let snapshot = review.read.resolver_authority_snapshot(
        &pack.work.get().source,
        pack.cancellation,
        bundle_lock,
    );
    match snapshot {
        Ok(Some(snapshot)) => review.actual.resolver_authority = Some(snapshot),
        Ok(None) => {
            return Ok(Err(denied(
                review,
                pack,
                caller,
                crate::original_authority::AUTHORITY_PATH_DENIAL,
                BootstrapDeniedRaise::Plain,
            )
            .await?));
        }
        Err(error) => return Ok(Err(original_failure(error))),
    }
    let identity = match validated_identity(review, pack, caller).await? {
        Ok(identity) => identity,
        Err(error) => return Ok(Err(error)),
    };
    let profile_id = identity.ascii_identity(ascii)?;
    drop(identity);
    // The live lookup consumes the second getter's exact reference.
    Ok(
        super::catalog::resolver_source_profile(review, pack, catalog)
            .await?
            .map(|()| profile_id),
    )
}

pub(super) async fn validated_identity<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    caller: ReviewCaller,
) -> Result<std::result::Result<Scratch, BootstrapReviewFailure>> {
    if let Err(error) = caller.check(review, pack) {
        return Ok(Err(original_failure(error)));
    }
    // Store the actual outputs OUTSIDE this child future immediately, before
    // any fallible validation/processing or another await.
    *caller.getter(review) = Some(pack.observe_bootstrap_profile_id().await?);
    if let Err(error) = caller.check(review, pack) {
        return Ok(Err(original_failure(error)));
    }
    let getter = caller.getter(review);
    match getter.as_ref().expect("actual raw getter") {
        BootstrapIdentityOutcome::Refused(_) => {
            let Some(BootstrapIdentityOutcome::Refused(error)) = getter.take() else {
                unreachable!()
            };
            return Ok(Err(BootstrapReviewFailure::ObservationRefused(error)));
        }
        BootstrapIdentityOutcome::GetterRaised(_) => {
            let outcome = getter.take().expect("actual getter failure");
            return Ok(Err(super::catalog::handle_call_failure(
                review, pack, caller, outcome, false,
            )
            .await?));
        }
        BootstrapIdentityOutcome::Returned(_) => {}
    }
    let BootstrapIdentityOutcome::Returned(value) = getter.as_ref().expect("actual raw getter")
    else {
        unreachable!()
    };
    let mut scratch = Scratch::new(pack, value)?;
    let input = if value.builtin_kind() == BootstrapBuiltinKind::Str {
        BootstrapIdentityInput::String {
            length: value.string_length().context("raw string length missing")?,
            codepoints: &scratch.points,
        }
    } else {
        BootstrapIdentityInput::NonString
    };
    let mut meter = Meter(pack.input_budget);
    let validated = validate_bootstrap_identity(
        input,
        &mut scratch.normalized,
        pack.input_budget,
        &mut meter,
    )
    .map_err(|error| anyhow::anyhow!("bootstrap identity processing refused: {error:?}"))?;
    let identity = match validated {
        Err(error) => {
            let cause = protocol_graph(&error.message, pack.input_budget)?;
            return Ok(Err(denied(
                review,
                pack,
                caller,
                "application bootstrap Profile identity is not canonical",
                BootstrapDeniedRaise::ExplicitFrom(cause),
            )
            .await?));
        }
        Ok(identity) => identity,
    };
    meter
        .charge_work(u64::try_from(identity.len())?)
        .map_err(anyhow::Error::from)?;
    Ok(Ok(scratch))
}

pub(super) async fn denied<S: BootstrapInputOwner + crate::BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    caller: ReviewCaller,
    message: &str,
    cause: BootstrapDeniedRaise,
) -> Result<BootstrapReviewFailure> {
    match pack.denied(message, cause).await? {
        Ok(value) => review.actual.denied = Some(value),
        Err(error) => review.actual.factory_failure = Some(error),
    }
    caller.check(review, pack)?;
    // No fallible operation/await after transferring these real carriers to
    // the returned typed error. They remain caller-held through actual finish.
    Ok(if let Some(denied) = review.actual.denied.take() {
        BootstrapReviewFailure::ActualDenied {
            denied,
            getter: caller.getter(review).take(),
        }
    } else {
        BootstrapReviewFailure::ActualFactoryFailure {
            failure: review
                .actual
                .factory_failure
                .take()
                .expect("actual factory failure"),
            getter: caller.getter(review).take(),
        }
    })
}

fn protocol_graph(
    message: &CoreBuffer,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<NativeErrorGraph> {
    let code = CoreBuffer::copy_from(NativeErrorKind::ProtocolError.tag().as_bytes(), budget)?;
    let mut out = CoreBuffer::builder(budget, MAX_BYTES);
    out.append(br#"{"format":"tobkiri.native-exception/1","graph_id":1,"root":0,"nodes":[{"kind":"protocol-error","args":["#)?;
    bootstrap_metadata::string_parts(&mut out, [message.as_str()?])?;
    out.append(br#"],"fields":{},"cause":null,"context":null,"suppress_context":false}]}"#)?;
    NativeErrorGraph::decode(code, message.clone(), out.finish()?, budget).map_err(Into::into)
}

impl<S: BootstrapInputOwner> ReviewPackBorrow<'_, S> {
    pub(super) fn require_same_runtime(&self) -> Result<()> {
        if self.work.get().phase.load(Ordering::Acquire) != REVIEW {
            bail!("original review runtime is no longer live");
        }
        self.work.get().source.check_live()?;
        // Native composition replaces the immutable Host port registry with
        // this one initialized program/binding table. Frames cannot register,
        // replace or select another runtime. Retrieve that same actual owner;
        // no getter value, constant, metadata hash or path confers this state.
        self.program
            .as_ref()
            .context("original review runtime is unavailable")?
            .fuel_remaining()?;
        Meter(self.input_budget).charge_work(0)?;
        Ok(())
    }
}

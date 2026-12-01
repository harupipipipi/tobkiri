//! Edge references in the original Setup resolver.
//! These are retained candidate DATA for the original resolution.
use super::*;
use crate::bootstrap_review::Review;
use crate::{BootstrapReviewFailure, BootstrapReviewOwner, BootstrapReviewReachpoint};
use catalog::ResolverCatalog;
use review_continuation::ReviewCaller;
use tobkiri_canon::{AllocationKind, AllocationRequest, Digest};

pub(super) const STATIC_REQUEST: &str = "io.tobkiri.native-resolver-static-edges.v1";
pub(super) const DYNAMIC_REQUEST: &str = "io.tobkiri.native-resolver-dynamic-edges.v1";
pub(super) const VERIFIED_ARTIFACTS_REQUEST: &str =
    "io.tobkiri.native-resolver-verified-artifacts.v1";
const STATIC_RESPONSE: &str = "io.tobkiri.native-resolver-static-edges-result.v1";
const DYNAMIC_RESPONSE: &str = "io.tobkiri.native-resolver-dynamic-edges-result.v1";
pub(super) const RESOLVE_REQUEST: &str = "io.tobkiri.native-resolver-profile.v1";
const RESOLVE_RESPONSE: &str = "io.tobkiri.native-resolver-profile-result.v1";
pub(super) const PLATFORM_ARTIFACTS_UNBOUND: &str =
    "io.tobkiri.native-resolver-platform-artifacts-unbound.v1";
const RESOLVED_FIELDS: [&str; 4] = ["resolved", "profile", "lock", "plan"];
const SCHEMA: &str = "io.tobkiri.profile-authority-edge.v1";
const REF_PREFIX: &str = "authority-ref:";

/// Digests observed directly on the original resolved Plan and Lock.
pub(crate) struct ResolvedProfileIdentity {
    pub(super) definition: Digest,
    pub(super) plan: Digest,
    pub(super) lock: Digest,
}

pub(super) async fn bind_edges<S: BootstrapInputOwner + BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    catalog: &ResolverCatalog,
    profile_id_text: &str,
) -> listing::Outcome {
    let caller = ReviewCaller::Resolver;
    caller.check(review, pack)?;
    pack.require_same_runtime()?;
    let scope = catalog::actual_call_scope(pack)?;
    let source = catalog::returned(
        review
            .actual
            .resolver_source_profile
            .as_ref()
            .context("actual source Profile missing")?,
    )?;
    let source = catalog::result_root(pack, source, &scope)?;
    let request = denied::frame(pack, STATIC_REQUEST, [("source_profile", source.clone())])?;
    match pack
        .observe_fixed_projection(&request, "resolver-static-edges")
        .await?
    {
        Ok(rows) => review.actual.resolver_static_rows = Some(rows),
        Err(outcome) => {
            return Ok(Err(catalog::handle_call_failure(
                review, pack, caller, outcome, false,
            )
            .await?));
        }
    }
    caller.check(review, pack)?;
    let rows = CoreValue::parse_guest(
        review
            .actual
            .resolver_static_rows
            .as_ref()
            .expect("actual edge rows")
            .as_bytes(),
        pack.input_budget,
    )?;
    denied::exact(&rows, &["format", "scope", "source_profile", "rows"])?;
    if denied::field(&rows, "format")?.as_str() != Some(STATIC_RESPONSE)
        || !denied::same_scope(&denied::field(&rows, "scope")?, &scope)
        || !denied::same_reference(&denied::field(&rows, "source_profile")?, &source)?
    {
        bail!("requested-edge rows differ from their original Profile or scope");
    }
    let snapshot = review
        .actual
        .resolver_authority
        .as_ref()
        .context("actual resolver Authority snapshot missing")?
        .snapshot_digest();
    let static_rows = denied::field(&rows, "rows")?;
    review.actual.resolver_bindings = Some(derive_bindings(
        &static_rows,
        None,
        snapshot,
        pack.input_budget,
    )?);
    drop((rows, request));
    observe_dynamic_edges(
        review,
        pack,
        &scope,
        catalog,
        source,
        profile_id_text,
        static_rows,
    )
    .await
}

async fn observe_dynamic_edges<S: BootstrapInputOwner + BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    scope: &CoreValue,
    catalog_selection: &ResolverCatalog,
    source: CoreValue,
    profile_id_text: &str,
    static_rows: CoreValue,
) -> listing::Outcome {
    let caller = ReviewCaller::Resolver;
    caller.check(review, pack)?;
    let actual = &review.actual;
    let profile_id = catalog::returned(
        actual
            .resolver_getter
            .as_ref()
            .context("actual second Profile ID missing")?,
    )?;
    let references = [
        ("catalog", catalog_selection.reference(review, pack, scope)?),
        ("profile_id", catalog::result_root(pack, profile_id, scope)?),
        ("source_profile", source),
    ];
    let (optional_roots, setup_projections) = match catalog_selection {
        ResolverCatalog::Bundled => (None, false),
        #[cfg(unix)]
        ResolverCatalog::Registered(_) => {
            let (candidate, roots) = actual
                .registered_candidate
                .as_ref()
                .context("verified registered candidate missing")?;
            let ids = roots
                .array()
                .context("verified optional Pack IDs missing")?;
            let same_candidate =
                denied::field(candidate, "profile_id")?.as_str() == Some(profile_id_text);
            if !ids.is_empty() && !same_candidate {
                return Ok(Err(optional_approvals_not_bound()));
            }
            let projections = same_candidate
                && candidate
                    .get_key("content_projections")
                    .is_some_and(|value| value.array().is_some_and(|rows| !rows.is_empty()));
            ((!ids.is_empty()).then(|| roots.share()), projections)
        }
    };
    let has_optional_roots = optional_roots.is_some();
    // Bundled Setup has already retained its bindings and needs no row graph
    // during the next Pack call.
    let static_rows = has_optional_roots.then_some(static_rows);
    let request = match optional_roots {
        Some(roots) => {
            let [catalog, profile, source] = references.clone();
            denied::frame(
                pack,
                DYNAMIC_REQUEST,
                [catalog, profile, source, ("additional_pack_ids", roots)],
            )?
        }
        None => denied::frame(pack, DYNAMIC_REQUEST, references.clone())?,
    };
    match pack
        .observe_fixed_projection(&request, "resolver-dynamic-edges")
        .await?
    {
        Ok(rows) => review.actual.resolver_dynamic_rows = Some(rows),
        Err(outcome) => {
            return Ok(Err(catalog::handle_call_failure(
                review, pack, caller, outcome, false,
            )
            .await?));
        }
    }
    caller.check(review, pack)?;
    let rows = CoreValue::parse_guest(
        review
            .actual
            .resolver_dynamic_rows
            .as_ref()
            .expect("actual dynamic edge rows")
            .as_bytes(),
        pack.input_budget,
    )?;
    let dynamic_rows = validate_dynamic_rows(&rows, scope, &references, has_optional_roots)?;
    if let Some(static_rows) = static_rows {
        let snapshot = review
            .actual
            .resolver_authority
            .as_ref()
            .context("actual resolver Authority snapshot missing")?
            .snapshot_digest();
        review.actual.resolver_bindings = Some(derive_bindings(
            &static_rows,
            Some(&dynamic_rows),
            snapshot,
            pack.input_budget,
        )?);
    }
    drop((rows, request, dynamic_rows));
    let request = denied::frame(pack, VERIFIED_ARTIFACTS_REQUEST, references.clone())?;
    review.actual.resolver_verified_artifacts = Some(
        pack.observe_fixed_call(2, &request, "resolver-verified-artifacts")
            .await?,
    );
    caller.check(review, pack)?;
    if let Some(failure) = catalog::take_failure(&mut review.actual.resolver_verified_artifacts) {
        return Ok(Err(catalog::handle_call_failure(
            review, pack, caller, failure, false,
        )
        .await?));
    }
    let artifacts = catalog::returned(
        review
            .actual
            .resolver_verified_artifacts
            .as_ref()
            .expect("actual verified artifact set"),
    )?;
    if artifacts.builtin_kind() != BootstrapBuiltinKind::Set {
        bail!("original verified Profile artifacts did not return a set");
    }
    let artifacts = catalog::result_root(pack, artifacts, scope)?;
    let [
        (catalog_name, catalog),
        (profile_name, profile_id),
        (source_name, source),
    ] = references;
    let authority = review
        .actual
        .resolver_authority
        .as_ref()
        .context("actual resolver Authority snapshot missing")?;
    let bindings = review
        .actual
        .resolver_bindings
        .as_ref()
        .context("actual resolver bindings missing")?;
    let fields = [
        (catalog_name, catalog),
        (profile_name, profile_id),
        (source_name, source),
        ("verified_artifacts", artifacts),
        (
            "snapshot",
            CoreValue::string(authority.snapshot_digest().as_str(), pack.input_budget)?,
        ),
        (
            "epoch",
            CoreValue::string(authority.security_epoch().decimal(), pack.input_budget)?,
        ),
        ("bindings", bindings.clone()),
    ];
    let request = if setup_projections {
        let [
            catalog,
            profile,
            source,
            artifacts,
            snapshot,
            epoch,
            bindings,
        ] = fields;
        denied::frame(
            pack,
            RESOLVE_REQUEST,
            [
                catalog,
                profile,
                source,
                artifacts,
                snapshot,
                epoch,
                bindings,
                (
                    "setup_projections",
                    CoreValue::bool(true, pack.input_budget)?,
                ),
            ],
        )?
    } else {
        denied::frame(pack, RESOLVE_REQUEST, fields)?
    };
    resolve_profile(
        review,
        pack,
        scope,
        catalog_selection,
        &request,
        profile_id_text,
        ResolverProfileOutputs {
            has_optional_roots,
            setup_projections,
        },
    )
    .await
}

struct ResolverProfileOutputs {
    has_optional_roots: bool,
    setup_projections: bool,
}

async fn resolve_profile<S: BootstrapInputOwner + BootstrapReviewOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    scope: &CoreValue,
    catalog: &ResolverCatalog,
    request: &CoreBuffer,
    profile_id: &str,
    outputs: ResolverProfileOutputs,
) -> listing::Outcome {
    let ResolverProfileOutputs {
        has_optional_roots,
        setup_projections,
    } = outputs;
    let caller = ReviewCaller::Resolver;
    caller.check(review, pack)?;
    {
        let mut controller = pack
            .work
            .get()
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let io = controller
            .as_mut()
            .context("completed original catalog controller missing")?;
        match catalog {
            ResolverCatalog::Bundled => io.begin_pack_resolve(profile_id)?,
            #[cfg(unix)]
            ResolverCatalog::Registered(_) => {
                let (candidate, admitted) = review
                    .actual
                    .registered_candidate
                    .as_ref()
                    .context("verified registered candidate missing")?;
                io.begin_registered_pack_resolve(profile_id, candidate)?;
                if setup_projections {
                    let user_data = review.read.registered_resolver_user_data(
                        &pack.work.get().source,
                        pack.cancellation,
                        profile_id,
                    )?;
                    io.bind_setup_projections(admitted, user_data)?;
                }
            }
        }
    }
    let resolved = pack.observe_resolver_profile(request).await?;
    #[cfg(unix)]
    let projection_observation = if setup_projections {
        pack.work
            .get()
            .catalog
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
            .context("completed original catalog controller missing")?
            .take_setup_projection_observation()
    } else {
        None
    };
    match resolved {
        Ok(result) => review.actual.resolver_profile_result = Some(result),
        Err(failure) => {
            caller.check(review, pack)?;
            #[cfg(unix)]
            if let Some(Err(error)) = projection_observation {
                return Ok(Err(crate::bootstrap_review::original_failure(error)));
            }
            return Ok(Err(catalog::handle_call_failure(
                review, pack, caller, failure, false,
            )
            .await?));
        }
    }
    caller.check(review, pack)?;
    let shell_completed = pack
        .work
        .get()
        .catalog
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .is_some_and(
            crate::original_authority::catalog::CatalogIo::pack_resolve_shell_artifact_completed,
        );
    let result = CoreValue::parse_guest(
        review
            .actual
            .resolver_profile_result
            .as_ref()
            .expect("actual resolved Profile result")
            .as_bytes(),
        pack.input_budget,
    )?;
    if has_optional_roots
        && denied::field(&result, "format")?.as_str() == Some(PLATFORM_ARTIFACTS_UNBOUND)
    {
        denied::exact(&result, &["format", "scope"])?;
        if !denied::same_scope(&denied::field(&result, "scope")?, scope) {
            bail!("unbound original artifact result has a different scope");
        }
        return Ok(Err(optional_approvals_not_bound()));
    }
    let identity = validate_resolved_profile(
        &result,
        scope,
        shell_completed,
        has_optional_roots,
        setup_projections,
    )?;
    if pack.work.get().source_occurrence.load(Ordering::Acquire) != SOURCE_COMPLETED {
        bail!("original resolver did not complete projection source resolution");
    }
    #[cfg(unix)]
    if setup_projections {
        let Some(Ok(observed)) = projection_observation else {
            bail!("original resolver did not complete Setup projection inspection");
        };
        let returned = denied::field(&result, "resolved_projections")?;
        if !returned.eq_guest(&observed, pack.input_budget)? {
            bail!("resolved Profile projections differ from the native inspection");
        }
    }
    #[cfg(unix)]
    if has_optional_roots {
        let resolved_packs = denied::field(&result, "resolved_packs")?;
        let (candidate, _) = review
            .actual
            .registered_candidate
            .as_ref()
            .context("verified registered candidate missing")?;
        let work = pack.work.get();
        let selected = review.read.resolved_setup_optional_packs(
            &work.source,
            pack.cancellation,
            pack.input_budget,
            &work.catalog,
            candidate,
            &resolved_packs,
        );
        let (roots, artifacts) = match selected {
            Ok(Some(selection)) => selection,
            Ok(None) => return Ok(Err(optional_approvals_not_bound())),
            Err(error) => return Ok(Err(crate::bootstrap_review::original_failure(error))),
        };
        match review
            .read
            .verify_resolved_setup_optional_approvals(
                &work.source,
                pack.cancellation,
                pack.input_budget,
                profile_id,
                roots
                    .array()
                    .context("resolved optional roots are not an array")?,
                artifacts
                    .array()
                    .context("resolved optional artifacts are not an array")?,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(Err(optional_approvals_not_bound())),
            Err(error) => return Ok(Err(crate::bootstrap_review::original_failure(error))),
        }
    }
    review.actual.resolver_identity = Some(identity);
    drop(result);
    predecessor::run(review, pack, scope, catalog, profile_id).await
}

fn optional_approvals_not_bound() -> BootstrapReviewFailure {
    BootstrapReviewFailure::NotBound(
        BootstrapReviewReachpoint::ActiveCandidateOptionalReceiptsNotBound,
    )
}

fn validate_resolved_profile(
    result: &CoreValue,
    scope: &CoreValue,
    shell_completed: bool,
    has_optional_roots: bool,
    setup_projections: bool,
) -> Result<ResolvedProfileIdentity> {
    if !shell_completed {
        bail!("original resolver did not finish verifying the selected Shell");
    }
    let mut fields = [
        "format",
        "scope",
        "resolved",
        "profile",
        "lock",
        "plan",
        "owned",
        "profile_definition_digest",
        "plan_digest",
        "lock_digest",
        "resolved_packs",
        "resolved_projections",
    ];
    let optional_start = fields.len() - 2;
    let projections_index = optional_start + usize::from(has_optional_roots);
    if setup_projections {
        fields[projections_index] = "resolved_projections";
    }
    let required = projections_index + usize::from(setup_projections);
    denied::exact(result, &fields[..required])?;
    if denied::field(result, "format")?.as_str() != Some(RESOLVE_RESPONSE)
        || !denied::same_scope(&denied::field(result, "scope")?, scope)
    {
        bail!("resolved Profile result scope or format differs");
    }
    let mut object_ids: [Option<CoreValue>; RESOLVED_FIELDS.len()] =
        [const { None }; RESOLVED_FIELDS.len()];
    for (index, name) in RESOLVED_FIELDS.into_iter().enumerate() {
        let reference = denied::field(result, name)?;
        denied::reference(&reference, scope)?;
        let id = denied::field(&reference, "object")?;
        if object_ids[..index]
            .iter()
            .flatten()
            .any(|existing| existing.as_str() == id.as_str())
        {
            bail!("resolved Profile fields alias each other");
        }
        object_ids[index] = Some(id);
    }
    let owned = denied::field(result, "owned")?;
    let owned = owned
        .array()
        .context("resolved Profile ownership is not an array")?;
    let mut remaining = object_ids.iter().flatten();
    for id in owned.iter() {
        if !remaining.any(|issued| issued.as_str() == id.as_str()) {
            bail!("resolved Profile ownership differs from the issued references");
        }
    }
    let digest = |field| -> Result<Digest> {
        Ok(Digest::parse(
            denied::field(result, field)?
                .as_str()
                .context("resolved Profile digest is not text")?,
        )?)
    };
    Ok(ResolvedProfileIdentity {
        definition: digest("profile_definition_digest")?,
        plan: digest("plan_digest")?,
        lock: digest("lock_digest")?,
    })
}

fn validate_dynamic_rows(
    value: &CoreValue,
    scope: &CoreValue,
    references: &[(&str, CoreValue); 3],
    has_optional_roots: bool,
) -> Result<CoreValue> {
    denied::exact(
        value,
        &[
            "format",
            "scope",
            "catalog",
            "profile_id",
            "source_profile",
            "rows",
        ],
    )?;
    if denied::field(value, "format")?.as_str() != Some(DYNAMIC_RESPONSE)
        || !denied::same_scope(&denied::field(value, "scope")?, scope)
    {
        bail!("dynamic edge result scope or format differs");
    }
    for (name, reference) in references {
        if !denied::same_reference(&denied::field(value, name)?, reference)? {
            bail!("dynamic edges differ from their original resolver inputs");
        }
    }
    let rows = denied::field(value, "rows")?;
    let array = rows.array().context("dynamic edge rows must be an array")?;
    if !has_optional_roots && !array.is_empty() {
        bail!("Setup without optional Packs returned unbound dynamic edges");
    }
    Ok(rows)
}

// The ordered rows retain their key/value data through the same graph budget.
// These two temporary vectors own only slots and an index, also funded before
// allocation. A sorted index never changes the dictionary's insertion order.
struct Scratch<'a> {
    budget: &'a Arc<dyn AllocationBudget>,
    bytes: u64,
}
impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

fn charge(budget: &Arc<dyn AllocationBudget>, bytes: usize, work: usize) -> Result<()> {
    budget.reserve(AllocationRequest {
        kind: AllocationKind::Temporary,
        bytes: u64::try_from(bytes)?,
        elements: 0,
        depth: 0,
        work: u64::try_from(work)?,
    })?;
    Ok(())
}

fn derive_bindings(
    rows: &CoreValue,
    dynamic: Option<&CoreValue>,
    snapshot: &Digest,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreValue> {
    let rows = rows
        .array()
        .context("requested-edge rows are not an array")?;
    let dynamic = dynamic
        .map(|value| value.array().context("dynamic edge rows are not an array"))
        .transpose()?;
    let slots = rows
        .len()
        .checked_add(dynamic.as_ref().map_or(0, |rows| rows.len()))
        .context("requested-edge count overflow")?;
    let bytes = slots
        .checked_mul(std::mem::size_of::<(CoreValue, Digest)>() + std::mem::size_of::<usize>())
        .context("requested-edge scratch overflow")?;
    charge(budget, bytes, slots)?;
    let _scratch = Scratch {
        budget,
        bytes: u64::try_from(bytes)?,
    };
    let mut ordered: Vec<(CoreValue, Digest)> = Vec::new();
    let mut sorted: Vec<usize> = Vec::new();
    ordered.try_reserve_exact(slots)?;
    sorted.try_reserve_exact(slots)?;
    if ordered.capacity() != slots || sorted.capacity() != slots {
        bail!("requested-edge scratch capacity differs");
    }

    let schema = CoreValue::string(SCHEMA, budget)?;
    let snapshot = CoreValue::string(snapshot.as_str(), budget)?;
    for row in rows
        .iter()
        .chain(dynamic.iter().flat_map(|rows| rows.iter()))
    {
        let fields = row
            .array()
            .filter(|fields| fields.len() == 4)
            .context("requested-edge row must have four fields")?;
        let mut key = CoreBuffer::builder(budget, MAX_BYTES);
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                key.append(b"|")?;
            }
            key.append(
                field
                    .as_str()
                    .context("requested-edge field is not exact text")?
                    .as_bytes(),
            )?;
        }
        let key = CoreValue::string_from_utf8(&key.finish()?, budget)?;
        let preimage = CoreValue::object_shared(
            [
                Ok(("edge", key.clone())),
                Ok(("profile_authority_snapshot_digest", snapshot.clone())),
                Ok(("schema", schema.clone())),
            ]
            .into_iter(),
            budget,
        )?;
        let digest = preimage.digest_guest(budget)?;
        let name = key.as_str().expect("constructed edge key");
        let mut low = 0;
        let mut high = sorted.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let compared = ordered[sorted[mid]].0.as_str().expect("stored edge key");
            charge(budget, 0, name.len().min(compared.len()) + 1)?;
            if compared < name {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        if let Some(&position) = sorted.get(low) {
            let compared = ordered[position].0.as_str().expect("stored edge key");
            charge(budget, 0, name.len().min(compared.len()) + 1)?;
            if compared == name {
                ordered[position].1 = digest;
                continue;
            }
        }
        charge(budget, 0, sorted.len() - low + 1)?;
        sorted.insert(low, ordered.len());
        ordered.push((key, digest));
    }

    let mut output = CoreValue::array_builder(budget, ordered.len())?;
    for (key, digest) in ordered {
        let mut value = [0; REF_PREFIX.len() + 64];
        let (prefix, hex) = value.split_at_mut(REF_PREFIX.len());
        prefix.copy_from_slice(REF_PREFIX.as_bytes());
        hex.copy_from_slice(&digest.as_str().as_bytes()[7..]);
        let value = CoreValue::string(std::str::from_utf8(&value)?, budget)?;
        output.push(CoreValue::array_shared(
            [Ok(key), Ok(value)].into_iter(),
            budget,
        )?)?;
    }
    Ok(output.finish()?)
}

#[cfg(test)]
#[path = "bootstrap_resolver_edges_tests.rs"]
mod tests;

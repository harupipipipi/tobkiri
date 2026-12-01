//! Select optional roots from the verified active Profile and the review catalog.
use super::super::registered_pack_closure::Queue;
use super::*;
use tobkiri_canon::{AllocationKind, AllocationRequest, CoreArray};

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Source;
const PACK_CONTROL_DIGEST_MISMATCH: &str = "core_runtime.pack_control_v4.PackControlDigestMismatch";
const VALUE_ERROR: &str = "builtins.ValueError";

struct Selection {
    id: CoreValue,
    covered: bool,
}

struct ResolvedSelection {
    id: CoreValue,
    artifact: CoreValue,
    required: bool,
    dependency_covered: bool,
}

impl Selection {
    fn id(&self) -> &str {
        self.id.as_str().expect("verified Pack ID")
    }
}

impl PublicationRead {
    /// Find previously selected roots whose approvals must be rechecked.
    pub(crate) fn review_registered_optional_roots<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        loader: &Mutex<Option<CatalogIo>>,
        active_profile: &CoreValue,
        candidate: &CoreValue,
    ) -> Result<CoreValue> {
        let op = self.candidate_operation(owner, cancellation)?;
        let io = loader.lock().unwrap_or_else(|error| error.into_inner());
        let io = io
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        io.require_recovery_catalog(&op)?;
        select(&op, budget, active_profile, candidate, |id| {
            io.review_pack_dependencies(id)
        })
    }

    /// Split the actual resolved Pack set into required and optional closure.
    pub(crate) fn resolved_setup_optional_packs<S: crate::BootstrapReviewOwner>(
        &self,
        owner: &S,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        loader: &Mutex<Option<CatalogIo>>,
        candidate: &CoreValue,
        resolved_packs: &CoreValue,
    ) -> Result<Option<(CoreValue, CoreValue)>> {
        self.check_resolver_root(owner, cancellation)?;
        let op = self.candidate_operation(owner, cancellation)?;
        let loader = loader.lock().unwrap_or_else(|error| error.into_inner());
        let io = loader
            .as_ref()
            .ok_or_else(OriginalAuthorityError::unavailable)?;
        io.require_recovery_catalog(&op)?;
        resolved_selection(
            &op,
            budget,
            candidate,
            resolved_packs,
            |id| io.review_pack_digest(id),
            |id| io.review_pack_dependencies(id),
        )
    }
}

fn resolved_selection<'catalog, S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    candidate: &CoreValue,
    resolved_packs: &CoreValue,
    mut catalog_digest: impl FnMut(&str) -> Result<Option<&'catalog str>>,
    mut dependencies: impl FnMut(&str) -> Result<&'catalog CoreValue>,
) -> Result<Option<(CoreValue, CoreValue)>> {
    op.check(STAGE)?;
    let resolved_rows = rows(resolved_packs)?;
    let bytes = resolved_rows
        .len()
        .checked_mul(size_of::<ResolvedSelection>())
        .ok_or_else(|| capacity(()))?;
    let _funding = op.reserve(STAGE, bytes)?;
    let mut selected = Vec::new();
    selected
        .try_reserve_exact(resolved_rows.len())
        .map_err(capacity)?;
    if selected.capacity() != resolved_rows.len() {
        return Err(capacity(()).into());
    }
    for row in resolved_rows.iter() {
        op.check(STAGE)?;
        let Some(pair) = row.array() else {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack row is malformed"));
        };
        if pair.len() != 2 {
            return Err(raw(
                VALUE_ERROR,
                "resolved Setup Pack row is not an ID/digest pair",
            ));
        }
        let Some(id) = row.get_index(0) else {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack ID is missing"));
        };
        let Some(id_text) = id.as_str() else {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack ID is not text"));
        };
        if id_text.is_empty() || !id_text.is_ascii() {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack ID is invalid"));
        }
        let Some(artifact) = row.get_index(1) else {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack digest is missing"));
        };
        let Some(artifact_text) = artifact.as_str() else {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack digest is not text"));
        };
        if tobkiri_canon::Digest::parse(artifact_text).is_err() {
            return Err(raw(VALUE_ERROR, "resolved Setup Pack digest is invalid"));
        }
        selected.push(ResolvedSelection {
            id,
            artifact,
            required: false,
            dependency_covered: false,
        });
    }
    let max_len = selected
        .iter()
        .map(|pack| pack.id.as_str().expect("verified Pack ID").len())
        .max()
        .unwrap_or(0);
    charge(
        budget,
        selected
            .len()
            .saturating_mul(usize::BITS as usize)
            .saturating_mul(max_len.saturating_add(1)),
    )?;
    selected.sort_unstable_by(|left, right| left.id.as_str().cmp(&right.id.as_str()));
    if selected
        .windows(2)
        .any(|pair| pair[0].id.as_str() == pair[1].id.as_str())
    {
        return Err(raw(VALUE_ERROR, "resolved Setup Pack IDs are duplicated"));
    }

    // A resolver result must agree with every manifest pin that the original
    // CatalogIo selected. Missing pins are classified below: static closure
    // gaps delegate, but an unrepresented resolved optional Pack is invalid.
    for pack in &selected {
        op.check(STAGE)?;
        let id = pack.id.as_str().expect("verified Pack ID");
        if let Some(admitted) = catalog_digest(id)? {
            verify_resolved_pin(pack, admitted)?;
        }
    }

    let mut required_queue = Queue::new(op)?;

    // The legacy required closure begins with Profile `packs` only. Base and
    // Shell IDs are not roots here. Dependencies remain required even when
    // the resolver omits Base/Shell from `resolved.profile.packs`.
    let candidate_packs = field(candidate, "packs")?;
    let candidate_rows = rows(&candidate_packs)?;
    for row in candidate_rows.iter() {
        op.check(STAGE)?;
        let id = pack_id(&row)?;
        let id_text = id.as_str().expect("verified Pack ID");
        if id_text.is_empty() || !id_text.is_ascii() {
            return Err(raw(VALUE_ERROR, "registered Setup Pack ID is invalid"));
        }
        let pin = row.get_key("artifact_digest");
        let pin_text = if let Some(pin) = pin.as_ref()
            && !matches!(pin.inspect(), tobkiri_canon::CoreRef::Null)
        {
            let Some(pin_text) = pin.as_str() else {
                return Err(raw(VALUE_ERROR, "registered Setup Pack pin is not text"));
            };
            if tobkiri_canon::Digest::parse(pin_text).is_err() {
                return Err(raw(VALUE_ERROR, "registered Setup Pack pin is invalid"));
            }
            Some(pin_text)
        } else {
            None
        };
        let Some(admitted) = catalog_digest(id_text)? else {
            return Ok(None);
        };
        if pin_text.is_some_and(|pin| pin != admitted) {
            return Ok(None);
        }
        if let Some(index) = resolved_index(&selected, id_text, budget)? {
            selected[index].required = true;
        }
        required_queue.push(id.share(), budget)?;
    }

    let mut cursor = 0;
    while cursor < required_queue.ids().len() {
        op.check(STAGE)?;
        let id = required_queue.ids()[cursor]
            .as_str()
            .expect("verified required Pack ID");
        cursor += 1;
        let deps = dependencies(id)?;
        for dependency in rows(deps)?.iter() {
            op.check(STAGE)?;
            let Some(dependency_id) = dependency.as_str() else {
                return Err(raw(VALUE_ERROR, "admitted Pack dependency is not text"));
            };
            if dependency_id.is_empty() || !dependency_id.is_ascii() {
                return Err(raw(VALUE_ERROR, "admitted Pack dependency is invalid"));
            }
            let Some(_admitted) = catalog_digest(dependency_id)? else {
                return Ok(None);
            };
            if let Some(index) = resolved_index(&selected, dependency_id, budget)? {
                selected[index].required = true;
            }
            required_queue.push(dependency.share(), budget)?;
        }
    }

    for index in 0..selected.len() {
        op.check(STAGE)?;
        if selected[index].required {
            continue;
        }
        let id = selected[index]
            .id
            .as_str()
            .expect("verified optional Pack ID");
        let Some(_admitted) = catalog_digest(id)? else {
            return Err(raw(
                PACK_CONTROL_DIGEST_MISMATCH,
                "resolved optional Setup Pack is absent from its admitted catalog",
            ));
        };
        let deps = dependencies(id)?;
        for dependency in rows(deps)?.iter() {
            op.check(STAGE)?;
            let Some(dependency) = dependency.as_str() else {
                return Err(raw(VALUE_ERROR, "admitted Pack dependency is not text"));
            };
            if dependency.is_empty() || !dependency.is_ascii() {
                return Err(raw(VALUE_ERROR, "admitted Pack dependency is invalid"));
            }
            if let Some(dependency_index) = resolved_index(&selected, dependency, budget)?
                && !selected[dependency_index].required
            {
                selected[dependency_index].dependency_covered = true;
            }
        }
    }

    let optional_count = selected.iter().filter(|pack| !pack.required).count();
    let root_count = selected
        .iter()
        .filter(|pack| !pack.required && !pack.dependency_covered)
        .count();
    let mut optional = CoreValue::array_builder(budget, optional_count).map_err(capacity)?;
    let mut roots = CoreValue::array_builder(budget, root_count).map_err(capacity)?;
    for pack in selected {
        if pack.required {
            continue;
        }
        let pair = CoreValue::array_shared(
            [Ok(pack.id.share()), Ok(pack.artifact.share())].into_iter(),
            budget,
        )
        .map_err(capacity)?;
        optional.push(pair).map_err(capacity)?;
        if !pack.dependency_covered {
            roots.push(pack.id).map_err(capacity)?;
        }
    }
    Ok(Some((
        roots.finish().map_err(capacity)?,
        optional.finish().map_err(capacity)?,
    )))
}

fn resolved_index(
    selected: &[ResolvedSelection],
    id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<usize>> {
    let levels = usize::BITS - selected.len().leading_zeros();
    charge(budget, (levels as usize + 1).saturating_mul(id.len() + 1))?;
    Ok(selected
        .binary_search_by(|pack| pack.id.as_str().cmp(&Some(id)))
        .ok())
}

fn verify_resolved_pin(pack: &ResolvedSelection, admitted: &str) -> Result<()> {
    if pack.artifact.as_str() != Some(admitted) {
        return Err(raw(
            PACK_CONTROL_DIGEST_MISMATCH,
            "resolved Setup Pack differs from its admitted manifest pin",
        ));
    }
    Ok(())
}

fn select<'catalog, S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    active_profile: &CoreValue,
    candidate: &CoreValue,
    dependencies: impl Fn(&str) -> Result<&'catalog CoreValue>,
) -> Result<CoreValue> {
    op.check(STAGE)?;
    let active_packs = field(active_profile, "packs")?;
    let active_packs = rows(&active_packs)?;
    let bytes = active_packs
        .len()
        .checked_mul(size_of::<Selection>())
        .ok_or_else(|| capacity(()))?;
    let _funding = op.reserve(STAGE, bytes)?;
    let mut selected = Vec::new();
    selected
        .try_reserve_exact(active_packs.len())
        .map_err(capacity)?;
    if selected.capacity() != active_packs.len() {
        return Err(capacity(()));
    }
    for row in active_packs.iter() {
        op.check(STAGE)?;
        selected.push(Selection {
            id: pack_id(&row)?,
            covered: false,
        });
    }
    let max_len = selected
        .iter()
        .map(|pack| pack.id().len())
        .max()
        .unwrap_or(0);
    charge(
        budget,
        selected
            .len()
            .saturating_mul(usize::BITS as usize)
            .saturating_mul(max_len + 1),
    )?;
    selected.sort_unstable_by(|left, right| left.id().cmp(right.id()));
    selected.dedup_by(|left, right| left.id() == right.id());

    for row in rows(&field(candidate, "packs")?)?.iter() {
        op.check(STAGE)?;
        let id = pack_id(&row)?;
        mark_covered(
            &mut selected,
            id.as_str().expect("verified Pack ID"),
            budget,
        )?;
    }

    for index in 0..selected.len() {
        op.check(STAGE)?;
        let deps = dependencies(selected[index].id())?;
        mark_dependencies(&mut selected, rows(deps)?, op, budget)?;
    }
    let base = pack_id(&field(active_profile, "base")?)?;
    let shell = pack_id(&field(active_profile, "shell")?)?;
    let base = base.as_str().expect("verified Pack ID");
    let shell = shell.as_str().expect("verified Pack ID");
    for id in [Some(base), (shell != base).then_some(shell)]
        .into_iter()
        .flatten()
    {
        op.check(STAGE)?;
        if index_of(&selected, id, budget)?.is_none() {
            mark_dependencies(&mut selected, rows(dependencies(id)?)?, op, budget)?;
        }
    }

    let count = selected.iter().filter(|pack| !pack.covered).count();
    let mut roots = CoreValue::array_builder(budget, count).map_err(capacity)?;
    for pack in selected.into_iter().filter(|pack| !pack.covered) {
        roots.push(pack.id).map_err(capacity)?;
    }
    roots.finish().map_err(capacity)
}

fn mark_dependencies<S: OriginalAuthorityOwner>(
    packs: &mut [Selection],
    dependencies: CoreArray<'_>,
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    for id in dependencies.iter() {
        op.check(STAGE)?;
        mark_covered(
            packs,
            id.as_str()
                .ok_or_else(OriginalAuthorityError::unavailable)?,
            budget,
        )?;
    }
    Ok(())
}

fn mark_covered(
    packs: &mut [Selection],
    id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    if let Some(index) = index_of(packs, id, budget)? {
        packs[index].covered = true;
    }
    Ok(())
}

fn index_of(
    packs: &[Selection],
    id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<usize>> {
    let levels = usize::BITS - packs.len().leading_zeros();
    charge(budget, (levels as usize + 1).saturating_mul(id.len() + 1))?;
    Ok(packs.binary_search_by(|pack| pack.id().cmp(id)).ok())
}

fn field(value: &CoreValue, key: &str) -> Result<CoreValue> {
    value
        .get_key(key)
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn rows(value: &CoreValue) -> Result<CoreArray<'_>> {
    value
        .array()
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn pack_id(value: &CoreValue) -> Result<CoreValue> {
    let id = field(value, "pack_id")?;
    id.as_str()
        .is_some()
        .then_some(id)
        .ok_or_else(OriginalAuthorityError::unavailable)
}

fn charge(budget: &Arc<dyn AllocationBudget>, work: usize) -> Result<()> {
    budget
        .reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes: 0,
            depth: 0,
            elements: 0,
            work: work as u64,
        })
        .map_err(capacity)
}

fn capacity(_: impl Sized) -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(STAGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{operation, with_source};
    use serde_json::{Value, json};

    fn parse(value: Value, budget: &Arc<dyn AllocationBudget>) -> CoreValue {
        CoreValue::parse_guest(&serde_json::to_vec(&value).unwrap(), budget).unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn optional_roots_exclude_declared_packs_and_every_selected_dependency() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let active = parse(
                json!({
                    "packs":[{"pack_id":"z"},{"pack_id":"declared"},{"pack_id":"a"},
                             {"pack_id":"base-dep"},{"pack_id":"shell-dep"},{"pack_id":"a-dep"},
                             {"pack_id":"newly-declared"},{"pack_id":"a"}],
                    "base":{"pack_id":"base"}, "shell":{"pack_id":"shell"},
                }),
                budget,
            );
            let candidate = parse(
                json!({"packs":[{"pack_id":"newly-declared"},{"pack_id":"declared"}]}),
                budget,
            );
            let base_deps = parse(json!(["base-dep"]), budget);
            let shell_deps = parse(json!(["shell-dep"]), budget);
            let a_deps = parse(json!(["a-dep"]), budget);
            let none = parse(json!([]), budget);
            let result = select(&op, budget, &active, &candidate, |id| {
                Ok(match id {
                    "base" => &base_deps,
                    "shell" => &shell_deps,
                    "a" => &a_deps,
                    _ => &none,
                })
            })
            .unwrap();
            assert_eq!(
                result.encode_guest(budget).unwrap().as_bytes(),
                br#"["a","z"]"#
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn all_declared_still_requires_the_verified_dependency_inventory() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let profile = parse(
                json!({"packs":[{"pack_id":"p"}], "base":{"pack_id":"base"},
                                      "shell":{"pack_id":"shell"}}),
                budget,
            );
            let none = parse(json!([]), budget);
            assert!(
                select(&op, budget, &profile, &profile, |id| {
                    if id == "shell" {
                        Err(OriginalAuthorityError::unavailable())
                    } else {
                        Ok(&none)
                    }
                })
                .is_err()
            );
            let result = select(&op, budget, &profile, &profile, |_| Ok(&none)).unwrap();
            assert!(result.array().unwrap().is_empty());
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolved_optional_packs_use_static_closure_and_actual_pack_ids() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let candidate = parse(
                json!({
                    "base":{"pack_id":"ignored-base"},
                    "shell":{"pack_id":"ignored-shell"},
                    "packs":[{"pack_id":"required","artifact_digest":"sha256:1111111111111111111111111111111111111111111111111111111111111111"}],
                }),
                budget,
            );
            let resolved = parse(
                json!([
                    [
                        "optional-dep",
                        "sha256:3333333333333333333333333333333333333333333333333333333333333333"
                    ],
                    [
                        "optional",
                        "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                    ],
                    [
                        "required",
                        "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    ],
                    [
                        "base-dep",
                        "sha256:5555555555555555555555555555555555555555555555555555555555555555"
                    ],
                ]),
                budget,
            );
            let required_deps = parse(json!(["required-dep"]), budget);
            let optional_deps = parse(json!(["optional-dep", "required-dep"]), budget);
            let none = parse(json!([]), budget);
            let run = |candidate: &CoreValue, resolved: &CoreValue| {
                resolved_selection(
                    &op,
                    budget,
                    candidate,
                    resolved,
                    |id| {
                        Ok(match id {
                            "required" => Some(
                                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                            ),
                            "optional" => Some(
                                "sha256:2222222222222222222222222222222222222222222222222222222222222222",
                            ),
                            "optional-dep" => Some(
                                "sha256:3333333333333333333333333333333333333333333333333333333333333333",
                            ),
                            "required-dep" => Some(
                                "sha256:4444444444444444444444444444444444444444444444444444444444444444",
                            ),
                            "base-dep" => Some(
                                "sha256:5555555555555555555555555555555555555555555555555555555555555555",
                            ),
                            _ => None,
                        })
                    },
                    |id| {
                        Ok(match id {
                            "required" => &required_deps,
                            "optional" => &optional_deps,
                            _ => &none,
                        })
                    },
                )
            };

            let Some((roots, optional)) = run(&candidate, &resolved).unwrap() else {
                panic!("exact source closure should be represented");
            };
            assert_eq!(
                roots.encode_guest(budget).unwrap().as_bytes(),
                br#"["base-dep","optional"]"#,
            );
            assert_eq!(
                optional.encode_guest(budget).unwrap().as_bytes(),
                br#"[["base-dep","sha256:5555555555555555555555555555555555555555555555555555555555555555"],["optional","sha256:2222222222222222222222222222222222222222222222222222222222222222"],["optional-dep","sha256:3333333333333333333333333333333333333333333333333333333333333333"]]"#,
            );

            let replacement = parse(
                json!({
                    "packs":[{"pack_id":"required","artifact_digest":"sha256:9999999999999999999999999999999999999999999999999999999999999999"}],
                }),
                budget,
            );
            assert!(run(&replacement, &resolved).unwrap().is_none());

            let mismatched = parse(
                json!([[
                    "required",
                    "sha256:9999999999999999999999999999999999999999999999999999999999999999"
                ],]),
                budget,
            );
            let error = run(&candidate, &mismatched).unwrap_err();
            assert_eq!(error.class, PACK_CONTROL_DIGEST_MISMATCH);

            let malformed = parse(json!([["required", "invalid-digest"]]), budget);
            let error = run(&candidate, &malformed).unwrap_err();
            assert_eq!(error.class, VALUE_ERROR);
        });
    }
}

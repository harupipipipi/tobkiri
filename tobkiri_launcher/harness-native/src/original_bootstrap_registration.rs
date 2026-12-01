//! Register the exact source for confirmed initial or registered Setup.
use super::*;
use definitions_model::{
    CONFLICT, FirstRevision, State, bootstrap_template_id, find_entry,
    normalize_bootstrap_template, prepare_first_revision, prepare_registration_with_clock,
    python_equal, registration_generation, require_registration_cas,
};
use tobkiri_canon::AllocationError;

#[cfg(all(test, unix))]
#[path = "original_bootstrap_registration_tests.rs"]
mod active_registration_tests;

/// Register the verified source before opening the initial Authority Store.
pub(in crate::original_authority::io::publication) fn register_initial_definition<
    S: OriginalAuthorityOwner,
>(
    op: &Operation<'_, S>,
    user_data: &Path,
    source_profile: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    register(op, user_data, source_profile, budget, registry_time)
}

/// Append a confirmed registered Setup successor to its verified active parent.
pub(in crate::original_authority::io::publication) fn register_active_definition<
    S: OriginalAuthorityOwner,
>(
    op: &Operation<'_, S>,
    user_data: &Path,
    source_profile: &CoreValue,
    approved_digest: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    register_active_definition_with(
        op,
        user_data,
        source_profile,
        approved_digest,
        budget,
        || Ok(()),
        registry_time,
    )
}

fn register_active_definition_with<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    user_data: &Path,
    source_profile: &CoreValue,
    approved_digest: &str,
    budget: &Arc<dyn AllocationBudget>,
    before_cas: impl FnOnce() -> Result<()>,
    clock: impl FnOnce() -> Result<i64>,
) -> Result<()> {
    let id = bootstrap_template_id(op, source_profile, budget)?;
    let id_text = source_profile
        .get_key("profile_id")
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let id_text = id_text
        .as_str()
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let store = Store::new(op, user_data)?;
    let _selection_path = op.reserve(
        OriginalAuthorityStage::Path,
        user_data.as_os_str().len().saturating_add(16),
    )?;
    let profiles = Directory::capture(op, &user_data.join("profiles"), false)?;
    let selection = publication_io::LockName::HostSelection;
    let mut host = PublicationLock::acquire_named(op, &profiles, selection)?;
    let result = (|| {
        let validate_selection = || {
            profiles.validate_file(
                op,
                selection.text(),
                host.file.as_ref().expect("Host selection lock"),
            )
        };
        let current = store
            .get_profile(op, &id.value, budget)?
            .ok_or_else(|| raw(CONFLICT, "active bootstrap Profile is unavailable"))?;
        let existing = current.review_profile(op, budget)?;
        if python_equal(&existing, source_profile, budget)? {
            return validate_selection();
        }
        let active_digest = existing.digest_guest(budget).map_err(capacity)?;
        if active_digest.as_str() != approved_digest {
            return Err(raw(
                CONFLICT,
                "bootstrap Profile differs from its approved active predecessor",
            ));
        }
        let generation = registration_generation(&current.state);
        drop((existing, current));

        before_cas()?;
        store.update_definitions(op, budget, |state| {
            validate_selection()?;
            let entry = require_registration_cas(
                op,
                state,
                id_text,
                generation,
                active_digest.as_str(),
                budget,
            )?;
            let output = prepare_registration_with_clock(
                op,
                state,
                entry,
                source_profile,
                || timestamp(clock),
                budget,
            )?;
            Ok(Some((1, output)))
        })?;
        validate_selection()
    })();
    finish_scope(result, host.close())
}

/// Register a confirmed successor after recovery. The caller holds the
/// original activation-store workspace lock and has checked its active pointer.
pub(in crate::original_authority::io::publication) fn register_initial_inactive_definition<
    S: OriginalAuthorityOwner,
>(
    op: &Operation<'_, S>,
    user_data: &Path,
    source_profile: &CoreValue,
    profile_id: &str,
    reviewed_predecessor: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let definition_digest = reviewed_predecessor
        .get_key("definition_digest")
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let approved_digest = definition_digest
        .as_str()
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let review = ReviewedRegistration {
        source: source_profile,
        predecessor: reviewed_predecessor,
        approved_digest,
        profile_id,
    };
    register_inactive(op, user_data, &review, budget, || {}, registry_time)
}

fn register<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    user_data: &Path,
    source: &CoreValue,
    budget: &Arc<dyn AllocationBudget>,
    mut clock: impl FnMut() -> Result<i64>,
) -> Result<()> {
    let store = Store::new(op, user_data)?;
    let snapshot = store.snapshot(op, budget)?;
    let generation = registration_generation(&snapshot);
    let id = bootstrap_template_id(op, source, budget)?;
    let id_text = source
        .get_key("profile_id")
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let id_text = id_text
        .as_str()
        .ok_or_else(OriginalAuthorityError::unavailable)?;
    let mut current = read_profile(op, &store, &id, budget)?;
    if current.is_none() {
        normalize_bootstrap_template(op, source, &id, budget)?;
        let now = timestamp(&mut clock)?;
        let created = store.update_definitions(op, budget, |state| {
            prepare_first_revision(
                op,
                state,
                source,
                &id,
                now,
                FirstRevision::Ordinary {
                    expected_generation: generation,
                },
                budget,
            )
            .map(|output| Some((1, output)))
        });
        match created {
            Ok(_) => return Ok(()),
            Err(conflict) if conflict.class == CONFLICT => {
                current = match read_profile(op, &store, &id, budget) {
                    Ok(Some(current)) => Some(current),
                    Ok(None) => return Err(conflict),
                    Err(mut error) => {
                        let mut prior = &mut error.context;
                        while let Some(previous) = prior {
                            prior = &mut previous.context;
                        }
                        *prior = Some(Box::new(conflict));
                        return Err(error);
                    }
                };
            }
            Err(error) => return Err(error),
        }
    }

    let (current, entry) = current.expect("registration entry was checked");
    let doc = &current.doc;
    let conflict = || {
        raw(
            CONFLICT,
            "bootstrap Profile conflicts with the existing definition",
        )
    };
    if !is_false(doc, field(doc, entry, "tombstone")) {
        return Err(conflict());
    }
    let revision = field(doc, entry, "current_revision");
    let version = *history(doc, entry)
        .last()
        .expect("validated revision history");
    let bytes = json::canonical_subtree(doc, field(doc, version, "profile"), None, op, budget)?;
    let existing = CoreValue::parse_guest(&bytes, budget).map_err(capacity)?;
    drop(bytes);
    if python_equal(&existing, source, budget)? {
        return Ok(());
    }
    drop(existing);
    let revision = definitions_model::render_python_str(op, budget, doc, revision)?;
    let revision = revision
        .as_str()
        .map_err(|_| OriginalAuthorityError::unavailable())?;
    drop(current);
    if !unmodified_template(op, &store, &snapshot, &id, id_text, revision, budget)? {
        return Err(conflict());
    }
    drop(snapshot);
    store.update_definitions(op, budget, |state| {
        let entry = require_registration_cas(op, state, id_text, generation, revision, budget)?;
        let output =
            prepare_registration_with_clock(op, state, entry, source, || timestamp(clock), budget)?;
        Ok(Some((1, output)))
    })?;
    Ok(())
}

pub(super) struct ReviewedRegistration<'a> {
    pub(super) source: &'a CoreValue,
    pub(super) predecessor: &'a CoreValue,
    pub(super) approved_digest: &'a str,
    pub(super) profile_id: &'a str,
}

pub(super) fn register_inactive<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    root: &Path,
    review: &ReviewedRegistration<'_>,
    budget: &Arc<dyn AllocationBudget>,
    before_cas: impl FnOnce(),
    clock: impl FnOnce() -> Result<i64>,
) -> Result<()> {
    bootstrap_template_id(op, review.source, budget)?;
    if review
        .source
        .get_key("profile_id")
        .and_then(|profile| profile.as_str().map(|id| id == review.profile_id))
        != Some(true)
    {
        return Err(OriginalAuthorityError::unavailable());
    }
    let store = Store::new(op, root)?;
    let selection_dir = Directory::capture(op, &root.join("profiles"), false)?;
    let selection = publication_io::LockName::HostSelection;
    let mut host = PublicationLock::acquire_named(op, &selection_dir, selection)?;
    let result = (|| {
        revalidate(
            op,
            &store,
            review.source,
            review.predecessor,
            review.profile_id,
            budget,
        )?;
        let missing = OriginalAuthorityError::unavailable;
        let definition_digest = review
            .predecessor
            .get_key("definition_digest")
            .ok_or_else(missing)?;
        if definition_digest.as_str() != Some(review.approved_digest) {
            return Err(raw(
                CONFLICT,
                "inactive bootstrap predecessor approval is mismatched",
            ));
        }
        let generation = review
            .predecessor
            .get_key("store_generation")
            .and_then(|value| value.as_i64())
            .ok_or_else(missing)?;
        let revision = review
            .predecessor
            .get_key("profile_revision")
            .ok_or_else(missing)?;
        let revision = revision.as_str().ok_or_else(missing)?;
        before_cas();
        store.update_definitions(op, budget, |state| {
            let entry = require_registration_cas(
                op,
                state,
                review.profile_id,
                generation,
                revision,
                budget,
            )?;
            let output = prepare_registration_with_clock(
                op,
                state,
                entry,
                review.source,
                || timestamp(clock),
                budget,
            )?;
            Ok(Some((1, output)))
        })?;
        selection_dir.validate_file(
            op,
            selection.text(),
            host.file.as_ref().expect("Host selection lock"),
        )
    })();
    finish_scope(result, host.close())
}

fn stale() -> OriginalAuthorityError {
    raw(
        definitions_model::CONFLICT,
        "inactive bootstrap predecessor is stale",
    )
}

fn revalidate<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    store: &Store,
    source: &CoreValue,
    expected: &CoreValue,
    profile_id: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<()> {
    let root = &store.user_data;
    let snapshot = store.snapshot(op, budget)?;
    let _paths = op.reserve(
        OriginalAuthorityStage::Path,
        root.as_os_str()
            .len()
            .saturating_mul(4)
            .saturating_add(profile_id.len())
            .saturating_add(8192),
    )?;
    if candidate_selection::inactive_has_active_profile(op, root, profile_id)? {
        return Err(candidate_selection::active_predecessor_conflict());
    }
    if candidate_selection::inactive_has_active_profile(op, root, profile_id)?
        || !candidate_selection::predecessor_path_present(op, &root.join("profiles/index.json"))?
    {
        return Err(stale());
    }
    let mut registry =
        inactive_registry_from_snapshot(op, snapshot, profile_id, budget)?.ok_or_else(stale)?;
    registry.serialize_definition(op, budget)?;
    let existing = CoreValue::parse_guest(registry.definition(), budget).map_err(capacity)?;
    drop(registry.serialized_definition.take());
    if definitions_model::python_equal(&existing, source, budget)? {
        return Err(stale());
    }
    drop(existing);
    let actual =
        candidate_selection::inactive_handover_at(op, root, profile_id, &mut registry, budget)?
            .ok_or_else(stale)?;
    if !actual.eq_guest(expected, budget).map_err(capacity)? {
        return Err(stale());
    }
    Ok(())
}

fn read_profile<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    store: &Store,
    profile_id: &Text,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<(State, usize)>> {
    // Each get_profile call takes its own snapshot, including tombstones.
    let state = store.snapshot(op, budget)?;
    let entry = find_entry(op, &state, profile_id, budget)?;
    Ok(entry.map(|entry| (state, entry)))
}

fn unmodified_template<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    store: &Store,
    snapshot: &State,
    profile_id: &Text,
    id_text: &str,
    revision: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<bool> {
    let doc = &snapshot.doc;
    let bootstrap = field(doc, doc.root, "bootstrap");
    if !doc.string_is(field(doc, bootstrap, "state"), "template_available")
        || !doc.string_is(field(doc, bootstrap, "template_profile_revision"), revision)
    {
        return Ok(false);
    }
    let Some(entry) = find_entry(op, snapshot, profile_id, budget)? else {
        return Ok(false);
    };
    let [version] = history(doc, entry) else {
        return Ok(false);
    };
    if !is_false(doc, field(doc, entry, "tombstone"))
        || !doc.string_is(field(doc, entry, "current_revision"), revision)
        || !doc.string_is(field(doc, *version, "profile_revision"), revision)
        || !is_false(doc, field(doc, *version, "tombstone"))
    {
        return Ok(false);
    }
    let _paths = op.reserve(
        OriginalAuthorityStage::Path,
        store
            .user_data
            .as_os_str()
            .len()
            .saturating_mul(4)
            .saturating_add(id_text.len())
            .saturating_add(8192),
    )?;
    candidate_selection::inactive_has_active_profile(op, &store.user_data, id_text)
        .map(|active| !active)
}

fn timestamp(clock: impl FnOnce() -> Result<i64>) -> Result<i64> {
    let now = clock()?;
    if now < 0 {
        return Err(raw(STORE_ERROR, "clock returned a negative timestamp"));
    }
    Ok(now)
}

fn field(doc: &Document, node: usize, key: &str) -> usize {
    doc.get(node, key).expect("validated registry field")
}

fn is_false(doc: &Document, node: usize) -> bool {
    matches!(doc.node(node), Node::Scalar(CanonValue::Bool(false)))
}

fn history(doc: &Document, entry: usize) -> &[usize] {
    let Node::Array(history) = doc.node(field(doc, entry, "revisions")) else {
        unreachable!("validated revision array");
    };
    history
}

fn capacity(_: AllocationError) -> OriginalAuthorityError {
    OriginalAuthorityError::capacity(OriginalAuthorityStage::Source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::io::publication::definitions::tests as fixture;
    use serde_json::{Value, json};

    fn profile(value: &Value, budget: &Arc<dyn AllocationBudget>) -> CoreValue {
        CoreValue::parse_guest(&serde_json::to_vec(value).unwrap(), budget).unwrap()
    }

    fn register_data(
        source: &fixture::Source,
        read: &PublicationRead,
        cancellation: &CoreCancellation,
        budget: &Arc<dyn AllocationBudget>,
        document: &Value,
        clock: impl FnMut() -> Result<i64>,
    ) -> Result<()> {
        let op = fixture::operation(read, source, cancellation);
        let root = &source.root;
        let directory = Directory::capture(&op, &root.join("profiles"), true)?;
        let mut publication = PublicationLock::acquire(&op, &directory)?;
        let result = register(&op, root, &profile(document, budget), budget, clock);
        assert!(!fixture::lock_free(&root.join("profiles").join(LOCK)));
        assert!(fixture::lock_free(
            &root.join("profiles/.profile-definition.lock")
        ));
        finish_scope(result, publication.close())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn creates_an_ordinary_definition_and_equal_replay_never_writes() {
        fixture::with_source(|source, read, cancel, budget| {
            let index = source.root.join("profiles/index.json");
            let before = fixture::state(vec![fixture::entry("other", 0)]);
            fixture::write_index(source, &fixture::sealed(before.clone()));
            let document = json!({
                "profile_id":"defaults", "display_name":"defaults", "v":[true, {"x":false}]
            });
            register_data(source, read, cancel, budget, &document, || Ok(23)).unwrap();
            let mut expected = before;
            expected["generation"] = json!(2);
            expected["updated_at"] = json!(23);
            let mut defaults = fixture::entry("defaults", 1);
            let digest = fixture::digest(&document);
            defaults["current_revision"] = json!(digest);
            defaults["created_at"] = json!(23);
            defaults["updated_at"] = json!(23);
            defaults["revisions"] = json!([{
                "profile_revision": digest, "parent_revision": null, "profile": document,
                "created_at": 23, "updated_at": 23, "tombstone": false
            }]);
            expected["profiles"].as_array_mut().unwrap().push(defaults);
            let mut expected_bytes = fixture::sealed(expected);
            expected_bytes.push(b'\n');
            assert_eq!(fs::read(&index).unwrap(), expected_bytes);

            let mut equal = document;
            equal["v"] = json!([1, {"x":0}]);
            register_data(source, read, cancel, budget, &equal, || {
                panic!("equal registered Profile must not write")
            })
            .unwrap();
            assert_eq!(fs::read(index).unwrap(), expected_bytes);
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_conflict_rereads_target_and_keeps_the_original_generation_error() {
        for target_exists in [false, true] {
            fixture::with_source(|source, read, cancel, budget| {
                let index = source.root.join("profiles/index.json");
                let first = fixture::state(vec![fixture::entry("other", 0)]);
                fixture::write_index(source, &fixture::sealed(first.clone()));
                let mut concurrent = first;
                concurrent["generation"] = json!(2);
                let inserted = if target_exists {
                    "defaults"
                } else {
                    "unrelated"
                };
                concurrent["profiles"]
                    .as_array_mut()
                    .unwrap()
                    .push(fixture::entry(inserted, 1));
                let bytes = fixture::sealed(concurrent);
                let mut attempts = 0;
                let result = register_data(
                    source,
                    read,
                    cancel,
                    budget,
                    &json!({"profile_id":"defaults", "display_name":"defaults"}),
                    || {
                        attempts += 1;
                        fixture::write_index(source, &bytes);
                        Ok(23)
                    },
                );
                if target_exists {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.class, CONFLICT);
                    assert_eq!(error.message, "Profile store generation is stale");
                }
                assert_eq!(attempts, 1);
                assert_eq!(fs::read(index).unwrap(), bytes);
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_the_untouched_template_without_either_active_path_gets_an_update() {
        for active in [
            None,
            Some("profiles/active.json"),
            Some("workspaces/defaults/activation/active.json"),
        ] {
            fixture::with_source(|source, read, cancel, budget| {
                let index = source.root.join("profiles/index.json");
                let first = fixture::entry("defaults", 0);
                let old_digest = first["current_revision"].clone();
                let mut initial = fixture::state(vec![first.clone()]);
                initial["bootstrap"] = json!({
                    "state":"template_available", "template_profile_revision":old_digest
                });
                let before = fixture::sealed(initial);
                fixture::write_index(source, &before);
                if let Some(active) = active {
                    let path = source.root.join(active);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::os::unix::fs::symlink("missing", path).unwrap();
                }
                let changed = json!({"profile_id":"defaults", "display_name":"fresh"});
                let result = register_data(source, read, cancel, budget, &changed, || {
                    assert!(active.is_none(), "denied update sampled the clock");
                    Ok(42)
                });
                if active.is_some() {
                    assert_eq!(result.unwrap_err().class, CONFLICT);
                    assert_eq!(fs::read(index).unwrap(), before);
                    return;
                }
                result.unwrap();
                let actual: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
                assert_eq!(actual["generation"], 2);
                assert_eq!(actual["bootstrap"]["state"], "not_required");
                assert_eq!(
                    actual["bootstrap"]["template_profile_revision"],
                    Value::Null
                );
                let revisions = actual["profiles"][0]["revisions"].as_array().unwrap();
                assert_eq!(revisions.len(), 2);
                assert_eq!(revisions[0], first["revisions"][0]);
                assert_eq!(revisions[1]["parent_revision"], old_digest);
                assert_eq!(revisions[1]["profile"], changed);
                assert_eq!(revisions[1]["created_at"], 42);
            });
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_edited_and_tombstoned_profiles_conflict_without_a_write() {
        for case in ["established", "template-history", "tombstone"] {
            fixture::with_source(|source, read, cancel, budget| {
                let mut first = fixture::entry("defaults", 0);
                if case == "tombstone" {
                    let digest = fixture::digest(&json!({
                        "schema":"io.tobkiri.profile-tombstone.v1",
                        "profile_id":"defaults", "parent_revision":null
                    }));
                    first["tombstone"] = json!(true);
                    first["current_revision"] = json!(digest);
                    first["revisions"][0]["tombstone"] = json!(true);
                    first["revisions"][0]["profile_revision"] = json!(digest);
                    first["revisions"][0]["profile"] = Value::Null;
                }
                let mut initial = fixture::state(vec![first]);
                if case == "template-history" {
                    let entry = &mut initial["profiles"][0];
                    let edited = json!({"profile_id":"defaults", "display_name":"edited"});
                    let digest = fixture::digest(&edited);
                    let parent = entry["current_revision"].clone();
                    entry["current_revision"] = json!(digest);
                    entry["revisions"].as_array_mut().unwrap().push(json!({
                        "profile_revision": digest, "parent_revision": parent,
                        "profile": edited, "created_at": 10, "updated_at": 10,
                        "tombstone": false
                    }));
                    initial["bootstrap"] = json!({
                        "state":"template_available", "template_profile_revision":digest
                    });
                }
                let before = fixture::sealed(initial);
                fixture::write_index(source, &before);
                let document = json!({"profile_id":"defaults", "display_name":"fresh"});
                let error = register_data(source, read, cancel, budget, &document, || {
                    panic!("registration conflict must not write")
                })
                .unwrap_err();
                assert_eq!(error.class, CONFLICT);
                assert_eq!(
                    error.message,
                    "bootstrap Profile conflicts with the existing definition"
                );
                assert_eq!(
                    fs::read(source.root.join("profiles/index.json")).unwrap(),
                    before
                );
            });
        }
    }
}

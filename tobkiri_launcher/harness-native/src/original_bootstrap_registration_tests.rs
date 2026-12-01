//! Registered Setup definition commit with the original registry fixtures.
use super::super::tests::{
    digest, entry, operation, sealed, state, with_setup_source, write_index,
};
use super::*;
use serde_json::{Value, json};

fn parse(value: &Value, budget: &Arc<dyn AllocationBudget>) -> CoreValue {
    CoreValue::parse_guest(&serde_json::to_vec(value).unwrap(), budget).unwrap()
}

fn current_profile(row: &Value) -> Value {
    row["revisions"].as_array().unwrap().last().unwrap()["profile"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_noops_for_the_current_non_tombstoned_definition() {
    with_setup_source(|owner, read, cancellation, budget| {
        let row = entry("defaults", 0);
        let profile = current_profile(&row);
        write_index(owner, &sealed(state(vec![row])));
        let before = std::fs::read(owner.root.join("profiles/index.json")).unwrap();
        let source = parse(&profile, budget);
        let op = operation(read, owner, cancellation);

        register_active_definition(&op, &owner.root, &source, "stale approval", budget).unwrap();

        assert_eq!(
            std::fs::read(owner.root.join("profiles/index.json")).unwrap(),
            before
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_appends_only_to_the_approved_current_definition() {
    with_setup_source(|owner, read, cancellation, budget| {
        let row = entry("defaults", 0);
        let previous = current_profile(&row);
        let approved_digest = digest(&previous);
        write_index(owner, &sealed(state(vec![row])));
        let mut successor = previous.clone();
        successor["display_name"] = json!("Retained Defaults");
        let source = parse(&successor, budget);
        let op = operation(read, owner, cancellation);

        register_active_definition_with(
            &op,
            &owner.root,
            &source,
            &approved_digest,
            budget,
            || Ok(()),
            || Ok(20),
        )
        .unwrap();

        let committed: Value =
            serde_json::from_slice(&std::fs::read(owner.root.join("profiles/index.json")).unwrap())
                .unwrap();
        let entry = &committed["profiles"][0];
        let history = entry["revisions"].as_array().unwrap();
        assert_eq!(committed["generation"], json!(2));
        assert_eq!(history.len(), 2);
        assert_eq!(history[1]["parent_revision"], json!(approved_digest));
        assert_eq!(history[1]["profile_revision"], json!(digest(&successor)));
        assert_eq!(history[1]["profile"], successor);
        assert_eq!(entry["current_revision"], history[1]["profile_revision"]);
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_rejects_a_stale_approved_definition_without_writing() {
    with_setup_source(|owner, read, cancellation, budget| {
        let row = entry("defaults", 0);
        let previous = current_profile(&row);
        write_index(owner, &sealed(state(vec![row])));
        let before = std::fs::read(owner.root.join("profiles/index.json")).unwrap();
        let mut successor = previous;
        successor["display_name"] = json!("Retained Defaults");
        let source = parse(&successor, budget);
        let op = operation(read, owner, cancellation);
        let stale_digest = format!("sha256:{}", "0".repeat(64));

        let error = register_active_definition(&op, &owner.root, &source, &stale_digest, budget)
            .unwrap_err();

        assert_eq!(error.class, CONFLICT);
        assert_eq!(
            std::fs::read(owner.root.join("profiles/index.json")).unwrap(),
            before
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_rejects_a_registry_change_at_the_cas_boundary() {
    with_setup_source(|owner, read, cancellation, budget| {
        let row = entry("defaults", 0);
        let previous = current_profile(&row);
        let approved_digest = digest(&previous);
        write_index(owner, &sealed(state(vec![row])));
        let mut requested = previous.clone();
        requested["display_name"] = json!("Requested successor");
        let requested = parse(&requested, budget);
        let mut concurrent = previous;
        concurrent["display_name"] = json!("Concurrent successor");
        let concurrent = parse(&concurrent, budget);
        let op = operation(read, owner, cancellation);

        let error = register_active_definition_with(
            &op,
            &owner.root,
            &requested,
            &approved_digest,
            budget,
            || {
                let store = Store::new(&op, &owner.root)?;
                store.update_definitions(&op, budget, |state| {
                    let entry = require_registration_cas(
                        &op,
                        state,
                        "defaults",
                        1,
                        &approved_digest,
                        budget,
                    )?;
                    let output = prepare_registration_with_clock(
                        &op,
                        state,
                        entry,
                        &concurrent,
                        || Ok(30),
                        budget,
                    )?;
                    Ok(Some((1, output)))
                })?;
                Ok(())
            },
            || Ok(40),
        )
        .unwrap_err();

        assert_eq!(error.message, "Profile store generation is stale");
        let committed: Value =
            serde_json::from_slice(&std::fs::read(owner.root.join("profiles/index.json")).unwrap())
                .unwrap();
        assert_eq!(
            current_profile(&committed["profiles"][0]),
            json!({
                "profile_id": "defaults",
                "display_name": "Concurrent successor"
            })
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_refuses_a_replaced_selection_lock_before_writing() {
    with_setup_source(|owner, read, cancellation, budget| {
        let row = entry("defaults", 0);
        let previous = current_profile(&row);
        let approved = digest(&previous);
        write_index(owner, &sealed(state(vec![row])));
        let path = owner.root.join("profiles/index.json");
        let before = fs::read(&path).unwrap();
        let mut requested = previous;
        requested["display_name"] = json!("Reviewed successor");
        let requested = parse(&requested, budget);
        let op = operation(read, owner, cancellation);

        let outcome = register_active_definition_with(
            &op,
            &owner.root,
            &requested,
            &approved,
            budget,
            || {
                let lock = owner
                    .root
                    .join("profiles")
                    .join(publication_io::LockName::HostSelection.text());
                fs::rename(&lock, lock.with_extension("held")).unwrap();
                fs::write(lock, b"").unwrap();
                Ok(())
            },
            || Ok(20),
        );

        assert!(outcome.is_err());
        assert_eq!(fs::read(path).unwrap(), before);
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_fails_closed_when_the_registered_profile_is_missing() {
    with_setup_source(|owner, read, cancellation, budget| {
        write_index(owner, &sealed(state(Vec::new())));
        let before = std::fs::read(owner.root.join("profiles/index.json")).unwrap();
        let source = parse(
            &json!({"profile_id": "defaults", "display_name": "Defaults"}),
            budget,
        );
        let op = operation(read, owner, cancellation);

        let error =
            register_active_definition(&op, &owner.root, &source, "unused", budget).unwrap_err();

        assert_eq!(error.class, CONFLICT);
        assert_eq!(
            std::fs::read(owner.root.join("profiles/index.json")).unwrap(),
            before
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn active_registration_fails_closed_for_a_tombstoned_profile() {
    with_setup_source(|owner, read, cancellation, budget| {
        let mut row = entry("defaults", 0);
        let parent = row["current_revision"].clone();
        let tombstone = json!({
            "schema": "io.tobkiri.profile-tombstone.v1",
            "profile_id": "defaults",
            "parent_revision": parent,
        });
        let revision = digest(&tombstone);
        row["tombstone"] = json!(true);
        row["updated_at"] = json!(20);
        row["current_revision"] = json!(revision);
        row["revisions"].as_array_mut().unwrap().push(json!({
            "profile_revision": revision,
            "parent_revision": parent,
            "profile": null,
            "created_at": 20,
            "updated_at": 20,
            "tombstone": true,
        }));
        let mut registry = state(vec![row]);
        registry["generation"] = json!(2);
        registry["updated_at"] = json!(20);
        write_index(owner, &sealed(registry));
        let before = std::fs::read(owner.root.join("profiles/index.json")).unwrap();
        let source = parse(
            &json!({"profile_id": "defaults", "display_name": "Defaults"}),
            budget,
        );
        let op = operation(read, owner, cancellation);

        let error =
            register_active_definition(&op, &owner.root, &source, "unused", budget).unwrap_err();

        assert_eq!(error.class, CONFLICT);
        assert_eq!(
            std::fs::read(owner.root.join("profiles/index.json")).unwrap(),
            before
        );
    });
}

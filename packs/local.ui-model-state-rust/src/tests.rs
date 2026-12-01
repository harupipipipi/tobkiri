use super::*;
use serde_json::{Value, json};

const PROFILE: &str = "defaults";
const PRINCIPAL: &str = "shell.tauri.default";

fn request(kind: &str, value: Value, revision: u64, mutation_id: &str) -> String {
    json!({
        "profile_id": PROFILE,
        "kind": kind,
        "value": value,
        "expected_revision": revision,
        "mutation_id": mutation_id,
    })
    .to_string()
}

fn stage(document: Option<&str>, request: &str, catalog: Option<&str>) -> Result<Value> {
    stage_state(PROFILE, PRINCIPAL, document, request, catalog)
        .map(|reply| serde_json::from_str(&reply).unwrap())
}

#[test]
fn preferred_model_updates_aliases_without_changing_unowned_values() {
    let document = r#"{"layout":{"large":9007199254740993,"delta":-0.0},"_settings_revision":3,"models":{"model_slots":{"review":"reviewer"},"other":"keep"},"_owner_migrations":{"old":{}}}"#;
    let update = request(
        "preferred_model",
        json!("\u{1c} local/モデル \u{a0}"),
        0,
        "request-one",
    );
    let prepared = stage(Some(document), &update, None).unwrap();
    let replacement = prepared["document"].as_str().unwrap();
    let saved: Value = serde_json::from_str(replacement).unwrap();
    for key in ["preferred_model", "main_model"] {
        assert_eq!(saved["models"][key], "local/モデル");
    }
    assert_eq!(
        saved["models"]["model_slots"],
        json!({"review":"reviewer","main":"local/モデル"})
    );
    assert_eq!(saved["models"]["other"], "keep");
    assert_eq!(saved["layout"]["large"], 9007199254740993u64);
    assert!(replacement.contains(r#""delta": -0.0"#));
    assert_eq!(saved["_owner_migrations"], json!({"old":{}}));
    assert_eq!(saved[REVISION], 4);
    assert_eq!(prepared["result"]["revision"], 1);
    let read: Value =
        serde_json::from_str(&read_state(PROFILE, PRINCIPAL, Some(replacement)).unwrap()).unwrap();
    assert_eq!(read["revision"], 1);
    assert_eq!(
        read["values"],
        json!({
            "preferred_model":"local/モデル", "thinking_level":"medium", "strategy_reference":null,
        })
    );
}

#[test]
fn replay_preserves_the_saved_result_and_precedes_revision_validation() {
    let update = request("thinking_level", json!("xhigh"), 0, "request-one");
    let prepared = stage(None, &update, None).unwrap();
    let replacement = prepared["document"].as_str().unwrap();
    let replay = stage(Some(replacement), &update, None).unwrap();
    assert!(replay["document"].is_null());
    let mut result = prepared["result"].clone();
    result["idempotent_replay"] = json!(true);
    assert_eq!(replay["result"], result);
    assert_eq!(
        stage(
            Some(replacement),
            &request("thinking_level", json!("high"), 0, "request-one"),
            None
        ),
        Err(ModelStateError::IdempotencyConflict)
    );
    assert_eq!(
        stage(
            Some(replacement),
            &request("thinking_level", json!("high"), 0, "request-two"),
            None
        ),
        Err(ModelStateError::RevisionConflict {
            expected: 0,
            current: 1
        })
    );
    assert_eq!(
        stage_state(PROFILE, "another-shell", Some(replacement), &update, None),
        Err(ModelStateError::IdempotencyConflict)
    );
}

#[test]
fn strategy_catalog_must_admit_exactly_one_reference_before_mutation_or_replay() {
    const REF: &str = "third_party_strategy_pack.review.execute";
    let request = request("strategy_reference", json!(REF), 0, "request-one");
    let matching = json!({"strategy_reference":REF});
    let catalog = json!({"strategies":[matching]}).to_string();
    let prepared = stage(None, &request, Some(&catalog)).unwrap();
    assert_eq!(prepared["result"]["value"], REF);
    let replacement = prepared["document"].as_str().unwrap();
    assert!(stage(Some(replacement), &request, None).is_err());
    let duplicate = json!({"strategies":[matching,matching]}).to_string();
    assert_eq!(
        stage(None, &request, Some(&duplicate)),
        Err(ModelStateError::Denied("selected strategy is unavailable"))
    );
    let clear = super::tests::request("strategy_reference", Value::Null, 1, "request-two");
    let cleared = stage(Some(replacement), &clear, None).unwrap();
    assert!(cleared["result"]["value"].is_null());
}

#[test]
fn bounds_receipts_by_insertion_order_across_state_owners() {
    let mut receipts = serde_json::Map::new();
    for index in 0..MAX_RECEIPTS {
        receipts.insert(format!("old-{index:03}"), json!({"owner":"other"}));
    }
    let document = json!({RECEIPTS:receipts}).to_string();
    let prepared = stage(
        Some(&document),
        &request("thinking_level", json!("none"), 0, "new-item"),
        None,
    )
    .unwrap();
    let saved: Value = serde_json::from_str(prepared["document"].as_str().unwrap()).unwrap();
    assert_eq!(saved[RECEIPTS].as_object().unwrap().len(), MAX_RECEIPTS);
    assert!(saved[RECEIPTS].get("old-000").is_none());
    assert!(saved[RECEIPTS].get("old-001").is_some());
    assert!(saved[RECEIPTS].get("new-item").is_some());
}

#[test]
fn invalid_controls_and_unknown_fields_do_not_produce_a_document() {
    let valid = json!({"profile_id":PROFILE, "kind":"thinking_level", "value":"none",
        "expected_revision":0, "mutation_id":"request-one"});
    for (key, value) in [
        ("approved", json!(true)),
        ("path", json!("/tmp/settings")),
        ("expected_revision", json!(false)),
    ] {
        let mut payload = valid.clone();
        payload[key] = value;
        assert!(stage(None, &payload.to_string(), None).is_err());
    }
    assert!(matches!(
        read_state(PROFILE, PRINCIPAL, Some("[")),
        Err(ModelStateError::Corrupt(_))
    ));
    assert_eq!(
        read_state(PROFILE, PRINCIPAL, Some(r#"{"value":NaN}"#)),
        Err(ModelStateError::LegacyCodec)
    );
}

fn recover(backup: &str, request: &str, catalog: Option<&str>) -> Result<Value> {
    stage_recovery(PROFILE, PRINCIPAL, backup, request, catalog)
        .map(|reply| serde_json::from_str(&reply).unwrap())
}

#[test]
fn recovery_stages_python_formatted_backup_and_the_original_mutation() {
    let backup = "{\"models\":{\"thinking_level\":\"low\"},\"keep\":\"日本語\",\"delta\":-0.0}";
    let update = request("thinking_level", json!("high"), 0, "recover-one");
    let recovered = recover(backup, &update, None).unwrap();
    let original = stage(Some(backup), &update, None).unwrap();
    assert_eq!(recovered.as_object().unwrap().len(), 3);
    assert_eq!(recovered["document"], original["document"]);
    assert_eq!(recovered["result"], original["result"]);
    assert_eq!(
        recovered["restored_document"],
        "{\n  \"models\": {\n    \"thinking_level\": \"low\"\n  },\n  \"keep\": \"日本語\",\n  \"delta\": -0.0\n}\n"
    );
}

#[test]
fn recovery_replay_returns_restore_without_a_mutation_proposal() {
    let update = request("thinking_level", json!("high"), 0, "recover-one");
    let initial = stage(None, &update, None).unwrap();
    let backup = initial["document"].as_str().unwrap();
    let recovered = recover(backup, &update, None).unwrap();
    let replay = stage(Some(backup), &update, None).unwrap();
    assert_eq!(recovered.as_object().unwrap().len(), 3);
    assert_eq!(recovered["restored_document"], backup);
    assert!(recovered["document"].is_null());
    assert_eq!(recovered["result"], replay["result"]);
    assert_eq!(recovered["result"]["idempotent_replay"], true);
}

#[test]
fn recovery_rejects_corrupt_nonobject_and_unsupported_backups() {
    let update = request("thinking_level", json!("high"), 0, "recover-one");
    for backup in [
        "{broken",
        "[]",
        "null",
        "42",
        "[NaN]",
        r#"{"value":NaN,}"#,
        r#"{"value":"\ud800",}"#,
    ] {
        assert!(matches!(
            recover(backup, &update, None),
            Err(ModelStateError::Corrupt(_))
        ));
    }
    for backup in [
        r#"{"value":NaN}"#,
        r#"{"value":Infinity}"#,
        r#"{"value":-Infinity}"#,
        r#"{"value":"\ud800"}"#,
    ] {
        assert_eq!(
            recover(backup, &update, None),
            Err(ModelStateError::LegacyCodec)
        );
    }
    let oversized_integer = format!(r#"{{"value":{}}}"#, "9".repeat(4_301));
    assert_eq!(
        recover(&oversized_integer, &update, None),
        Err(ModelStateError::LegacyCodec),
    );
    assert_eq!(
        recover(&" ".repeat(DOCUMENT_LIMIT + 1), &update, None),
        Err(ModelStateError::Capacity)
    );
}

#[test]
fn recovery_preserves_validation_errors_before_loading_a_backup() {
    let invalid = request("thinking_level", json!("invalid"), 0, "recover-one");
    assert_eq!(
        recover("{broken", &invalid, None),
        Err(ModelStateError::Invalid("thinking level is invalid"))
    );
    let strategy = request(
        "strategy_reference",
        json!("third_party_strategy_pack.review.execute"),
        0,
        "recover-one",
    );
    assert_eq!(
        recover("{broken", &strategy, None),
        Err(ModelStateError::Denied("strategy catalog is unavailable"))
    );
}

#[test]
fn recovery_preserves_valid_backup_when_revision_or_idempotency_rejects_mutation() {
    let update = request("thinking_level", json!("high"), 0, "recover-one");
    let initial = stage(None, &update, None).unwrap();
    let backup = initial["document"].as_str().unwrap();
    for rejected in [
        request("thinking_level", json!("low"), 0, "recover-two"),
        request("thinking_level", json!("low"), 0, "recover-one"),
    ] {
        assert_eq!(
            recover(backup, &rejected, None).unwrap(),
            json!({"restored_document":backup,"rejection":"conflict"})
        );
    }
    let stale = request("thinking_level", json!("high"), 1, "recover-one");
    assert_eq!(
        recover("{}", &stale, None).unwrap(),
        json!({"restored_document":"{}\n","rejection":"conflict"})
    );
}

#[test]
fn recovery_preserves_valid_backup_when_receipt_metadata_is_corrupt() {
    let update = request("thinking_level", json!("high"), 0, "recover-one");
    for backup in [
        json!({RECEIPTS:[]}),
        json!({RECEIPTS:{"recover-one":null}}),
        json!({RECEIPTS:{"recover-one":{"result":[]}}}),
    ] {
        let backup = backup.to_string();
        assert!(matches!(
            stage(Some(&backup), &update, None),
            Err(ModelStateError::Corrupt(_))
        ));
        let restored = dumps_pretty_document(&loads(&backup).unwrap(), DOCUMENT_LIMIT).unwrap();
        assert_eq!(
            recover(&backup, &update, None).unwrap(),
            json!({"restored_document":restored,"rejection":"invalid"})
        );
    }
}

#[test]
fn recovery_rejection_requires_a_valid_backup_and_prevalidated_request() {
    let stale = request("thinking_level", json!("high"), 1, "recover-one");
    for backup in ["{broken", "[]", "null"] {
        assert!(matches!(
            recover(backup, &stale, None),
            Err(ModelStateError::Corrupt(_))
        ));
    }
    assert_eq!(
        recover(r#"{"duplicate":1,"duplicate":2}"#, &stale, None).unwrap(),
        json!({"restored_document":"{\n  \"duplicate\": 2\n}\n","rejection":"conflict"})
    );
    let invalid = request("thinking_level", json!("invalid"), 0, "recover-one");
    assert_eq!(
        recover(r#"{"_mutation_receipts":[]}"#, &invalid, None),
        Err(ModelStateError::Invalid("thinking level is invalid"))
    );
}

#[test]
fn legacy_primary_duplicates_use_last_values_and_keep_first_key_positions() {
    let document = r#"{"keep":{"z":1,"a":2,"z":3,"float":-0.0,"large":9007199254740993,"text":"日本語"},"models":null,"tail":true,"\u006dodels":{"preferred_model":"old","thinking_level":"low","preferred\u005fmodel":"last"},"_settings_revision":2,"_settings_revision":8}"#;
    let read: Value =
        serde_json::from_str(&read_state(PROFILE, PRINCIPAL, Some(document)).unwrap()).unwrap();
    assert_eq!(read["values"]["preferred_model"], "last");
    assert_eq!(read["values"]["thinking_level"], "low");

    let update = request("thinking_level", json!("high"), 0, "duplicate-primary");
    let prepared = stage(Some(document), &update, None).unwrap();
    let replacement = prepared["document"].as_str().unwrap();
    // CPython keeps each decoded key's first position while replacing its value.
    assert!(replacement.starts_with(concat!(
        "{\n  \"keep\": {\n    \"z\": 3,\n    \"a\": 2,\n",
        "    \"float\": -0.0,\n    \"large\": 9007199254740993,\n",
        "    \"text\": \"日本語\"\n  },\n",
        "  \"models\": {\n    \"preferred_model\": \"last\",\n",
        "    \"thinking_level\": \"high\"\n  },\n",
        "  \"tail\": true,\n  \"_settings_revision\": 9,\n",
    )));
    assert_eq!(prepared["result"]["revision"], 1);
    assert_eq!(prepared["result"]["document_revision"], 9);
    let replay = stage(Some(replacement), &update, None).unwrap();
    assert!(replay["document"].is_null());
    assert_eq!(replay["result"]["idempotent_replay"], true);
    assert_eq!(replay["result"]["revision"], 1);
}

#[test]
fn legacy_recovery_duplicates_restore_ordered_bytes_and_advance_saved_revisions() {
    let read: Value = serde_json::from_str(&read_state(PROFILE, PRINCIPAL, None).unwrap()).unwrap();
    let state_ref = format!("tobkiri.ui.model:{}", read["namespace"].as_str().unwrap());
    let backup = format!(
        r#"{{"keep":{{"z":1,"a":2,"z":3,"float":-0.0,"text":"日本語"}},"models":{{"thinking_level":"low","thinking\u005flevel":"medium"}},"_state_revisions":{{"{state_ref}":1,"other":7,"{state_ref}":4}},"_settings_revision":2,"_settings\u005frevision":8}}"#
    );
    let unrelated = concat!(
        "  \"keep\": {\n    \"z\": 3,\n    \"a\": 2,\n",
        "    \"float\": -0.0,\n    \"text\": \"日本語\"\n  },\n",
    );
    let restored = format!(
        "{{\n{unrelated}  \"models\": {{\n    \"thinking_level\": \"medium\"\n  }},\n  \"_state_revisions\": {{\n    \"{state_ref}\": 4,\n    \"other\": 7\n  }},\n  \"_settings_revision\": 8\n}}\n"
    );
    let update = request("thinking_level", json!("high"), 4, "duplicate-recovery");
    let recovered = recover(&backup, &update, None).unwrap();
    assert_eq!(recovered["restored_document"], restored);
    let original = stage(Some(&backup), &update, None).unwrap();
    assert_eq!(recovered["document"], original["document"]);
    assert_eq!(recovered["result"], original["result"]);
    assert_eq!(recovered["result"]["revision"], 5);
    assert_eq!(recovered["result"]["document_revision"], 9);
    let replacement = recovered["document"].as_str().unwrap();
    assert!(replacement.starts_with(&format!("{{\n{unrelated}")));
    assert!(replacement.contains(&format!(
        "  \"_state_revisions\": {{\n    \"{state_ref}\": 5,\n    \"other\": 7\n  }},\n  \"_settings_revision\": 9,\n"
    )));
    let saved: Value = serde_json::from_str(replacement).unwrap();
    assert_eq!(saved[REVISIONS][state_ref.as_str()], 5);
    assert_eq!(saved[REVISIONS]["other"], 7);

    let replay = recover(replacement, &update, None).unwrap();
    assert_eq!(replay["restored_document"], replacement);
    assert!(replay["document"].is_null());
    assert_eq!(replay["result"]["idempotent_replay"], true);
    let next = stage(
        Some(replacement),
        &request("thinking_level", json!("low"), 5, "duplicate-next"),
        None,
    )
    .unwrap();
    assert!(
        next["document"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{{\n{unrelated}"))
    );
    assert_eq!(next["result"]["revision"], 6);
    assert_eq!(next["result"]["document_revision"], 10);
}

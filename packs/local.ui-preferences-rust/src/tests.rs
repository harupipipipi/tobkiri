use super::*;

fn request(revision: &str, changes: &str) -> String {
    format!(r#"{{"changes":{changes},"expected_revision":{revision}}}"#)
}

fn staged(document: Option<&str>, request: &str) -> (PyValue, String) {
    let reply = stage_write(document, request).unwrap();
    let value = loads(&reply).unwrap();
    let document = value
        .get("document")
        .and_then(PyValue::as_str)
        .unwrap()
        .to_owned();
    (value, document)
}

fn source_revision_present(reply: &PyValue) -> bool {
    matches!(
        reply.get("source_revision_present"),
        Some(PyValue::Bool(true))
    )
}

fn result_values(reply: &PyValue) -> &PyValue {
    reply
        .get("result")
        .and_then(|result| result.get("values"))
        .unwrap()
}

#[test]
fn absent_document_stages_a_narrow_pretty_patch_and_validates() {
    let changes = r#"{"general":{"language":"ja"}}"#;
    let request = request("0", changes);
    let (reply, proposed) = staged(None, &request);

    assert_eq!(
        proposed,
        "{\n  \"general\": {\n    \"language\": \"ja\"\n  },\n  \"_settings_revision\": 1\n}\n"
    );
    assert_eq!(result_values(&reply), &loads(changes).unwrap());
    assert_eq!(
        reply
            .get("result")
            .and_then(|result| result.get("document_revision")),
        Some(&PyValue::Int("1".to_owned()))
    );
    assert!(!source_revision_present(&reply));
    assert_eq!(
        validate_publication(None, &request, &proposed, false),
        Ok(())
    );
}

#[test]
fn patch_preserves_private_fields_duplicate_order_and_all_owner_metadata() {
    let original = r#"{"general":{"language":"en","private":"first","private":"secret"},"unknown":["kept"],"_settings_revision":4,"_state_revisions":{"z":1,"a":2},"_mutation_receipts":{"k":{"b":2,"a":1}},"_owner_migrations":{"migration":{"version":1}}}"#;
    let request = request("4", r#"{"general":{"language":"ja"}}"#);
    let (reply, proposed) = staged(Some(original), &request);

    assert!(source_revision_present(&reply));
    assert!(proposed.contains("\"private\": \"secret\""));
    assert!(!proposed.contains("\"private\": \"first\""));
    assert!(proposed.contains("\"unknown\": [\n    \"kept\"\n  ]"));
    assert!(proposed.contains("\"_settings_revision\": 5"));
    assert!(proposed.contains("\"_state_revisions\""));
    assert!(proposed.contains("\"_mutation_receipts\""));
    assert!(proposed.contains("\"_owner_migrations\""));
    assert_eq!(
        validate_publication(Some(original), &request, &proposed, true),
        Ok(())
    );

    let decoded = loads(&proposed).unwrap();
    assert_eq!(
        decoded
            .get("general")
            .and_then(|value| value.get("language")),
        Some(&PyValue::String("ja".to_owned()))
    );
    assert_eq!(
        decoded
            .get("general")
            .and_then(|value| value.get("private")),
        Some(&PyValue::String("secret".to_owned()))
    );
}

#[test]
fn control_objects_use_sorted_python_json_equivalence() {
    let original =
        r#"{"general":{"language":"en"},"_settings_revision":6,"_state_revisions":{"a":1,"b":2}}"#;
    let locked =
        r#"{"general":{"language":"en"},"_settings_revision":6,"_state_revisions":{"b":2,"a":1}}"#;
    let request = request("6", r#"{"general":{"language":"ja"}}"#);
    let (reply, proposed) = staged(Some(original), &request);

    assert_eq!(
        validate_publication(Some(locked), &request, &proposed, true),
        Ok(())
    );
    assert!(source_revision_present(&reply));
}

#[test]
fn stale_revision_precedes_locked_control_comparison() {
    let original =
        r#"{"general":{"language":"en"},"_settings_revision":3,"_state_revisions":{"owner":1}}"#;
    let locked =
        r#"{"general":{"language":"en"},"_settings_revision":4,"_state_revisions":{"owner":2}}"#;
    let request = request("3", r#"{"general":{"language":"ja"}}"#);
    let (reply, proposed) = staged(Some(original), &request);

    assert_eq!(
        validate_publication(Some(locked), &request, &proposed, true),
        Err(PreferenceError::Conflict)
    );
    assert!(source_revision_present(&reply));
}

#[test]
fn same_revision_noncontrol_edit_keeps_the_precomputed_merge_contract() {
    let original = r#"{"general":{"language":"en"},"unrelated":"old","_settings_revision":2}"#;
    let locked = r#"{"general":{"language":"en"},"unrelated":"edited","_settings_revision":2}"#;
    let request = request("2", r#"{"general":{"language":"ja"}}"#);
    let (reply, proposed) = staged(Some(original), &request);

    assert!(proposed.contains("\"unrelated\": \"old\""));
    assert_eq!(
        validate_publication(Some(locked), &request, &proposed, true),
        Ok(())
    );
    assert!(source_revision_present(&reply));
}

#[test]
fn revision_key_presence_is_part_of_locked_control_validation() {
    let explicit_zero = r#"{"general":{"language":"en"},"_settings_revision":0}"#;
    let absent_revision = r#"{"general":{"language":"en"}}"#;
    let request = request("0", r#"{"general":{"language":"ja"}}"#);

    let (present_reply, present_proposed) = staged(Some(explicit_zero), &request);
    assert!(source_revision_present(&present_reply));
    assert_eq!(
        validate_publication(Some(absent_revision), &request, &present_proposed, true),
        Err(PreferenceError::Invalid(
            "settings document cannot change owner metadata"
        ))
    );

    let (absent_reply, absent_proposed) = staged(Some(absent_revision), &request);
    assert!(!source_revision_present(&absent_reply));
    assert_eq!(
        validate_publication(Some(explicit_zero), &request, &absent_proposed, false),
        Err(PreferenceError::Invalid(
            "settings document cannot change owner metadata"
        ))
    );
}

#[test]
fn owner_control_values_and_submitted_patch_are_checked_before_publish() {
    let original =
        r#"{"general":{"language":"en"},"_settings_revision":1,"_state_revisions":{"owner":1}}"#;
    let request = request("1", r#"{"general":{"language":"ja"}}"#);
    let (reply, proposed) = staged(Some(original), &request);
    assert!(source_revision_present(&reply));

    let changed_control = proposed.replace("\"owner\": 1", "\"owner\": 2");
    assert_eq!(
        validate_publication(Some(original), &request, &changed_control, true),
        Err(PreferenceError::Invalid(
            "settings document cannot change owner metadata"
        ))
    );
    let changed_patch = proposed.replace("\"language\": \"ja\"", "\"language\": \"en\"");
    assert_eq!(
        validate_publication(Some(original), &request, &changed_patch, true),
        Err(PreferenceError::Invalid("preferences proposal is invalid"))
    );
}

#[test]
fn stale_revision_is_reported_before_a_corrupt_target_section() {
    let document = r#"{"general":"broken","_settings_revision":5}"#;
    let stale = request("4", r#"{"general":{"language":"ja"}}"#);
    assert_eq!(
        stage_write(Some(document), &stale),
        Err(PreferenceError::Conflict)
    );

    let current = request("5", r#"{"general":{"language":"ja"}}"#);
    assert_eq!(
        stage_write(Some(document), &current),
        Err(PreferenceError::Corrupt(
            "frontend settings snapshot is corrupt"
        ))
    );
}

#[test]
fn request_field_policy_uses_exact_types_and_unicode_codepoint_limits() {
    let invalid_type = request("true", r#"{"general":{"language":1}}"#);
    assert_eq!(
        stage_write(None, &invalid_type),
        Err(PreferenceError::Invalid("preferences value is invalid"))
    );

    let unknown =
        r#"{"changes":{"general":{"language":"ja"}},"expected_revision":0,"approved":true}"#;
    assert_eq!(
        stage_write(None, unknown),
        Err(PreferenceError::Denied(
            "preferences write request is invalid"
        ))
    );

    let max_string = "🌙".repeat(PREFERENCE_STRING_LIMIT);
    let accepted = request(
        "0",
        &format!(r#"{{"general":{{"composer_placeholder":"{max_string}"}}}}"#),
    );
    assert!(stage_write(None, &accepted).is_ok());

    let too_long = "🌙".repeat(PREFERENCE_STRING_LIMIT + 1);
    let rejected = request(
        "0",
        &format!(r#"{{"general":{{"composer_placeholder":"{too_long}"}}}}"#),
    );
    assert_eq!(
        stage_write(None, &rejected),
        Err(PreferenceError::Invalid("preferences value is invalid"))
    );
}

#[test]
fn changed_fields_are_validated_before_expected_revision() {
    let invalid = r#"{"changes":{"general":{"language":1}},"expected_revision":true}"#;
    assert_eq!(
        stage_write(None, invalid),
        Err(PreferenceError::Invalid("preferences value is invalid"))
    );
}

#[test]
fn malformed_primary_is_corrupt_and_is_never_repaired_from_a_backup() {
    for document in [Some("{broken"), Some("[]"), Some("null")] {
        assert_eq!(
            stage_write(document, &request("0", r#"{"general":{"language":"ja"}}"#)),
            Err(PreferenceError::Corrupt(
                "frontend settings snapshot is corrupt"
            ))
        );
    }
}

#[test]
fn i_json_revision_boundary_is_typed_codec_after_earlier_checks() {
    let maximum = MAX_SAFE_JSON_INTEGER;
    let at_boundary =
        format!(r#"{{"general":{{"language":"en"}},"_settings_revision":{maximum}}}"#);
    let matching = request(maximum, r#"{"general":{"language":"ja"}}"#);
    assert_eq!(
        stage_write(Some(&at_boundary), &matching),
        Err(PreferenceError::Codec)
    );

    let stale = request("9007199254740990", r#"{"general":{"language":"ja"}}"#);
    assert_eq!(
        stage_write(Some(&at_boundary), &stale),
        Err(PreferenceError::Conflict)
    );

    let corrupt_target = format!(r#"{{"general":"bad","_settings_revision":{maximum}}}"#);
    assert_eq!(
        stage_write(Some(&corrupt_target), &matching),
        Err(PreferenceError::Corrupt(
            "frontend settings snapshot is corrupt"
        ))
    );
}

use super::*;
use ordered_python_compat::loads;

const PROFILE: &str = "profile-1";
const ORACLE: &str = include_str!("../../fixtures/legacy-get-presentation-oracle.json");

#[test]
fn matches_the_python_record_and_ignores_a_stored_receipt_sidecar() {
    let oracle = loads(ORACLE).unwrap();
    let document = oracle.get("document").unwrap().as_str().unwrap();
    let reply = loads(&get(PROFILE, Some(document), "selected").unwrap()).unwrap();
    assert_eq!(reply.get("owner_result"), oracle.get("owner_result"));
    assert_eq!(reply.get("presentation"), oracle.get("presentation"));
    assert_eq!(
        get("foreign-profile", Some(document), "selected"),
        Err(ReadError::DocumentProfile)
    );

    let mut owner = loads(oracle.get("owner_result").unwrap().as_str().unwrap()).unwrap();
    let foreign = project("different-source", &mut owner).unwrap();
    for message in foreign.get("messages").unwrap().as_array().unwrap() {
        let log = &message.get("tool_logs").unwrap().as_array().unwrap()[0];
        assert!(log.get("file_edit_receipt").is_none());
    }
}

#[test]
fn invalid_record_and_projection_overflow_keep_the_original_owner_reply() {
    for row in [
        r#"{"id":"selected","messages":[null]}"#.to_owned(),
        format!(
            r#"{{"id":"selected","messages":[],"body":"{}"}}"#,
            "a".repeat(legacy_read::MAX_BYTES / 2)
        ),
    ] {
        let document = format!(
            r#"{{"version":"rumi.conversation-store.v1","profile_id":"{PROFILE}","conversations":{{"selected":{row}}}}}"#
        );
        assert_eq!(
            get(PROFILE, Some(&document), "selected"),
            legacy_read::get(PROFILE, Some(&document), "selected")
        );
    }
}

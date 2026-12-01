use super::*;
use crate::legacy_read;
use ordered_python_compat::{PyValue, dumps_bounded, loads};
use saved_conversation_presentation::{OUTPUT_LIMIT, project};

const PROFILE: &str = "profile-1";
const LIST_DOCUMENT: &str = r#"{
    "version":"rumi.conversation-store.v1",
    "profile_id":"profile-1",
    "revision":18446744073709551618,
    "conversations":{
        "later":{"id":"other","model_reference":null},
        "earlier":{"id":"first","model_reference":"provider/model","model":"previous",
                   "metadata":{"score":-0.0}}
    }
}"#;

fn owner(reply: &str) -> String {
    loads(reply)
        .unwrap()
        .get("owner_result")
        .and_then(PyValue::as_str)
        .unwrap()
        .to_owned()
}

#[test]
fn presentation_wraps_the_exact_owner_snapshot_and_shared_dto() {
    let legacy_reply = legacy_read::list(PROFILE, Some(LIST_DOCUMENT)).unwrap();
    let presented_reply = list(PROFILE, Some(LIST_DOCUMENT)).unwrap();
    let owner_result = owner(&legacy_reply);
    let presented = loads(&presented_reply).unwrap();

    assert_eq!(
        presented.get("owner_result").and_then(PyValue::as_str),
        Some(owner_result.as_str())
    );
    let dto = presented
        .get("presentation")
        .and_then(PyValue::as_str)
        .unwrap();
    assert_eq!(dto, project(&owner_result).unwrap());
    let fields = loads(dto).unwrap().into_object().unwrap();
    assert_eq!(
        fields
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        vec!["conversations", "total", "store_revision"]
    );
}

#[test]
fn invalid_presentation_returns_the_legacy_reply_byte_for_byte() {
    let document = format!(
        r#"{{"version":"{}","profile_id":"{}","revision":7,"conversations":{{"bad":{{"id":17,"title":"legacy row"}}}}}}"#,
        crate::saved_model::STORE_VERSION,
        PROFILE,
    );
    let legacy_reply = legacy_read::list(PROFILE, Some(&document)).unwrap();

    assert_eq!(list(PROFILE, Some(&document)).unwrap(), legacy_reply);
}

#[test]
fn oversized_combined_wrapper_returns_the_legacy_reply_byte_for_byte() {
    let title = "x".repeat(530 * 1024);
    let document = format!(
        r#"{{"version":"{}","profile_id":"{}","revision":7,"conversations":{{"large":{{"id":"large","title":"{}"}}}}}}"#,
        crate::saved_model::STORE_VERSION,
        PROFILE,
        title,
    );
    let legacy_reply = legacy_read::list(PROFILE, Some(&document)).unwrap();
    assert!(legacy_reply.len() < OUTPUT_LIMIT);
    let snapshot = legacy_read::list_snapshot(PROFILE, Some(&document)).unwrap();
    let owner_result = legacy_read::encode_owner_snapshot(&snapshot).unwrap();
    let presentation = project_value(snapshot).unwrap();
    let oversized = PyValue::Object(vec![
        ("owner_result".to_owned(), PyValue::String(owner_result)),
        ("presentation".to_owned(), PyValue::String(presentation)),
    ]);
    assert!(dumps_bounded(&oversized, OUTPUT_LIMIT).is_err());

    assert_eq!(list(PROFILE, Some(&document)).unwrap(), legacy_reply);
}

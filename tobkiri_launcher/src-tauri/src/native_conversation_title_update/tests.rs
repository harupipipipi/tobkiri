use super::*;
use tobkiri_core::{AllocationError, AllocationRequest};

struct Budget;
impl AllocationBudget for Budget {
    fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
        Ok(())
    }
    fn release(&self, _: u64) {}
}

#[test]
fn conversation_title_request_preserves_wide_revision_and_arbitrary_json_title() {
    for title in [
        r#"{"n":-0.0,"wide":123456789012345678901234567890}"#,
        "null",
        "false",
        "[1,2]",
        "42",
        r#""title""#,
    ] {
        let raw = format!(
            r#" {{"conversation_id":"conv\u0065rsation","expected_conversation_revision":123456789012345678901234567890,"patch":{{"title":{title}}}}} "#
        );
        assert_eq!(decode(raw.as_bytes()).unwrap().request, raw);
    }
    let raw = br#"{"conversation_id":"c","expected_conversation_revision":-123456789012345678901234567890,"patch":{"title":null}}"#;
    assert_eq!(decode(raw).unwrap().request.as_bytes(), raw);
}

#[test]
fn conversation_title_request_is_closed_and_never_coerces_revision() {
    for raw in [
        r#"["c",1,{"title":"x"}]"#,
        r#"{"conversation_id":1,"expected_conversation_revision":1,"patch":{"title":"x"}}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":true,"patch":{"title":"x"}}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1.0,"patch":{"title":"x"}}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1e0,"patch":{"title":"x"}}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1,"patch":["x"]}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1,"patch":{"title":"x","parent_conversation_id":"p"}}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1,"patch":{"title":"x"},"profile":"p"}"#,
        r#"{"conversation_id":"c","expected_conversation_revision":1,"patch":{"title":"x","title":"y"}}"#,
    ] {
        assert!(decode(raw.as_bytes()).is_err(), "{raw}");
    }
}

#[test]
fn conversation_title_replacement_retains_original_owner_and_document_bytes() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget);
    let owner = r#"{ "action":"updated", "conversation":{"id":"c","title":-0.0,"conversation_revision":123456789012345678901234567890},"store_revision":123456789012345678901234567891 }"#;
    let document =
        r#"{"revision": 123456789012345678901234567891, "conversations": {"c": {"title": -0.0}}}"#;
    let outer = serde_json::json!({"owner_result":owner,"next_document":document});
    let staged = CoreValue::parse_guest(&serde_json::to_vec(&outer).unwrap(), &budget).unwrap();
    let reply = replacement(staged, &budget).unwrap();
    assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
    assert_eq!(reply.document.unwrap().as_bytes(), document.as_bytes());
    assert!(!document.ends_with('\n'));
}

#[test]
fn conversation_title_replacement_rejects_unclosed_or_malformed_guest_proposals() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget);
    let owner = r#"{"action":"updated","conversation":{},"store_revision":1}"#;
    for staged in [
        serde_json::json!({"owner_result":owner,"next_document":"{}","extra":true}),
        serde_json::json!({"owner_result":owner,"next_document":null}),
        serde_json::json!({"owner_result":owner,"next_document":"{} {}"}),
        serde_json::json!({"owner_result":owner,"next_document":"[]"}),
        serde_json::json!({"owner_result":r#"{"action":"saved","conversation":{},"store_revision":1}"#,"next_document":"{}"}),
        serde_json::json!({"owner_result":r#"{"action":"updated","conversation":{},"store_revision":1.0}"#,"next_document":"{}"}),
        serde_json::json!({"owner_result":r#"{"action":"updated","conversation":{},"store_revision":1,"extra":true}"#,"next_document":"{}"}),
        serde_json::json!({"owner_result":r#"["updated",{},1]"#,"next_document":"{}"}),
    ] {
        let value = CoreValue::parse_guest(&serde_json::to_vec(&staged).unwrap(), &budget).unwrap();
        assert!(replacement(value, &budget).is_err());
    }
}

#[test]
fn conversation_title_preclock_selection_is_only_direct_missing_or_oversize_snapshot() {
    assert!(check_document_capacity(Some(br#"{"revision":1}"#), b"null").is_ok());
    let raw_large = b"x".repeat(INPUT_LIMIT);
    let escaped_large = b"\\".repeat(600_000);
    for snapshot in [
        None,
        Some(raw_large.as_slice()),
        Some(escaped_large.as_slice()),
    ] {
        assert!(check_document_capacity(snapshot, b"null")
            .unwrap_err()
            .is::<PreclockOwnerRequired>());
    }
    assert!(
        before_stage_read_error(NativeArtifactError::ConversationLimitBeforePublish)
            .is::<PreclockOwnerRequired>()
    );
    for error in [
        NativeArtifactError::Denied,
        NativeArtifactError::ProviderRegistryLimitBeforePublish,
    ] {
        assert!(!before_stage_read_error(error).is::<PreclockOwnerRequired>());
    }
    // Funded input capacity is a hard error, never compatibility after selection.
    assert!(!decode(&vec![b' '; INPUT_LIMIT + 1])
        .err()
        .unwrap()
        .is::<PreclockOwnerRequired>());
}

#[test]
fn conversation_title_preclock_reserves_both_snapshot_and_requested_title_copies() {
    let fixed = proposal_reservation(b"", b"").unwrap();
    let available = REPLY_LIMIT - fixed;
    let fits = vec![b'x'; available / 2];
    assert!(check_document_capacity(Some(&fits), b"").is_ok());
    let over = vec![b'x'; available / 2 + 1];
    assert!(check_document_capacity(Some(&over), b"")
        .unwrap_err()
        .is::<PreclockOwnerRequired>());
    assert!(check_document_capacity(Some(b""), &fits).is_ok());
    assert!(check_document_capacity(Some(b""), &over)
        .unwrap_err()
        .is::<PreclockOwnerRequired>());
    let escaped = vec![b'\\'; available / 4];
    assert!(check_document_capacity(Some(&escaped), b"").is_ok());
    let escaped_over = vec![b'\\'; available / 4 + 1];
    assert!(check_document_capacity(Some(&escaped_over), b"")
        .unwrap_err()
        .is::<PreclockOwnerRequired>());
}

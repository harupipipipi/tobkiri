use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use tobkiri_core::{AllocationError, AllocationRequest};

#[derive(Default)]
struct Budget(AtomicU64);
impl AllocationBudget for Budget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        self.0.fetch_add(request.bytes, Ordering::SeqCst);
        Ok(())
    }
    fn release(&self, bytes: u64) {
        self.0.fetch_sub(bytes, Ordering::SeqCst);
    }
}

#[test]
fn remote_provider_publication_body_borrows_numbers_and_accounts_for_the_decoded_handle() {
    let tracked = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = tracked.clone();
    for expected in [
        "true",
        "1.0000000000000001",
        "-0.0",
        "9007199254740993",
        "1e309",
    ] {
        let record = r#"{"public_number":9007199254740993,"fraction":-0.0}"#;
        let input = format!(r#"{{"prepared_record":{record},"credential_handle":"credential:\u96ea","expected_revision":{expected}}}"#).into_bytes();
        let payload = decode(&input, &budget).unwrap();
        assert_eq!(payload.prepared_record, record);
        assert_eq!(payload.expected_revision, expected);
        assert_eq!(payload.credential_handle.as_str(), Some("credential:雪"));
        for raw in [payload.prepared_record, payload.expected_revision] {
            assert!(
                (input.as_ptr() as usize..input.as_ptr() as usize + input.len())
                    .contains(&(raw.as_ptr() as usize))
            );
        }
        assert!(tracked.0.load(Ordering::SeqCst) > 0);
        drop(payload);
        assert_eq!(tracked.0.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn remote_provider_publication_body_is_closed_and_never_accepts_keys_or_documents() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget::default());
    for input in [
        r#"{}"#,
        r#"[{},{},0]"#,
        r#"{"prepared_record":[],"credential_handle":"credential:x","expected_revision":0}"#,
        r#"{"prepared_record":{},"credential_handle":{},"expected_revision":0}"#,
        r#"{"prepared_record":{},"credential_handle":null,"expected_revision":0}"#,
        r#"{"prepared_record":{},"credential_handle":"credential:x"}"#,
        r#"{"prepared_record":{},"credential_handle":"credential:x","expected_revision":0,"expected_revision":1}"#,
    ] {
        assert!(decode(input.as_bytes(), &budget).is_err(), "{input}");
    }
    for key in [
        "key_value",
        "request",
        "document",
        "path",
        "approved",
        "apply",
        "commit",
    ] {
        let input = format!(
            r#"{{"prepared_record":{{}},"credential_handle":"credential:x","expected_revision":0,"{key}":{{}}}}"#
        );
        assert!(decode(input.as_bytes(), &budget).is_err(), "{key}");
    }
}

#[test]
fn remote_provider_publication_body_keeps_the_existing_one_mebibyte_boundary() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget::default());
    let envelope = |padding: &str| {
        format!(
            r#"{{"prepared_record":{{"padding":"{padding}"}},"credential_handle":"credential:x","expected_revision":0}}"#
        )
    };
    let overhead = envelope("").len();
    let input = envelope(&"a".repeat(INPUT_LIMIT - overhead));
    assert_eq!(input.len(), INPUT_LIMIT);
    assert!(decode(input.as_bytes(), &budget).is_ok());
    let over = envelope(&"a".repeat(INPUT_LIMIT + 1 - overhead));
    assert!(matches!(
        decode(over.as_bytes(), &budget)
            .err()
            .unwrap()
            .downcast_ref(),
        Some(Capacity)
    ));
}

#[test]
fn remote_provider_publication_escaped_snapshot_selects_owner_before_stage_or_clock() {
    let document = format!(r#"{{"fixture":"{}"}}"#, "\\\\".repeat(300_000));
    assert!(document.len() > 600_000 && document.len() < INPUT_LIMIT);
    let stage_calls = AtomicU64::new(0);
    let clock_calls = AtomicU64::new(0);
    let stage = || -> Result<()> {
        check_document_capacity(Some(document.as_bytes()))?;
        stage_calls.fetch_add(1, Ordering::SeqCst);
        clock_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    assert!(stage().unwrap_err().is::<PreclockOwnerRequired>());
    assert_eq!(stage_calls.load(Ordering::SeqCst), 0);
    assert_eq!(clock_calls.load(Ordering::SeqCst), 0);
    assert!(check_document_capacity(Some(r#"{"small":"\n雪"}"#.as_bytes())).is_ok());
    assert!(check_document_capacity(None).is_ok());
}

#[test]
fn remote_provider_publication_preflight_counts_the_existing_complete_escaped_carrier() {
    let sample = "quote\" slash\\ newline\n tab\t nul\0 雪";
    let quoted = serde_json::to_vec(sample).unwrap();
    let expected = PROPOSAL_PREFIX.len() + quoted.len() + PROPOSAL_SUFFIX.len();
    assert!(expected < INPUT_LIMIT);
    assert!(check_document_capacity(Some(sample.as_bytes())).is_ok());
    let remaining = INPUT_LIMIT - PROPOSAL_PREFIX.len() - PROPOSAL_SUFFIX.len() - 2;
    assert!(check_document_capacity(Some(&vec![b'a'; remaining])).is_ok());
    assert!(check_document_capacity(Some(&vec![b'a'; remaining + 1]))
        .unwrap_err()
        .is::<PreclockOwnerRequired>());
}

#[test]
fn remote_provider_publication_replacement_is_local_opaque_and_requires_owner_save_result() {
    let tracked = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = tracked.clone();
    let document = "{\n  \"number\": 9007199254740993, \"fraction\": -0.0\n}\n";
    let staged = serde_json::to_vec(&serde_json::json!({
        "owner_result":r#"{"action":"saved","provider":{},"store_revision":9007199254740993}"#,
        "document":document
    }))
    .unwrap();
    let parsed = CoreValue::parse_guest(&staged, &budget).unwrap();
    let output = replacement(parsed, &budget).unwrap();
    assert_eq!(output.as_bytes(), document.as_bytes());
    drop(output);
    assert_eq!(tracked.0.load(Ordering::SeqCst), 0);
    for value in [
        serde_json::json!({"owner_result":"{}","document":document}),
        serde_json::json!({"owner_result":r#"{"action":"deleted","provider":{},"store_revision":1}"#,"document":document}),
        serde_json::json!({"owner_result":r#"{"action":"saved","provider":{},"store_revision":1}"#,"document":"{}"}),
        serde_json::json!({"owner_result":r#"{"action":"saved","provider":{},"store_revision":1}"#,"document":document,"publish":true}),
    ] {
        assert!(replacement(
            CoreValue::parse_guest(&serde_json::to_vec(&value).unwrap(), &budget).unwrap(),
            &budget
        )
        .is_err());
    }
    assert_eq!(SAVED, br#"{"saved":true}"#);
}

#[test]
fn remote_provider_publication_only_direct_pre_stage_read_quota_is_compatibility() {
    assert!(
        before_stage_read_error(NativeArtifactError::ProviderRegistryLimitBeforePublish)
            .is::<PreclockOwnerRequired>()
    );
    for error in [
        NativeArtifactError::Denied,
        NativeArtifactError::TooLarge,
        NativeArtifactError::ModelRegistryLimitBeforePublish,
    ] {
        assert!(!before_stage_read_error(error).is::<PreclockOwnerRequired>());
    }
}

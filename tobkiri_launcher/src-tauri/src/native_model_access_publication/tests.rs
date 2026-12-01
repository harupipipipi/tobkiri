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
fn funded_model_access_input_retains_the_original_policy_and_revision() {
    let payload = decode(
        br#"{"provider_instance_id":"provider.local.fixture","policy":{"wide":123456789012345678901234567890,"float":-0.0},"expected_revision":1}"#,
    )
    .unwrap();
    assert_eq!(payload.provider_instance_id, "provider.local.fixture");
    assert_eq!(payload.expected_revision, "1");
    assert_eq!(
        payload.policy,
        r#"{"wide":123456789012345678901234567890,"float":-0.0}"#
    );
    for bad in [
        r#"["provider.local.fixture",{},1]"#,
        r#"{"provider_instance_id":"p","policy":[],"expected_revision":1}"#,
        r#"{"provider_instance_id":"p","policy":{},"expected_revision":1,"key_value":"synthetic"}"#,
        r#"{"provider_instance_id":"p","policy":{},"policy":{},"expected_revision":1}"#,
    ] {
        assert!(decode(bad.as_bytes()).is_err());
    }
}

#[test]
fn model_access_reply_requires_its_policy_owner_and_preserves_raw_revision() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget);
    let document = "{\"revision\": 2.0, \"untouched\": 123456789012345678901234567890}\n";
    for revision in ["2.0", "2", "9007199254740992.0"] {
        let owner = format!(
            r#"{{"provider_instance_id":"p","profile_id":"defaults","model_access":{{"float":-0.0}},"store_revision":{revision}}}"#
        );
        let proposal = serde_json::json!({ "owner_result": owner, "document": document });
        let staged =
            CoreValue::parse_guest(&serde_json::to_vec(&proposal).unwrap(), &budget).unwrap();
        assert!(replacement(staged.clone(), "elsewhere", "p", &budget).is_err());
        assert!(replacement(staged.clone(), "defaults", "another", &budget).is_err());
        let reply = replacement(staged, "defaults", "p", &budget).unwrap();
        assert_eq!(reply.wire.as_bytes(), owner.as_bytes());
        assert_eq!(reply.document.unwrap().as_bytes(), document.as_bytes());
    }
    for owner in [
        r#"["p","defaults",{},2]"#,
        r#"{"provider_instance_id":"p","profile_id":"defaults","model_access":{},"store_revision":true}"#,
        r#"{"provider_instance_id":"p","profile_id":"defaults","model_access":{},"store_revision":"2"}"#,
        r#"{"provider_instance_id":"p","profile_id":"defaults","model_access":[],"store_revision":2}"#,
        r#"{"saved":true}"#,
    ] {
        assert!(validate_owner_result(owner.as_bytes()).is_err());
    }
}

#[test]
fn model_access_preclock_owner_tag_only_covers_the_direct_observation_bound() {
    let payload =
        decode(br#"{"provider_instance_id":"p","policy":{},"expected_revision":1}"#).unwrap();
    assert!(check_document_capacity(None, "defaults", &payload).is_ok());
    assert!(check_document_capacity(Some(b"{}\n"), "defaults", &payload).is_ok());
    let escaped = vec![b'\\'; REPLY_LIMIT / 2];
    assert!(
        check_document_capacity(Some(&escaped), "defaults", &payload)
            .unwrap_err()
            .is::<PreclockOwnerRequired>()
    );
    assert!(
        before_stage_read_error(NativeArtifactError::ProviderRegistryLimitBeforePublish)
            .is::<PreclockOwnerRequired>()
    );
    assert!(!before_stage_read_error(NativeArtifactError::Denied).is::<PreclockOwnerRequired>());
}

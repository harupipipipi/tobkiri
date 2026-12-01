use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use tobkiri_core::AllocationRequest;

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

fn body() -> serde_json::Value {
    serde_json::json!({
        "request": {
            "connection_name": "remote",
            "protocol": "anthropic",
            "endpoint": "https://example.test/v1/",
        },
        "request_digest": format!("sha256:{}", "a".repeat(64)),
    })
}

#[test]
fn public_provider_decode_translates_only_the_closed_record_and_retains_exact_digest() {
    let tracked = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = tracked.clone();
    let mut input = body();
    input["request"]["display_name"] = serde_json::json!(" 日本語 🌱 ");
    input["request"]["capabilities"] = serde_json::json!(["ai.stream", "ai.generate"]);
    let (request, digest) = decode(&serde_json::to_vec(&input).unwrap(), &budget).unwrap();
    let translated: serde_json::Value =
        serde_json::from_slice(request.encode_guest(&budget).unwrap().as_bytes()).unwrap();
    assert_eq!(
        translated,
        serde_json::json!({
            "connection-name": "remote",
            "protocol": "anthropic",
            "endpoint": "https://example.test/v1/",
            "catalog-provider-id": null,
            "display-name": " 日本語 🌱 ",
            "capabilities": ["ai.stream", "ai.generate"],
        })
    );
    assert_eq!(digest.as_str(), input["request_digest"].as_str());
    assert!(tracked.0.load(Ordering::SeqCst) > 0);
    drop(request);
    drop(digest);
    assert_eq!(tracked.0.load(Ordering::SeqCst), 0);
}

#[test]
fn public_provider_decode_rejects_credentials_commit_fields_null_options_and_local_protocol() {
    let tracked = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = tracked.clone();
    for name in [
        "key",
        "key_value",
        "key-value",
        "credential_handle",
        "apply",
        "approved",
    ] {
        let mut input = body();
        input["request"][name] = serde_json::json!("private-fixture");
        assert!(decode(&serde_json::to_vec(&input).unwrap(), &budget).is_err());
        let mut input = body();
        input[name] = serde_json::json!("private-fixture");
        assert!(decode(&serde_json::to_vec(&input).unwrap(), &budget).is_err());
    }
    for name in ["catalog_provider_id", "display_name", "capabilities"] {
        let mut input = body();
        input["request"][name] = serde_json::Value::Null;
        assert!(decode(&serde_json::to_vec(&input).unwrap(), &budget).is_err());
    }
    for protocol in ["local-openai-compatible", "openai", "Anthropic"] {
        let mut input = body();
        input["request"]["protocol"] = serde_json::json!(protocol);
        assert!(decode(&serde_json::to_vec(&input).unwrap(), &budget).is_err());
    }
    assert_eq!(tracked.0.load(Ordering::SeqCst), 0);
}

#[test]
fn public_provider_decode_refuses_duplicate_fields_and_invalid_original_digest() {
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget::default());
    let input = serde_json::to_string(&body()).unwrap();
    for original in [
        input.replacen("\"request\":", "\"request\":{},\"request\":", 1),
        input.replacen(
            "\"protocol\":",
            "\"protocol\":\"anthropic\",\"protocol\":",
            1,
        ),
    ] {
        assert!(decode(original.as_bytes(), &budget).is_err());
    }
    for digest in [
        "sha256:ABC",
        "sha256:",
        "",
        "sha256:fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffF",
    ] {
        let mut input = body();
        input["request_digest"] = serde_json::json!(digest);
        assert!(decode(&serde_json::to_vec(&input).unwrap(), &budget).is_err());
    }
    for input in [b"".as_slice(), b"null", b"[]", b"{}"] {
        assert!(decode(input, &budget).is_err());
    }
}

#[test]
fn public_provider_decode_respects_original_size_and_allocation_account() {
    struct Denied;
    impl AllocationBudget for Denied {
        fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
            Err(AllocationError::Unavailable)
        }
        fn release(&self, bytes: u64) {
            assert_eq!(bytes, 0, "a denied reservation must not be released");
        }
    }
    let budget: Arc<dyn AllocationBudget> = Arc::new(Denied);
    let error = decode(&serde_json::to_vec(&body()).unwrap(), &budget)
        .err()
        .unwrap();
    assert!(error.is::<AllocationError>());
    let budget: Arc<dyn AllocationBudget> = Arc::new(Budget::default());
    let input = vec![b' '; INPUT_LIMIT + 1];
    let error = decode(&input, &budget).err().unwrap();
    assert!(matches!(error.downcast_ref(), Some(Capacity)));
}

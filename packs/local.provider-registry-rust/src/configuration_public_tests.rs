use super::*;
use crate::state::{object, put, text};
use ordered_python_compat::{dumps, loads};
use sha2::{Digest as _, Sha256};
use std::{path::Path, process::Command};

const FIXTURE: &[u8] = include_bytes!("../evidence/public-configuration-prepare-python.json");
const FIXTURE_SHA256: &str = "e5d4db80369e318f161f3a9e0f903befdb7495dcc59d0b6cde814925767abab1";
const CAPTURE_COMMIT: &str = "4a4b95ad8c3628eba0bf29022dffdc55c53258b3";
const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Observations {
    documents: std::vec::IntoIter<Option<PyValue>>,
    reads: usize,
}

impl DocumentStore for Observations {
    fn read(&mut self) -> SourceResult<Option<PyValue>> {
        self.reads += 1;
        Ok(self
            .documents
            .next()
            .expect("unexpected additional Registry read"))
    }

    fn write(&mut self, _document: &PyValue) -> SourceResult<()> {
        panic!("public preparation must not write")
    }
}

struct NoClock;
impl Clock for NoClock {
    fn now(&mut self) -> SourceResult<String> {
        panic!("public preparation must not sample a mutation clock")
    }
}

fn registry(documents: Vec<Option<PyValue>>) -> Registry<Observations, NoClock> {
    Registry::new(
        &text("defaults"),
        Observations {
            documents: documents.into_iter(),
            reads: 0,
        },
        NoClock,
    )
    .unwrap()
}

fn public_request() -> PyValue {
    object([
        ("connection_name", text("fixture")),
        ("protocol", text("openai-compatible")),
        ("endpoint", text("https://provider.example/v1")),
    ])
}

fn assert_captured_source(root: &Path, source: &serde_json::Value, historical: bool) {
    let path = source["path"].as_str().unwrap();
    assert!(path.starts_with("tobkiri_runtime/") || path.starts_with("tools/quality/"));
    assert!(!path.split('/').any(|part| part == ".."));
    let digest = source["sha256"].as_str().unwrap();
    let matches = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes)) == digest;
    let current = std::fs::read(root.join(path)).unwrap();
    if matches(&current) {
        return;
    }
    assert!(historical, "producer changed: {path}");
    let captured = Command::new("git")
        .current_dir(root)
        .args([
            "--no-replace-objects",
            "cat-file",
            "blob",
            &format!("{CAPTURE_COMMIT}:{path}"),
        ])
        .output()
        .unwrap();
    assert!(captured.status.success(), "missing original source: {path}");
    assert!(matches(&captured.stdout), "original source changed: {path}");
}

#[test]
fn public_plans_match_original_python_with_exact_digest_order_and_live_reads() {
    assert_eq!(format!("{:x}", Sha256::digest(FIXTURE)), FIXTURE_SHA256);
    let fixture: serde_json::Value = serde_json::from_slice(FIXTURE).unwrap();
    assert_eq!(
        fixture["schema"],
        "io.tobkiri.original-provider-public-prepare.v1"
    );
    assert_eq!(fixture["capture_commit"], CAPTURE_COMMIT);
    assert_eq!(fixture["interpreter"]["implementation"], "cpython");
    assert_eq!(fixture["network_attempts"], serde_json::json!([]));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sources = fixture["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 381);
    for source in sources {
        assert_captured_source(&root, source, true);
    }
    assert_captured_source(&root, &fixture["producer"], false);
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 20);
    assert_eq!(cases[0]["public_request"], cases[1]["public_request"]);
    assert_ne!(cases[0]["request_digest"], cases[1]["request_digest"]);
    let mut successes = 0;
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let request = loads(&case["public_request"].to_string()).unwrap();
        assert!(request.get("key_value").is_none(), "{id}");
        let documents = case["documents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|document| (!document.is_null()).then(|| loads(&document.to_string()).unwrap()))
            .collect();
        let mut owner = registry(documents);
        let outcome = prepare_public_configuration(
            &mut owner,
            &request,
            case["request_digest"].as_str().unwrap(),
        );
        if let Some(expected) = case["result_json"].as_str() {
            let plan = outcome.unwrap_or_else(|error| panic!("{id}: {error}"));
            assert_eq!(dumps(&plan).unwrap(), expected, "{id}");
            assert_eq!(
                plan.get("request_digest").and_then(PyValue::as_str),
                case["request_digest"].as_str(),
                "{id}"
            );
            assert!(plan.get("generation_budget").is_none(), "{id}");
            successes += 1;
        } else {
            let error = outcome.expect_err(id);
            assert_eq!(
                error.exception_class,
                case["error"]["class"].as_str().unwrap(),
                "{id}"
            );
            assert_eq!(
                error.message,
                case["error"]["message"].as_str().unwrap(),
                "{id}"
            );
        }
        assert_eq!(
            owner.store().reads,
            case["reads"].as_u64().unwrap() as usize,
            "{id}"
        );
        assert_eq!(case["owner_writes"], 0, "{id}");
    }
    assert_eq!(successes, 11);
}

#[test]
fn invalid_public_requests_and_digests_are_rejected_before_owner_observation() {
    let mut requests = vec![PyValue::Null];
    for (field, value) in [
        ("key_value", text("never-accepted")),
        ("profile_id", text("foreign")),
        ("approved", PyValue::Bool(true)),
        ("protocol", text("local-openai-compatible")),
        ("connection_name", text("bad/name")),
        ("endpoint", text("http://provider.example/v1")),
        ("endpoint", text("https://user@provider.example/v1")),
        ("display_name", text("\u{85}\u{3000}")),
        ("catalog_provider_id", text("bad/name")),
        (
            "capabilities",
            PyValue::Array(vec![text("ai.stream"), text("ai.stream")]),
        ),
        ("capabilities", PyValue::Array(vec![])),
    ] {
        let mut request = public_request();
        put(&mut request, field, value);
        requests.push(request);
    }
    let mut duplicate = public_request();
    let PyValue::Object(fields) = &mut duplicate else {
        unreachable!()
    };
    fields.push(("connection_name".into(), text("fixture")));
    requests.push(duplicate);
    let mut missing = public_request();
    crate::state::remove(&mut missing, "endpoint");
    requests.push(missing);
    let mut anthropic_audio = public_request();
    put(&mut anthropic_audio, "protocol", text("anthropic"));
    put(
        &mut anthropic_audio,
        "capabilities",
        PyValue::Array(vec![text("ai.audio.speech")]),
    );
    requests.push(anthropic_audio);
    for request in requests {
        let mut owner = registry(vec![]);
        assert!(prepare_public_configuration(&mut owner, &request, DIGEST).is_err());
        assert_eq!(owner.store().reads, 0);
    }
    for digest in [
        "",
        "sha256:0",
        "SHA256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "sha256:ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
    ] {
        let mut owner = registry(vec![]);
        let error =
            prepare_public_configuration(&mut owner, &public_request(), digest).unwrap_err();
        assert_eq!(error.message, "provider request digest is invalid");
        assert_eq!(owner.store().reads, 0);
    }
}

#[test]
fn public_digest_is_preserved_as_inert_data_without_reconstruction() {
    let mut owner = registry(vec![None, None]);
    let plan = prepare_public_configuration(&mut owner, &public_request(), DIGEST).unwrap();
    assert_eq!(plan.get("request_digest"), Some(&text(DIGEST)));
    assert_eq!(owner.store().reads, 2);
}

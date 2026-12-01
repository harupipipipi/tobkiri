use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{MAX_FRAME_BYTES, MAX_TEXT_BYTES, prepare_inspection, project_result};

const LEGACY_CASES: &str =
    include_str!("../../../crates/tobkiri-e2e/tests/media_inspect/legacy-cases.json");

#[test]
fn matches_small_legacy_prepare_and_projection_cases() {
    let fixture: Value = serde_json::from_str(LEGACY_CASES).expect("valid oracle fixture");
    for case in fixture["cases"].as_array().expect("cases array") {
        let Some(input) = case["input"].as_str() else {
            continue;
        };
        let actual = match case["operation"].as_str() {
            Some("prepare-inspection") => prepare_inspection(input).ok(),
            Some("project-result") => project_result(input).ok(),
            _ => panic!("unknown oracle operation"),
        };
        let expected = case["expected"].as_str().map(str::to_owned);
        assert_eq!(actual, expected, "case {}", case["name"]);
    }
}

#[test]
fn projects_a_full_four_mib_text_document_with_exact_bytes() {
    let fixture: Value = serde_json::from_str(LEGACY_CASES).expect("valid oracle fixture");
    let case = fixture["cases"]
        .as_array()
        .expect("cases array")
        .iter()
        .find(|case| case["name"] == "full-four-mib-document")
        .expect("full-document fixture");
    let expected = case["expected_sha256"]
        .as_str()
        .expect("document output digest");
    let input = format!(
        "{{\"request\":{{\"name\":\"document.parse\",\"path\":\"full.txt\",\"workspace_id\":\"workspace\"}},\"file\":{{\"content\":\"{}\",\"size\":{MAX_TEXT_BYTES}}}}}",
        "x".repeat(MAX_TEXT_BYTES),
    );
    let output = project_result(&input).expect("full document projection");
    let actual = format!("{:x}", Sha256::digest(output.as_bytes()));
    assert_eq!(actual, expected);
}

#[test]
fn rejects_authority_fields_and_frames_over_the_declared_limit() {
    let with_binding =
        r#"{"name":"document.parse","path":"a.txt","workspace_id":"w","_workspace_binding":{}}"#;
    assert!(prepare_inspection(with_binding).is_err());

    let oversized = " ".repeat(MAX_FRAME_BYTES + 1);
    assert!(matches!(
        prepare_inspection(&oversized),
        Err(super::InspectError::LimitExceeded)
    ));
}

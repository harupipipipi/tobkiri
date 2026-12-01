use super::*;
use serde_json::{Value, json};

#[test]
fn sealed_classifier_matches_original_frozen_cases() {
    let fixtures = include_str!("../../local.shell-policy-python/tests/inspection.json");
    assert_eq!(
        format!("{:x}", Sha256::digest(fixtures.as_bytes())),
        "504e542a6e4cec983e402753db7a3bf93a96f394b69400249d353d1e7442edd5",
    );
    let document: Value = serde_json::from_str(fixtures).unwrap();
    let cases = document["cases"].as_array().unwrap();
    let mut classifications = 0;
    for (index, case) in cases.iter().enumerate() {
        if case["input"]["operation"] != "classify" {
            continue;
        }
        classifications += 1;
        let mut payload = case["input"]["payload"].clone();
        payload["operation"] = json!("classify");
        let result = invoke(OPERATION, &payload.to_string());
        if let Some(expected) = case["expect"].get("ok") {
            let actual: Value = serde_json::from_str(&result.unwrap()).unwrap();
            assert_eq!(&actual, expected, "frozen case {index}");
        } else {
            assert_eq!(case["expect"]["error_class"], "ValueError");
            assert_eq!(result, Err(Error::MissingCommand), "frozen case {index}");
        }
    }
    assert_eq!(classifications, 87);
}

#[test]
fn signed_entry_rejects_tokenization_wrong_targets_and_bad_payloads() {
    assert_eq!(
        invoke(OPERATION, r#"{"operation":"tokenize","command":"pwd"}"#),
        Err(Error::Operation)
    );
    assert_eq!(
        invoke(
            "shell.execute",
            r#"{"operation":"classify","command":"pwd"}"#
        ),
        Err(Error::Operation)
    );
    assert_eq!(invoke(OPERATION, r#"[]"#), Err(Error::Payload));
    assert_eq!(
        invoke(OPERATION, &" ".repeat(INPUT_LIMIT + 1)),
        Err(Error::Payload)
    );
}

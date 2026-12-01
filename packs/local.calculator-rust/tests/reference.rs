use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, process::Command};
use tobkiri_pack_calculator_rust::{CalculatorError, evaluate, invoke, validate};

#[test]
fn exact_tool_document_and_validation_failures() {
    let valid = json!({
        "tool_id":"calculator",
        "tool_call_id":"call/1",
        "arguments":{"expression":" 2 ** 3 "}
    });
    let actual: Value = serde_json::from_str(&invoke(&valid.to_string()).unwrap()).unwrap();
    assert_eq!(
        actual,
        json!({"result":"Calculated:  2 ** 3  = 8","is_error":false,"widget":null}),
    );
    for expression in [json!("1 / 0"), json!(true), json!(null)] {
        let mut request = valid.clone();
        let expected = expression
            .as_str()
            .map(|text| validate(text).unwrap_err())
            .unwrap_or(CalculatorError::BoundedText);
        request["arguments"]["expression"] = expression;
        let actual: Value = serde_json::from_str(&invoke(&request.to_string()).unwrap()).unwrap();
        assert_eq!(
            actual,
            json!({"result":expected.to_string(),"is_error":true,"widget":null}),
        );
    }
    for invalid in [
        r#"{"tool_id":"calculator","tool_call_id":"","arguments":{"expression":"1"}}"#,
        r#"{"tool_id":"calculator","tool_call_id":"a","arguments":{"expression":"1","path":"/"}}"#,
        r#"{"tool_id":"calculator","tool_id":"calculator","tool_call_id":"a","arguments":{"expression":"1"}}"#,
        r#"{"tool_id":"other","tool_call_id":"a","arguments":{"expression":"1"}}"#,
        r#"{"tool_id":"calculator","tool_call_id":"a","arguments":{"expression":"1"},"approved":true}"#,
    ] {
        assert_eq!(invoke(invalid), Err(CalculatorError::InvalidPayload));
    }
}

#[derive(Deserialize)]
struct ReferenceCase {
    expression: String,
    value: Option<String>,
    error: Option<String>,
}

#[test]
#[ignore = "requires an explicit CPython interpreter for the original reference"]
fn original_calculator_matches_rust() {
    let python = std::env::var_os("TOBKIRI_CALCULATOR_ORACLE_PYTHON")
        .expect("set TOBKIRI_CALCULATOR_ORACLE_PYTHON");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/export_reference.py");
    let reference = Command::new(python)
        .args(["-I", "-S", "-B"])
        .arg(source)
        .env_clear()
        .output()
        .unwrap();
    assert!(
        reference.status.success(),
        "{}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let cases: Vec<ReferenceCase> = serde_json::from_slice(&reference.stdout).unwrap();
    assert!(cases.len() >= 250);
    let mut failures = Vec::new();
    for ReferenceCase {
        expression,
        value,
        error,
    } in cases
    {
        let actual = evaluate(&expression).map_err(|error| error.to_string());
        let expected = match (value, error) {
            (Some(value), None) => Ok(value),
            (None, Some(error)) => Err(error),
            _ => panic!("invalid reference case"),
        };
        if actual != expected {
            failures.push(format!(
                "{expression:?}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

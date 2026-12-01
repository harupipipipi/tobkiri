use super::*;
use serde_json::json;
use std::{path::Path, process::Command};

#[test]
fn strict_wire_rejects_duplicates_extra_fields_and_unbounded_data() {
    for document in [
        r#"{"request":{},"request":{}}"#,
        r#"{"request":{"n":1.2}}"#,
        r#"{"request":{"n":9007199254740992}}"#,
        r#"{"request":{},"_session_id":"injected"}"#,
        r#"{"request":{},"state":{},"outcome":{}}"#,
    ] {
        assert!(
            matches!(advance(document), Err(Error::Invalid(_))),
            "{document}"
        );
    }
    assert_eq!(advance(&" ".repeat(STATE_LIMIT + 1)), Err(Error::Capacity));
    assert_eq!(
        advance(r#"{"request":{},"_session_id":"injected"}"#),
        Err(Error::Invalid("invalid saved conversation ABI payload")),
    );
}

#[test]
fn messages_envelope_uses_the_shared_workflow_assembler() {
    let payload = json!({
        "conversation": {
            "current_node_id": "user-1",
            "messages": [{
                "id": "user-1",
                "role": "user",
                "status": "complete",
                "content": "hello",
            }],
        },
        "system_prompt": null,
    });
    let envelope = json!({"messages": payload});
    let input = serde_json::to_string(&envelope).unwrap();
    let pure_input = serde_json::to_string(&payload).unwrap();

    let expected = tobkiri_pack_saved_messages::build(&pure_input).unwrap();
    assert_eq!(advance(&input).as_deref(), Ok(expected.as_str()));
    assert_eq!(
        advance(&input).as_deref(),
        Ok(r#"{"messages":[{"content":"hello","role":"user"}]}"#),
    );
}

#[test]
fn messages_envelope_marks_assembler_rejections_for_guarded_fallback() {
    let input = r#"{"messages":{"conversation":{"messages":[{"id":"user-1","role":1,"status":"complete","content":"hello"}]},"system_prompt":null}}"#;
    assert_eq!(
        advance(input),
        Err(Error::MessagesFallbackInvalid(
            "resolved conversation messages are invalid".into(),
        )),
    );

    let over_limit = format!(
        "{}{}",
        r#"{"messages":{"conversation":{"messages":[]},"system_prompt":null}}"#,
        " ".repeat(512 * 1024)
    );
    assert_eq!(
        advance(&over_limit),
        Err(Error::MessagesFallbackCapacity(
            "json input exceeds size limit".into(),
        )),
    );
}

#[test]
fn original_json_byte_order_and_step_limits() {
    let value = json!({"🙂": 0, "é": ["\t", "日本語"], "a": "\u{001c}"});
    let expected = r#"{"a":"\u001c","é":["\t","日本語"],"🙂":0}"#;
    assert_eq!(
        canonical_bytes(&value, expected.len()).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(
        canonical_bytes(&value, expected.len() - 1),
        Err(Error::Capacity)
    );
    let deep = (0..13).fold(Value::Null, |item, _| Value::Array(vec![item]));
    assert!(matches!(
        canonical_bytes(&deep, STATE_LIMIT),
        Err(Error::Invalid(_))
    ));
}

#[test]
#[ignore = "requires an explicit Python interpreter for the original guest oracle"]
fn original_python_owns_the_differential_expectations() {
    let python = std::env::var_os("TOBKIRI_SAVED_ORCHESTRATION_ORACLE_PYTHON")
        .expect("set TOBKIRI_SAVED_ORCHESTRATION_ORACLE_PYTHON");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tobkiri_runtime");
    let oracle = Command::new(python)
        .current_dir(source)
        .args(["-B", "-c", include_str!("oracle_cases.py")])
        .output()
        .unwrap();
    assert!(
        oracle.status.success(),
        "{}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    let cases: Vec<Value> = serde_json::from_slice(&oracle.stdout).unwrap();
    assert!(cases.len() >= 40);
    for case in cases {
        let input = serde_json::to_string(&case["input"]).unwrap();
        if case["ok"] == false {
            assert!(
                matches!(advance(&input), Err(Error::Invalid(_))),
                "{}",
                case["name"]
            );
        } else {
            let expected = serde_json::to_string(&case["output"]).unwrap();
            assert_eq!(
                advance(&input).as_deref(),
                Ok(expected.as_str()),
                "{}",
                case["name"]
            );
        }
    }
}

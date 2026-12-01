use super::*;
use serde_json::json;

fn read(payload: &Value) -> Result<String, &'static str> {
    invoke(OPERATION, &payload.to_string())
}

fn read_conversation_owner(owner_result: &str) -> Result<String, &'static str> {
    read(&json!({
        "kind": "conversation_list",
        "owner_result": owner_result,
        "profile_id": "defaults",
        "_session_id": "verified-shell-session",
    }))
}

#[test]
fn unicode_and_duplicate_options_only_change_the_four_model_fields() {
    let options = json!([
        {"label": "雪🦊", "value": "ローカル/モデル"},
        {"value": "ローカル/モデル", "label": "雪🦊"},
    ]);
    let result = read(&json!({
        "kind": "ui", "model_options": options, "profile_id": "表示用",
        "_session_id": "context"
    }))
    .unwrap();
    let mut projected: Value = serde_json::from_str(&result).unwrap();
    let model_fields = projected["sections"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|section| section["id"] == "models")
        .unwrap()["fields"]
        .as_array_mut()
        .unwrap();
    let mut patched = Vec::new();
    for field in model_fields {
        let id = field["id"].as_str().unwrap();
        if MODEL_FIELDS.contains(&id) {
            patched.push(id.to_owned());
            // Serializing each value also checks the insertion order of its keys.
            assert_eq!(field["options"].to_string(), options.to_string());
            field["options"] = json!([]);
        }
    }
    assert_eq!(patched, MODEL_FIELDS);
    assert_eq!(
        projected.to_string(),
        serde_json::from_str::<Value>(UI).unwrap().to_string()
    );
    assert_eq!(
        read(&json!({"kind": "ui", "model_options": []})).unwrap(),
        read(&json!({"kind": "ui"})).unwrap()
    );
}

#[test]
fn command_presentation_preserves_order_and_unavailable_bindings() {
    let result = read(&json!({"kind": "commands", "_session_id": "session"})).unwrap();
    let commands: Value = serde_json::from_str(&result).unwrap();
    let items = commands["commands"].as_array().unwrap();
    assert_eq!(items.len(), 50);
    assert_eq!(items[0]["canonical_id"], "defaultspack:help");
    assert!(items.iter().all(|command| {
        command["availability"]["status"] == "unavailable"
            && command["availability"]["reason_code"] == "canonical_binding_missing"
    }));
    assert_eq!(result, read(&json!({"kind": "commands"})).unwrap());
}

#[test]
fn malformed_requests_return_the_corresponding_guest_error() {
    assert_eq!(
        invoke("defaultspack.execute", "{}"),
        Err("application presentation operation is invalid")
    );
    for payload in ["{", "[]", r#"{"kind":"ui","approved":true}"#] {
        assert_eq!(invoke(OPERATION, payload), Err(INVALID_FIELDS));
    }

    for payload in [
        json!({}),
        json!({"kind": false}),
        json!({"kind": "execute"}),
        json!({"kind": "commands", "model_options": []}),
        json!({"kind": "commands", "model_options": null}),
    ] {
        assert_eq!(
            read(&payload),
            Err("application presentation kind is invalid")
        );
    }
    for payload in [
        json!({"kind": "ui", "model_options": {}}),
        json!({"kind": "ui", "model_options": vec![json!({}); MAX_OPTIONS + 1]}),
    ] {
        assert_eq!(read(&payload), Err("model display options are invalid"));
    }
    for option in [
        json!([]),
        json!({"value": "model"}),
        json!({"value": "model", "label": "Model", "api_key": "ignored"}),
    ] {
        assert_eq!(
            read(&json!({"kind": "ui", "model_options": [option]})),
            Err("model display option fields are invalid")
        );
    }
    for value in [
        json!(true),
        json!(""),
        json!("雪".repeat(MAX_OPTION_CHARS + 1)),
    ] {
        assert_eq!(
            read(&json!({"kind": "ui", "model_options": [{"value": value, "label": "model"}]})),
            Err("model display option value is invalid")
        );
    }
    assert!(
        read(&json!({
            "kind": "ui",
            "model_options": [{"value": "🦊".repeat(MAX_OPTION_CHARS), "label": "model"}]
        }))
        .is_ok()
    );
}

#[test]
fn limit_counts_python_ascii_escapes_and_separator_spaces() {
    let base_length = r#"{"kind": "commands", "_session_id": ""}"#.len();
    let unicode = "🦊雪\u{7f}\n\"\\\u{0}";
    let escaped_length = 12 + 6 + 6 + 2 + 2 + 2 + 6;
    let at_limit = format!(
        "{unicode}{}",
        "x".repeat(INPUT_LIMIT - base_length - escaped_length)
    );
    assert!(read(&json!({"kind": "commands", "_session_id": at_limit})).is_ok());
    assert_eq!(
        read(&json!({"kind": "commands", "_session_id": format!("{at_limit}x")})),
        Err("application presentation input exceeds limit")
    );
}

#[test]
fn conversation_list_projects_complete_rows_and_exact_revision() {
    let owner_result = r#"{"revision":1180591620717411303424,"conversations":[{"id":"first","title":"雪","model_reference":null,"metadata":{"huge":1393796574908163946345982392040522594123776}},{"id":"second","model":"old","model_reference":"local/model","messages":[{"content":"hello"}]}]}"#;
    let expected = r#"{"conversations":[{"id":"first","title":"雪","model_reference":null,"metadata":{"huge":1393796574908163946345982392040522594123776},"model":null},{"id":"second","model":"local/model","model_reference":"local/model","messages":[{"content":"hello"}]}],"total":2,"store_revision":1180591620717411303424}"#;

    let result = read_conversation_owner(owner_result).unwrap();

    assert_eq!(result, expected);
}

#[test]
fn conversation_list_uses_empty_model_alias_and_preserves_error_results() {
    assert_eq!(
        read_conversation_owner(r#"{"revision":0,"conversations":[{"id":"empty","title":"No model"}]}"#),
        Ok(r#"{"conversations":[{"id":"empty","title":"No model","model":""}],"total":1,"store_revision":0}"#.to_owned())
    );
    assert_eq!(
        read_conversation_owner(
            r#"{"state":"error","code":"store_unavailable","details":{"retry":false}}"#
        ),
        Ok(r#"{"state":"error","code":"store_unavailable","details":{"retry":false}}"#.to_owned())
    );
}

#[test]
fn conversation_list_rejects_invalid_rows_and_non_integer_revisions() {
    for owner_result in [
        r#"[]"#,
        r#"{"revision":0,"conversations":{}}"#,
        r#"{"revision":0,"conversations":[null]}"#,
        r#"{"revision":0,"conversations":[{"id":1}]}"#,
    ] {
        assert_eq!(
            read_conversation_owner(owner_result),
            Err("conversation owner returned an invalid list")
        );
    }
    for revision in ["-1", "true", "1.0", "\"1\"", "null"] {
        let owner_result = format!(r#"{{"revision":{revision},"conversations":[]}}"#);
        assert_eq!(
            read_conversation_owner(&owner_result),
            Err("conversation owner returned an invalid revision")
        );
    }
}

#[test]
fn conversation_list_enforces_raw_envelope_and_encoded_output_limits() {
    let base = r#"{"revision":0,"conversations":[]}"#;
    let exact_owner = format!(
        "{base}{}",
        " ".repeat(conversation_list::RAW_OWNER_RESULT_LIMIT - base.len())
    );
    assert!(read_conversation_owner(&exact_owner).is_ok());
    let oversized_owner = format!("{exact_owner} ");
    assert_eq!(
        read_conversation_owner(&oversized_owner),
        Err("application presentation input exceeds limit")
    );

    let envelope = json!({"kind": "conversation_list", "owner_result": base}).to_string();
    let oversized_envelope = format!(
        "{envelope}{}",
        " ".repeat(conversation_list::ENCODED_INPUT_LIMIT - envelope.len() + 1)
    );
    assert_eq!(
        invoke(OPERATION, &oversized_envelope),
        Err("application presentation input exceeds limit")
    );

    let duplicated_model = format!(
        r#"{{"revision":0,"conversations":[{{"id":"large","model_reference":"{}"}}]}}"#,
        "x".repeat(550 * 1024)
    );
    assert!(duplicated_model.len() < conversation_list::RAW_OWNER_RESULT_LIMIT);
    assert_eq!(
        read_conversation_owner(&duplicated_model),
        Err(conversation_list::OUTPUT_TOO_LARGE)
    );
}

#[test]
fn conversation_list_input_budget_allows_escaped_owner_json() {
    let escaped_backslashes = "\\\\".repeat(300_000);
    let owner_result = format!(
        r#"{{"revision":0,"conversations":[{{"id":"escaped","note":"{escaped_backslashes}"}}]}}"#
    );
    let envelope = json!({"kind": "conversation_list", "owner_result": owner_result});
    let encoded = envelope.to_string();
    assert!(owner_result.len() <= conversation_list::RAW_OWNER_RESULT_LIMIT);
    assert!(encoded.len() > conversation_list::RAW_OWNER_RESULT_LIMIT);
    assert!(encoded.len() <= conversation_list::ENCODED_INPUT_LIMIT);
    assert!(invoke(OPERATION, &encoded).is_ok());
}

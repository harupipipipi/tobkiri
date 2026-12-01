use super::*;

fn request_with_canonical_length(target: usize) -> String {
    let empty = r#"{"arguments":{"values":["","","",""]},"connection_id":"c","tool":"t"}"#;
    assert!(target >= empty.len());
    let mut remaining = target - empty.len();
    let mut parts = Vec::new();
    for _ in 0..4 {
        let length = remaining.min(MAX_JSON_STRING_CHARS);
        parts.push("x".repeat(length));
        remaining -= length;
    }
    assert_eq!(remaining, 0);
    format!(
        r#"{{"arguments":{{"values":["{}","{}","{}","{}"]}},"connection_id":"c","tool":"t"}}"#,
        parts[0], parts[1], parts[2], parts[3],
    )
}

fn outcome_with_canonical_length(target: usize) -> String {
    let empty_value = format!(r#"{{"x":[{}]}}"#, vec!["\"\""; 33].join(","));
    let empty = format!(r#"{{"status":"ok","value":{empty_value}}}"#);
    assert!(target >= empty.len());
    let mut remaining = target - empty.len();
    let mut parts = Vec::new();
    for _ in 0..33 {
        let length = remaining.min(MAX_JSON_STRING_CHARS);
        parts.push("x".repeat(length));
        remaining -= length;
    }
    assert_eq!(remaining, 0);
    format!(
        r#"{{"status":"ok","value":{{"x":[{}]}}}}"#,
        parts
            .iter()
            .map(|part| format!("\"{part}\""))
            .collect::<Vec<_>>()
            .join(","),
    )
}

#[test]
fn prepare_call_sorts_recursively_and_keeps_the_exact_call_fields() {
    let result = prepare_call(
        r#"{"tool":"ping","arguments":{"z":[{"y":true,"a":2}],"a":"x"},"connection_id":"mcp_fixture"}"#,
    )
    .unwrap();

    assert_eq!(
        result,
        r#"{"arguments":{"a":"x","z":[{"a":2,"y":true}]},"connection_id":"mcp_fixture","tool":"ping"}"#,
    );
}

#[test]
fn prepare_call_rejects_extra_or_missing_fields_duplicate_keys_and_invalid_names() {
    for input in [
        r#"{"connection_id":"c","tool":"t","arguments":{},"approved":true}"#,
        r#"{"connection_id":"c","tool":"t"}"#,
        r#"{"connection_id":"c","connection_id":"other","tool":"t","arguments":{}}"#,
        r#"{"connection_id":"../c","tool":"t","arguments":{}}"#,
        r#"{"connection_id":"c","tool":"","arguments":{}}"#,
        r#"{"connection_id":"c","tool":"t","arguments":[]}"#,
    ] {
        assert_eq!(prepare_call(input), Err(GatewayError::Invalid), "{input}");
    }
}

#[test]
fn prepare_call_matches_the_legacy_i_json_scalar_and_container_bounds() {
    for (value, expected) in [
        ("9007199254740991", Ok(())),
        ("-9007199254740991", Ok(())),
        ("9007199254740992", Err(GatewayError::LimitExceeded)),
        ("-9007199254740992", Err(GatewayError::LimitExceeded)),
        ("1.0", Err(GatewayError::Invalid)),
    ] {
        let input = format!(r#"{{"connection_id":"c","tool":"t","arguments":{{"n":{value}}}}}"#,);
        assert_eq!(prepare_call(&input).map(|_| ()), expected, "{value}");
    }

    let long_value = "x".repeat(MAX_JSON_STRING_CHARS + 1);
    let long_string =
        format!(r#"{{"connection_id":"c","tool":"t","arguments":{{"x":"{long_value}"}}}}"#,);
    assert_eq!(prepare_call(&long_string), Err(GatewayError::LimitExceeded));

    let long_key = "k".repeat(MAX_JSON_KEY_CHARS + 1);
    let long_key_input =
        format!(r#"{{"connection_id":"c","tool":"t","arguments":{{"{long_key}":1}}}}"#,);
    assert_eq!(
        prepare_call(&long_key_input),
        Err(GatewayError::LimitExceeded)
    );

    let too_many_array_items = format!(
        r#"{{"connection_id":"c","tool":"t","arguments":{{"x":[{}]}}}}"#,
        vec!["0"; MAX_COLLECTION_ITEMS + 1].join(","),
    );
    assert_eq!(
        prepare_call(&too_many_array_items),
        Err(GatewayError::LimitExceeded),
    );

    let mut nested = "{}".to_owned();
    for _ in 0..=MAX_JSON_DEPTH {
        nested = format!(r#"{{"x":{nested}}}"#);
    }
    let too_deep = format!(r#"{{"connection_id":"c","tool":"t","arguments":{nested}}}"#,);
    assert_eq!(prepare_call(&too_deep), Err(GatewayError::LimitExceeded));
}

#[test]
fn prepare_call_enforces_the_measured_semantic_canonical_payload_bound() {
    let at_limit = request_with_canonical_length(MAX_CALL_CANONICAL_BYTES);
    assert_eq!(
        prepare_call(&at_limit).unwrap().len(),
        MAX_CALL_CANONICAL_BYTES
    );

    let over_limit = request_with_canonical_length(MAX_CALL_CANONICAL_BYTES + 1);
    assert_eq!(prepare_call(&over_limit), Err(GatewayError::LimitExceeded),);
}

#[test]
fn prepare_call_rejects_physical_input_over_the_legacy_envelope_limit() {
    let valid = r#"{"connection_id":"c","tool":"t","arguments":{}}"#;
    let input = format!(
        "{valid}{}",
        " ".repeat(MAX_PREPARE_INPUT_BYTES + 1 - valid.len()),
    );
    assert_eq!(input.len(), MAX_PREPARE_INPUT_BYTES + 1);
    assert_eq!(prepare_call(&input), Err(GatewayError::LimitExceeded));
}

#[test]
fn project_result_returns_a_sorted_success_object() {
    assert_eq!(
        project_result(r#"{"status":"ok","value":{"z":[{"y":2,"a":1}],"a":true}}"#).unwrap(),
        r#"{"a":true,"z":[{"a":1,"y":2}]}"#,
    );
}

#[test]
fn project_result_hides_a_well_formed_host_error() {
    assert_eq!(
        project_result(
            r#"{"status":"error","error":{"code":"TOOL_UNAVAILABLE","message":"MCP tool is offline"}}"#,
        )
        .unwrap(),
        UNAVAILABLE_RESULT,
    );
}

#[test]
fn project_result_requires_exact_outcome_and_error_fields() {
    for input in [
        r#"{"status":"ok","value":{},"extra":true}"#,
        r#"{"status":"ok","value":[]}"#,
        r#"{"status":"error","error":{"code":"lowercase","message":"failed"}}"#,
        r#"{"status":"error","error":{"code":"FAILED","message":"\u001c"}}"#,
        r#"{"status":"error","error":{"code":"FAILED","message":"failed","extra":true}}"#,
        r#"{"status":"unknown","value":{}}"#,
        r#"{"status":"ok","status":"error","value":{}}"#,
    ] {
        assert_eq!(project_result(input), Err(GatewayError::Invalid), "{input}");
    }

    let long_message = "x".repeat(MAX_ERROR_MESSAGE_CHARS + 1);
    let input =
        format!(r#"{{"status":"error","error":{{"code":"FAILED","message":"{long_message}"}}}}"#,);
    assert_eq!(project_result(&input), Err(GatewayError::LimitExceeded));
}

#[test]
fn project_result_enforces_the_measured_semantic_result_bound() {
    let at_limit = outcome_with_canonical_length(MAX_RESULT_CANONICAL_BYTES);
    assert_eq!(at_limit.len(), MAX_RESULT_CANONICAL_BYTES);
    assert!(project_result(&at_limit).is_ok());

    let over_limit = outcome_with_canonical_length(MAX_RESULT_CANONICAL_BYTES + 1);
    assert_eq!(
        project_result(&over_limit),
        Err(GatewayError::LimitExceeded),
    );
}

#[test]
fn project_result_rejects_physical_input_over_the_legacy_envelope_limit() {
    let valid = r#"{"status":"error","error":{"code":"FAILED","message":"failed"}}"#;
    let input = format!(
        "{valid}{}",
        " ".repeat(MAX_PROJECT_INPUT_BYTES + 1 - valid.len()),
    );
    assert_eq!(input.len(), MAX_PROJECT_INPUT_BYTES + 1);
    assert_eq!(project_result(&input), Err(GatewayError::LimitExceeded));
}

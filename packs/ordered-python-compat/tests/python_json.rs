use ordered_python_compat::{
    CodecError, MAX_BYTES, MAX_NODES, PyValue, PythonJson, dumps, dumps_python_json,
    dumps_sorted_owned_bounded, loads, loads_bounded_python_json, loads_finite_python_json,
    loads_python_json, select_python_json_fields,
};

fn opaque_dumps(input: &str) -> Result<String, CodecError> {
    dumps_python_json(&loads_python_json(input)?)
}

#[test]
fn sorted_projection_observes_the_supplied_utf8_budget_and_keeps_ordered_dumps() {
    let ordered = r#"{"z":[{"β":1,"a":2}],"a":"🌙"}"#;
    let sorted = r#"{"a":"🌙","z":[{"a":2,"β":1}]}"#;
    assert_eq!(dumps(&loads(ordered).unwrap()).unwrap(), ordered);
    assert_eq!(
        dumps_sorted_owned_bounded(loads(ordered).unwrap(), sorted.len()).unwrap(),
        sorted
    );
    assert_eq!(
        dumps_sorted_owned_bounded(loads(ordered).unwrap(), sorted.len() - 1),
        Err(CodecError::ByteLimit)
    );
}

#[test]
fn opaque_decoded_duplicates_replace_the_first_position_only() {
    let input = r#"{"z":1,"a":2,"\u007a":3,"a":4}"#;
    assert_eq!(loads(input), Err(CodecError::Invalid));
    assert_eq!(opaque_dumps(input).unwrap(), r#"{"z":3,"a":4}"#);
}

#[test]
fn finite_stored_documents_replace_decoded_duplicates_in_first_position() {
    let input = r#"{"z":{"😀":1,"plain":2,"\ud83d\ude00":3},"a":4,"\u007a":{"x":5,"y":6,"\u0078":7},"literal":"\\ud800"}"#;
    assert_eq!(loads(input), Err(CodecError::Invalid));
    let value = loads_finite_python_json(input).unwrap();
    assert_eq!(
        dumps(&value).unwrap(),
        r#"{"z":{"x":7,"y":6},"a":4,"literal":"\\ud800"}"#,
    );
    let nested = loads_finite_python_json(r#"[{"😀":1,"plain":2,"\ud83d\ude00":3}]"#).unwrap();
    assert_eq!(dumps(&nested).unwrap(), r#"[{"😀":3,"plain":2}]"#);
}

#[test]
fn finite_stored_documents_count_overwritten_occurrences_and_input_bytes() {
    let accepted = format!("{{{}\"x\":1}}", "\"x\":0,".repeat((MAX_NODES - 1) / 2 - 1));
    assert_eq!(
        dumps(&loads_finite_python_json(&accepted).unwrap()).unwrap(),
        r#"{"x":1}"#,
    );
    let exceeded = format!("{{\"x\":0,{}", &accepted[1..]);
    assert_eq!(
        loads_finite_python_json(&exceeded),
        Err(CodecError::NodeLimit)
    );

    let input = format!("{}null", " ".repeat(MAX_BYTES - 4));
    assert_eq!(loads_finite_python_json(&input), Ok(PyValue::Null));
    assert_eq!(
        loads_finite_python_json(&(input + " ")),
        Err(CodecError::ByteLimit),
    );
}

#[test]
fn finite_stored_documents_keep_the_strict_scalar_domain() {
    for input in [r#"{"x":NaN,"x":0}"#, r#"{"x":1e400,"x":0}"#] {
        assert_eq!(loads_finite_python_json(input), Err(CodecError::NonFinite));
        assert_eq!(opaque_dumps(input).unwrap(), r#"{"x":0}"#);
    }
    for input in [
        r#"{"x":"\ud800","x":0}"#,
        r#"{"x":02}"#,
        r#"{"x":0x}"#,
        r#"{"x":1e}"#,
        r#"{"x":1.}"#,
        r#"{"x":1,}"#,
    ] {
        assert_eq!(loads_finite_python_json(input), Err(CodecError::Invalid));
    }
    for control in 0_u8..32 {
        let input = format!("\"before{}after\"", char::from(control));
        assert_eq!(loads_finite_python_json(&input), Err(CodecError::Invalid));
    }
    for digit in b'0'..=b'9' {
        let token = char::from(digit).to_string();
        assert_eq!(loads_finite_python_json(&token), Ok(PyValue::Int(token)));
    }
    let value = loads_finite_python_json("[-0,-0.0,1e-400,-1e-400]").unwrap();
    assert_eq!(dumps(&value).unwrap(), "[0,-0.0,0.0,-0.0]");
}

#[test]
fn top_level_checks_leave_unrelated_python_fields_opaque() {
    let value = loads_python_json(
        r#"{"profile":"first","\u0070rofile":"last","literal":"\\ud800","surrogate":"\ud800","\\ud801":{},"\ud801":[],"revision":17,"number":NaN}"#,
    )
    .unwrap();
    assert!(value.string_field_eq("profile", "last"));
    assert!(!value.string_field_eq("profile", "first"));
    assert!(value.string_field_eq("literal", r"\ud800"));
    assert!(!value.string_field_eq("surrogate", r"\ud800"));
    assert!(value.has_object_field(r"\ud801"));
    assert!(!value.has_object_field("revision"));
    assert_eq!(
        value.decode_field("revision").unwrap(),
        Some(PyValue::Int("17".into()))
    );
    assert_eq!(value.decode_field("missing").unwrap(), None);
    assert_eq!(value.decode_field("number"), Err(CodecError::NonFinite));
    assert_eq!(value.decode_field("surrogate"), Err(CodecError::Invalid));
}

#[test]
fn nested_field_selection_ignores_opaque_siblings_and_keeps_duplicate_order() {
    let value = loads_python_json(
        r#"{"models":{"first":1,"private":"\ud800","visible":0.75,"first":2},"other":NaN}"#,
    )
    .unwrap();
    let visible = value.get_nested_field("models", "visible").unwrap();
    assert_eq!(dumps_python_json(&visible).unwrap(), "0.75");
    let first = value.get_nested_field("models", "first").unwrap();
    assert_eq!(dumps_python_json(&first).unwrap(), "2");
    assert!(value.get_nested_field("missing", "field").is_none());
}

#[test]
fn borrowed_python_field_selection_uses_decoded_last_keys_and_raw_spans() {
    const REVISION: &[&str] = &["_settings_revision"];
    const MODEL: &[&str] = &["tools", "approval_reviewer_model"];

    let input = r#"{"_settings_revision":0,"\u005fsettings_revision":false,"tools":{"approval_reviewer_model":"first"},"\u0074ools":{"approval_reviewer_model":"  local/\u30e2\u30c7\u30eb\u3000"}}"#;
    let [revision, model] = select_python_json_fields(input, [REVISION, MODEL]).unwrap();
    assert_eq!(revision, Some("false"));
    assert_eq!(
        model,
        Some(r#""  local/\u30e2\u30c7\u30eb\u3000""#)
    );
    let selected_start = input.find(r#""  local/"#).unwrap();
    assert_eq!(model.unwrap().as_ptr(), input[selected_start..].as_ptr());
}

#[test]
fn borrowed_python_field_selection_compares_literal_backslashes_as_python_keys() {
    const PATH: &[&str] = &["literal\\key"];

    let input = r#"{"literal\\key":{"selected":7}}"#;
    assert_eq!(
        select_python_json_fields(input, [PATH]).unwrap(),
        [Some(r#"{"selected":7}"#)]
    );
}

#[test]
fn borrowed_python_field_selection_resets_descendants_for_duplicate_ancestors() {
    const MODEL: &[&str] = &["tools", "approval_reviewer_model"];

    for input in [
        r#"{"tools":{"approval_reviewer_model":"old"},"tools":null}"#,
        r#"{"tools":{"approval_reviewer_model":"old"},"tools":[]}"#,
        r#"{"tools":{"approval_reviewer_model":"old"},"tools":{"other":"new"}}"#,
        r#"{"tools":[{"approval_reviewer_model":"not a dictionary field"}]}"#,
    ] {
        assert_eq!(select_python_json_fields(input, [MODEL]).unwrap(), [None]);
    }

    let input = r#"{"_settings_revision":false,"tools":{"approval_reviewer_model":null}}"#;
    let [revision, model] = select_python_json_fields(
        input,
        [ &["_settings_revision"], MODEL ],
    )
    .unwrap();
    assert_eq!(revision, Some("false"));
    assert_eq!(model, Some("null"));
}

#[test]
fn borrowed_python_field_selection_validates_skipped_values_and_all_integers() {
    const MODEL: &[&str] = &["tools", "approval_reviewer_model"];

    for malformed in [
        r#"{"private":[1,2,]}"#,
        r#"{"private":"\q"}"#,
        r#"{"private":{"missing colon" NaN}}"#,
    ] {
        assert_eq!(
            select_python_json_fields(malformed, [MODEL]),
            Err(CodecError::Invalid)
        );
    }
    assert_eq!(
        select_python_json_fields("[]", [MODEL]),
        Err(CodecError::Invalid)
    );

    let oversized_integer = format!(
        r#"{{"_settings_revision":{},"_settings_revision":0}}"#,
        "9".repeat(4301),
    );
    assert_eq!(
        select_python_json_fields(&oversized_integer, [ &["_settings_revision"] ]),
        Err(CodecError::IntegerLimit)
    );

    let opaque = r#"{"private":{"surrogate":"\ud800","overflow":1e400,"python_nan":NaN},"tools":{"approval_reviewer_model":"\udfff"}}"#;
    let [model] = select_python_json_fields(opaque, [MODEL]).unwrap();
    assert_eq!(model, Some(r#""\udfff""#));
}

#[test]
fn borrowed_python_field_selection_bounds_depth_and_document_size() {
    const ROOT: &[&str] = &[];

    let accepted_depth = format!(
        r#"{{"nested":{}0{}}}"#,
        "[".repeat(255),
        "]".repeat(255),
    );
    assert!(select_python_json_fields(&accepted_depth, [ROOT]).is_ok());

    let excessive_depth = format!(
        r#"{{"nested":{}0{}}}"#,
        "[".repeat(256),
        "]".repeat(256),
    );
    assert_eq!(
        select_python_json_fields(&excessive_depth, [ROOT]),
        Err(CodecError::NodeLimit)
    );

    let at_limit = format!("{}{{}}", " ".repeat(MAX_BYTES - 2));
    assert_eq!(
        select_python_json_fields(&at_limit, [ROOT]).unwrap(),
        [Some("{}")]
    );
    assert_eq!(
        select_python_json_fields(&(at_limit + " "), [ROOT]),
        Err(CodecError::ByteLimit)
    );
}

#[test]
fn borrowed_python_field_selection_does_not_retain_large_private_values() {
    const MODEL: &[&str] = &["tools", "approval_reviewer_model"];
    let private = "x".repeat(512 * 1024);
    let input = format!(
        r#"{{"private":"{private}","tools":{{"approval_reviewer_model":"local"}}}}"#
    );
    let [model] = select_python_json_fields(&input, [MODEL]).unwrap();
    let model = model.unwrap();
    assert_eq!(model, r#""local""#);
    let selected_start = input.rfind(r#""local""#).unwrap();
    assert_eq!(model.as_ptr(), input[selected_start..].as_ptr());
}

#[test]
fn nested_field_selection_preserves_selected_python_values() {
    let value =
        loads_python_json(r#"{"general":{"selected":"\ud83d\ude00","unused":"\ud800"}}"#).unwrap();
    let selected = value.get_nested_field("general", "selected").unwrap();
    assert_eq!(dumps_python_json(&selected).unwrap(), "\"😀\"");
    let unused = value.get_nested_field("general", "unused").unwrap();
    assert_eq!(dumps_python_json(&unused), Err(CodecError::Invalid));
}

#[test]
fn nested_field_selection_uses_native_keys_for_composed_objects() {
    let value = PythonJson::object([(
        "section".into(),
        PythonJson::object([(
            "literal\\backslash".into(),
            PyValue::String("visible".into()).into(),
        )]),
    )]);
    let selected = value
        .get_nested_field("section", "literal\\backslash")
        .unwrap();
    assert_eq!(dumps_python_json(&selected).unwrap(), "\"visible\"");
}

#[test]
fn opaque_nonfinite_values_are_kept_until_the_finite_output_boundary() {
    for input in ["NaN", "Infinity", "-Infinity", "1e400", "-1e400"] {
        assert!(loads_python_json(input).is_ok());
        assert_eq!(opaque_dumps(input), Err(CodecError::NonFinite));
        assert_eq!(loads(input), Err(CodecError::NonFinite));
    }
    // An overwritten nonfinite value is absent from Python's final dict.
    assert_eq!(opaque_dumps(r#"{"x":NaN,"x":0}"#).unwrap(), r#"{"x":0}"#);
}

#[test]
fn opaque_input_has_no_new_node_cap_before_duplicate_collapse() {
    let mut text = String::from("{");
    for index in 0..100_001 {
        if index != 0 {
            text.push(',');
        }
        text.push_str(r#""x":0"#);
    }
    text.push('}');
    assert_eq!(opaque_dumps(&text).unwrap(), r#"{"x":0}"#);
    assert!(matches!(
        loads_bounded_python_json(&text),
        Err(CodecError::NodeLimit)
    ));
}

#[test]
fn bounded_opaque_single_digit_fast_path_keeps_numeric_types() {
    let integers = loads_bounded_python_json("[0,7,9]").unwrap();
    assert_eq!(dumps_python_json(&integers).unwrap(), "[0,7,9]");

    let float = loads_bounded_python_json("[7.0]").unwrap();
    assert_eq!(dumps_python_json(&float).unwrap(), "[7.0]");

    let with_private_legacy_values =
        loads_bounded_python_json(r#"{"visible":7,"private":[1e400,"\ud800"]}"#).unwrap();
    let visible = with_private_legacy_values.get_field("visible").unwrap();
    assert_eq!(dumps_python_json(&visible).unwrap(), "7");
}

#[test]
fn opaque_integer_and_float_identity_keep_python_rules() {
    assert_eq!(
        opaque_dumps("[-0,-0.0,1e-400,-1e-400]").unwrap(),
        "[0,-0.0,0.0,-0.0]"
    );
    assert!(loads_python_json(&"9".repeat(4300)).is_ok());
    assert_eq!(
        loads_python_json(&"9".repeat(4301)).unwrap_err(),
        CodecError::IntegerLimit
    );
}

#[test]
fn lone_surrogates_survive_parsing_and_fail_only_at_output() {
    for input in [r#"{"x":"\ud800"}"#, r#"{"\udfff":0}"#] {
        assert!(loads_python_json(input).is_ok());
        assert_eq!(opaque_dumps(input), Err(CodecError::Invalid));
        assert_eq!(loads(input), Err(CodecError::Invalid));
    }
    assert_eq!(
        opaque_dumps(r#"{"x":"\ud83d\ude00"}"#).unwrap(),
        "{\"x\":\"😀\"}"
    );
    assert_eq!(
        opaque_dumps(r#"{"x":"\\ud800"}"#).unwrap(),
        r#"{"x":"\\ud800"}"#
    );
    // Replacement drops the original value, including its lone surrogate.
    assert_eq!(
        opaque_dumps(r#"{"x":"\ud800","\u0078":0}"#).unwrap(),
        r#"{"x":0}"#
    );
}

#[test]
fn opaque_keys_use_decoded_python_code_points_without_marker_collisions() {
    assert_eq!(
        opaque_dumps(r#"{"😀":1,"\ud83d\ude00":2,"\\ud800":3}"#).unwrap(),
        "{\"😀\":2,\"\\\\ud800\":3}"
    );
    // Distinct surrogate keys must not collapse to an empty scalar key. The
    // first surrogate's overwritten NaN disappears, so its key fails first.
    assert_eq!(
        opaque_dumps(r#"{"\ud800":NaN,"\ud801":1,"\uD800":0}"#),
        Err(CodecError::Invalid)
    );
}

#[test]
fn final_output_traversal_selects_surrogate_or_nonfinite_in_order() {
    for input in [
        r#"[NaN,"\ud800"]"#,
        r#"{"n":NaN,"s":"\ud800"}"#,
        r#"{"n":NaN,"\ud800":0}"#,
    ] {
        assert_eq!(opaque_dumps(input), Err(CodecError::NonFinite));
    }
    for input in [
        r#"["\ud800",NaN]"#,
        r#"{"s":"\ud800","n":NaN}"#,
        r#"{"\ud800":0,"n":NaN}"#,
    ] {
        assert_eq!(opaque_dumps(input), Err(CodecError::Invalid));
    }
    for malformed in [r#"["\ud800",]"#, r#"{"\ud800":0 "x":NaN}"#] {
        assert_eq!(
            loads_python_json(malformed).unwrap_err(),
            CodecError::Invalid
        );
    }
}

#[test]
fn mixed_output_keeps_native_and_opaque_strings_separate() {
    let value = PythonJson::object([
        ("native".into(), PyValue::String("\\ud800".into()).into()),
        (
            "opaque".into(),
            loads_python_json(r#"{"literal":"\\ud800"}"#).unwrap(),
        ),
    ]);
    assert_eq!(
        dumps_python_json(&value).unwrap(),
        r#"{"native":"\\ud800","opaque":{"literal":"\\ud800"}}"#
    );
}
#[test]
fn pretty_document_preserves_cpython_whitespace_order_and_scalars() {
    use ordered_python_compat::{dumps_bounded, dumps_pretty_document, loads};

    let value =
        loads(r#"{"z":[{},[],"雪\n\\\"\u0001",-0.0,1e+20,9007199254740993],"a":{"empty":null}}"#)
            .unwrap();
    // CPython json.dumps(value, ensure_ascii=False, indent=2) + "\n".
    let expected = concat!(
        "{\n",
        "  \"z\": [\n",
        "    {},\n",
        "    [],\n",
        r#"    "雪\n\\\"\u0001","#,
        "\n",
        "    -0.0,\n",
        "    1e+20,\n",
        "    9007199254740993\n",
        "  ],\n",
        "  \"a\": {\n",
        "    \"empty\": null\n",
        "  }\n",
        "}\n",
    );
    assert_eq!(
        dumps_pretty_document(&value, expected.len()).unwrap(),
        expected
    );
    assert_eq!(
        dumps_pretty_document(&value, expected.len() - 1),
        Err(CodecError::ByteLimit)
    );
    let compact = ordered_python_compat::dumps(&value).unwrap();
    assert_eq!(dumps_bounded(&value, compact.len()).unwrap(), compact);
    assert_eq!(
        dumps_bounded(&value, compact.len() - 1),
        Err(CodecError::ByteLimit)
    );
}

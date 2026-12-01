use super::*;

#[test]
fn model_access_effect_envelope_borrows_exact_legacy_numeric_spellings() {
    let request = r#"{"expected_revision":true,"model_access":{"a":1.0000000000000001,"b":-0.0,"c":9007199254740993,"d":1e309}}"#;
    let plan = r#"{"expected_revision":1,"model_access":{"a":1.0,"b":-0.0,"c":9007199254740993,"d":1e309}}"#;
    let input = format!(r#"{{"request":{request},"plan":{plan}}}"#).into_bytes();
    let payload = decode(&input).unwrap();
    assert_eq!(payload.request(), request);
    assert_eq!(payload.plan(), plan);
    let start = input.as_ptr() as usize;
    let end = start + input.len();
    for value in [payload.request(), payload.plan()] {
        let pointer = value.as_ptr() as usize;
        assert!(pointer >= start && pointer + value.len() <= end);
    }
    assert_eq!(VALID, br#"{"valid":true}"#);
}

#[test]
fn model_access_effect_envelope_is_closed_and_requires_both_objects() {
    for input in [
        r#"{}"#,
        r#"{"request":{}}"#,
        r#"{"request":{},"plan":null}"#,
        r#"{"request":[],"plan":{}}"#,
        r#"{"request":"{}","plan":{}}"#,
        r#"{"request":{},"plan":{},"apply":{}}"#,
        r#"{"request":{},"request":{},"plan":{}}"#,
        r#"{"request":{},"plan":{},"plan":{}}"#,
        r#"[{},{ } ]"#,
        r#"{"request":{invalid},"plan":{}}"#,
    ] {
        let error = decode(input.as_bytes()).err().expect("invalid envelope");
        assert!(matches!(error.downcast_ref(), Some(Invalid)), "{input}");
    }
}

#[test]
fn model_access_effect_envelope_enforces_each_original_document_limit() {
    let document = |size| format!(r#"{{"text":"{}"}}"#, "a".repeat(size - 11));
    let exact = document(DOCUMENT_LIMIT);
    assert_eq!(exact.len(), DOCUMENT_LIMIT);
    let input = format!(r#"{{"request":{exact},"plan":{exact}}}"#);
    let payload = decode(input.as_bytes()).unwrap();
    assert_eq!(payload.request().len(), DOCUMENT_LIMIT);
    assert_eq!(payload.plan().len(), DOCUMENT_LIMIT);
    let over = document(DOCUMENT_LIMIT + 1);
    for input in [
        format!(r#"{{"request":{over},"plan":{{}}}}"#),
        format!(r#"{{"request":{{}},"plan":{over}}}"#),
        " ".repeat(INPUT_LIMIT + 1),
    ] {
        let error = decode(input.as_bytes()).err().expect("bounded envelope");
        assert!(matches!(error.downcast_ref(), Some(Capacity)));
    }
}

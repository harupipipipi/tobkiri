//! Synthetic checks of the original credential file's key-free selection.
use super::catalog_funding_tests::with_operation;
use super::*;
use std::borrow::Cow;

const VERSION: &str = "tobkiri.host-credential-material.store.v1";
const HANDLE: &str = "credential:fixture";

struct SelectedCredential {
    document: Funded<Document>,
    raw_tag: Option<usize>,
    unsigned: Funded<Vec<u8>>,
}

fn document(record: &str) -> String {
    format!(r#"{{"version":"{VERSION}","credentials":{{"{HANDLE}":{record}}}}}"#)
}

fn prepare<S: OriginalAuthorityOwner>(
    input: Option<&[u8]>,
    op: &Operation<'_, S>,
) -> Result<SelectedCredential> {
    fn missing() -> OriginalAuthorityError {
        raw_error("builtins.KeyError", "credential handle is unknown")
    }
    let bytes = input.ok_or_else(missing)?;
    let input = std::str::from_utf8(bytes).map_err(|error| utf8_error(bytes, error))?;
    let input = if input.contains('\r') {
        Cow::Owned(input.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(input)
    };
    let document = decode_inner(input.as_bytes(), op, DecodePolicy::CredentialDocument, None)?;
    let version = document.get(document.root, "version");
    if !version.is_some_and(|node| document.string_is(node, VERSION)) {
        return Err(raw_error(
            "builtins.ValueError",
            "credential store version is invalid",
        ));
    }
    let records = document
        .get(document.root, "credentials")
        .filter(|node| document.entries(*node).is_some())
        .ok_or_else(|| {
            raw_error(
                "builtins.ValueError",
                "credential store records are invalid",
            )
        })?;
    let record = document
        .get(records, HANDLE)
        .filter(|node| document.entries(*node).is_some())
        .ok_or_else(missing)?;
    let raw_tag = document.get(record, "record_mac");
    let unsigned = canonical_view(
        &document,
        record,
        CanonicalView {
            omit: Some("record_mac"),
            ..Default::default()
        },
        document.source_bytes(),
        document.node_count(),
        op,
    )?;
    Ok(SelectedCredential {
        document,
        raw_tag,
        unsigned,
    })
}

fn error<S: OriginalAuthorityOwner>(
    input: Option<&[u8]>,
    op: &Operation<'_, S>,
) -> OriginalAuthorityError {
    prepare(input, op).err().expect("selection must fail")
}

#[tokio::test(flavor = "current_thread")]
async fn selects_last_credential_values_without_validating_unrelated_metadata() {
    with_operation(|op, _, _| {
        assert_eq!(error(None, op).class, "builtins.KeyError");
        for root in [r#"null"#, r#"[]"#, r#"{}"#, r#"{"version":true}"#] {
            assert_eq!(
                error(Some(root.as_bytes()), op).message,
                "credential store version is invalid"
            );
        }
        let invalid_records = format!(r#"{{"version":"{VERSION}","credentials":[]}}"#);
        assert_eq!(
            error(Some(invalid_records.as_bytes()), op).message,
            "credential store records are invalid"
        );
        for target in ["123", "true", "null", "[]", "\"x\""] {
            assert_eq!(
                error(Some(document(target).as_bytes()), op).class,
                "builtins.KeyError"
            );
        }
        let duplicate = format!(
            r#"{{"version":0,"version":"{VERSION}","credentials":null,"credentials":{{"{HANDLE}":[], "{HANDLE}":{{"value":1,"value":2}}}},"revision":{{}},"migration":17}}"#
        );
        let record = prepare(Some(duplicate.as_bytes()), op).unwrap();
        assert_eq!(record.unsigned.as_slice(), br#"{"value":2}"#);
    });
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_literal_constants_even_when_overwritten_or_outside_the_record() {
    with_operation(|op, _, _| {
        for constant in ["NaN", "Infinity", "-Infinity"] {
            let embedded = format!(r#"{{"value":{constant}}}"#);
            let overwritten = format!(r#"{{"value":{constant},"value":0}}"#);
            let unselected = format!(
                r#"{{"version":"{VERSION}","credentials":{{"{HANDLE}":{{}}}},"unused":{constant}}}"#
            );
            for input in [document(&embedded), document(&overwritten), unselected] {
                let result = error(Some(input.as_bytes()), op);
                assert_eq!(result.class, "builtins.ValueError");
                assert_eq!(result.message, "credential store JSON is non-standard");
            }
        }
        let text = document(r#"{"value":"NaN"}"#);
        let record = prepare(Some(text.as_bytes()), op).unwrap();
        assert_eq!(record.unsigned.as_slice(), br#"{"value":"NaN"}"#);
    });
}

#[tokio::test(flavor = "current_thread")]
async fn defers_selected_encoding_errors_and_retains_the_unexamined_mac_tag() {
    with_operation(|op, _, _| {
        let input = document(r#"{"nested":{"record_mac":"keep"},"record_mac":"\ud800"}"#);
        let record = prepare(Some(input.as_bytes()), op).unwrap();
        assert_eq!(
            record.unsigned.as_slice(),
            br#"{"nested":{"record_mac":"keep"}}"#
        );
        assert!(matches!(
            record.document.node(record.raw_tag.unwrap()),
            Node::String(Text(points)) if points == &[0xd800]
        ));
        for value in [r#""\ud800""#, r#""\udc00""#] {
            let selected = document(&format!(r#"{{"value":{value}}}"#));
            assert_eq!(
                error(Some(selected.as_bytes()), op).class,
                "builtins.UnicodeEncodeError"
            );
            let unselected = format!(
                r#"{{"version":"{VERSION}","credentials":{{"{HANDLE}":{{}}}},"unused":{value}}}"#
            );
            let record = prepare(Some(unselected.as_bytes()), op).unwrap();
            assert_eq!(record.unsigned.as_slice(), b"{}");
        }
        let overflowing = document(r#"{"value":1e400}"#);
        assert_eq!(
            error(Some(overflowing.as_bytes()), op).class,
            "builtins.ValueError"
        );
        let overwritten = document(r#"{"value":1e400,"value":"\ud800","value":"\ud83d\ude00"}"#);
        let record = prepare(Some(overwritten.as_bytes()), op).unwrap();
        assert_eq!(record.unsigned.as_slice(), r#"{"value":"😀"}"#.as_bytes());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn uses_flat_storage_for_deep_records_and_the_original_integer_limit() {
    with_operation(|op, _, _| {
        let nested = format!(r#"{{"value":{}0{}}}"#, "[".repeat(2048), "]".repeat(2048));
        let document_text = document(&nested);
        let record = prepare(Some(document_text.as_bytes()), op).unwrap();
        assert_eq!(record.unsigned.as_slice(), nested.as_bytes());

        let wide = format!(r#"{{"value":-{}}}"#, "9".repeat(4300));
        let wide_document = document(&wide);
        let record = prepare(Some(wide_document.as_bytes()), op).unwrap();
        assert_eq!(record.unsigned.as_slice(), wide.as_bytes());
        let excess = format!(
            r#"{{"version":"{VERSION}","credentials":{{"{HANDLE}":{{}}}},"unused":{}}}"#,
            "9".repeat(4301)
        );
        assert_eq!(
            error(Some(excess.as_bytes()), op).class,
            "builtins.ValueError"
        );
        let numeric = document(r#"{"value":[true,1,1.0,-0.0,5e-324]}"#);
        let record = prepare(Some(numeric.as_bytes()), op).unwrap();
        assert_eq!(
            record.unsigned.as_slice(),
            br#"{"value":[true,1,1.0,-0.0,5e-324]}"#
        );
    });
}

//! Validate content-free file-edit receipts from saved tool results.

use ordered_python_compat::{PyValue, loads, pystrip};

const MAX_RESULT_TEXT_CHARS: usize = 16_384;
const MAX_RESULT_DEPTH: usize = 5;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

const RECEIPT_FIELDS: [&str; 15] = [
    "schema_version",
    "receipt_id",
    "file_id",
    "status",
    "operation",
    "profile_id",
    "workspace_id",
    "root_id",
    "frame_id",
    "path",
    "previous_path",
    "occurred_at_ms",
    "sequence",
    "version",
    "stats",
];

const UNSUCCESSFUL: [&str; 16] = [
    "failed",
    "error",
    "failure",
    "denied",
    "rejected",
    "cancelled",
    "canceled",
    "pending",
    "running",
    "queued",
    "started",
    "approval_required",
    "pending_approval",
    "requires_approval",
    "ambiguous",
    "stale",
];

/// The result must use the legacy Python projection for compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LegacyToolResult;

/// Extract a validated display receipt from one successful finite create result.
///
/// A nested JSON string that the ordered codec cannot parse requires the legacy
/// Python projection. This includes valid Python-only JSON spellings such as
/// duplicate keys, non-finite numbers, and lone surrogates.
pub(super) fn from_tool_result(
    tool_name: &str,
    result: &PyValue,
) -> Result<Option<PyValue>, LegacyToolResult> {
    if !matches!(
        tool_name,
        "coding_file_create" | "rumi_default_tools_pack:coding_file_create"
    ) {
        return Ok(None);
    }
    visit(result, 0)
}

fn visit(value: &PyValue, depth: usize) -> Result<Option<PyValue>, LegacyToolResult> {
    if depth > MAX_RESULT_DEPTH {
        return Ok(None);
    }
    if let PyValue::String(encoded) = value {
        if encoded.chars().count() > MAX_RESULT_TEXT_CHARS {
            return Ok(None);
        }
        let decoded = loads(encoded).map_err(|_| LegacyToolResult)?;
        return visit_mapping(&decoded, depth);
    }
    visit_mapping(value, depth)
}

fn visit_mapping(value: &PyValue, depth: usize) -> Result<Option<PyValue>, LegacyToolResult> {
    if value.as_object().is_none() || failed_result(value) {
        return Ok(None);
    }
    if let Some(receipt) = value.get("file_edit_receipt") {
        if !valid_receipt(receipt)
            || value.get("created") != Some(&PyValue::Bool(true))
            || value.get("path") != receipt.get("path")
            || value.get("workspace_id") != receipt.get("workspace_id")
        {
            return Ok(None);
        }
        return Ok(Some(receipt.clone()));
    }

    let mut found: Option<PyValue> = None;
    for key in ["data", "result"] {
        let Some(child) = value.get(key) else {
            continue;
        };
        let Some(receipt) = visit(child, depth + 1)? else {
            return Ok(None);
        };
        if let Some(previous) = &found {
            if !same_receipt_value(previous, &receipt) {
                return Ok(None);
            }
        } else {
            found = Some(receipt);
        }
    }
    Ok(found)
}

fn failed_result(value: &PyValue) -> bool {
    [
        "is_error",
        "approval_required",
        "requires_approval",
        "cancelled",
    ]
    .iter()
    .any(|key| value.get(key) == Some(&PyValue::Bool(true)))
        || ["success", "ok"]
            .iter()
            .any(|key| value.get(key) == Some(&PyValue::Bool(false)))
        || ["status", "state", "phase", "outcome"]
            .iter()
            .filter_map(|key| value.get(key).and_then(PyValue::as_str))
            .any(is_unsuccessful)
        || value
            .get("error")
            .is_some_and(|error| !matches!(error, PyValue::Null))
}

fn is_unsuccessful(value: &str) -> bool {
    UNSUCCESSFUL.contains(&pystrip(value).to_lowercase().as_str())
}

fn valid_receipt(value: &PyValue) -> bool {
    if !has_exact_fields(value, &RECEIPT_FIELDS)
        || value.get("schema_version") != Some(&PyValue::Int("1".into()))
        || string(value, "status") != Some("committed")
        || string(value, "operation") != Some("create")
        || !matches!(value.get("previous_path"), Some(PyValue::Null))
        || ![
            "receipt_id",
            "file_id",
            "profile_id",
            "workspace_id",
            "root_id",
            "version",
        ]
        .iter()
        .all(|key| string(value, key).is_some_and(valid_string))
        || !string(value, "receipt_id").is_some_and(valid_receipt_id)
        || !string(value, "path").is_some_and(valid_path)
        || !safe_integer(value.get("occurred_at_ms"))
        || !safe_integer(value.get("sequence"))
        || !(matches!(value.get("frame_id"), Some(PyValue::Null))
            || string(value, "frame_id").is_some_and(valid_string))
    {
        return false;
    }

    valid_stats(value.get("stats"))
}

fn valid_stats(value: Option<&PyValue>) -> bool {
    let Some(value) = value else {
        return false;
    };
    match string(value, "status") {
        Some("available") => {
            has_exact_fields(value, &["status", "lines_added", "lines_deleted"])
                && safe_integer(value.get("lines_added"))
                && safe_integer(value.get("lines_deleted"))
        }
        Some("unavailable") => {
            has_exact_fields(value, &["status", "reason"])
                && string(value, "reason").is_some_and(|reason| {
                    matches!(
                        reason,
                        "unknown" | "binary" | "too_large" | "sensitive" | "unsupported_encoding"
                    )
                })
        }
        _ => false,
    }
}

fn has_exact_fields(value: &PyValue, expected: &[&str]) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.len() == expected.len() && expected.iter().all(|key| value.get(key).is_some())
    })
}

fn string<'a>(value: &'a PyValue, key: &str) -> Option<&'a str> {
    value.get(key).and_then(PyValue::as_str)
}

fn valid_string(value: &str) -> bool {
    let length = value.chars().count();
    (1..=1024).contains(&length) && !value.chars().any(is_ascii_control) && pystrip(value) == value
}

fn is_ascii_control(value: char) -> bool {
    value < '\u{20}' || value == '\u{7f}'
}

fn valid_receipt_id(value: &str) -> bool {
    value
        .strip_prefix("file-edit:")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(is_receipt_id_byte))
}

fn is_receipt_id_byte(value: u8) -> bool {
    value.is_ascii_alphanumeric() || b"._~-".contains(&value)
}

fn valid_path(value: &str) -> bool {
    let length = value.chars().count();
    (1..=1024).contains(&length)
        && !value.starts_with('/')
        && !value
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix[0].is_ascii_alphabetic() && prefix[1] == b':')
        && !value.contains('\\')
        && !value.chars().any(is_ascii_control)
        && !value.split('/').any(|part| matches!(part, "" | "." | ".."))
}

fn safe_integer(value: Option<&PyValue>) -> bool {
    matches!(value, Some(PyValue::Int(number))
    if number.parse::<u64>().is_ok_and(|parsed| {
        parsed <= MAX_SAFE_INTEGER && parsed.to_string() == *number
    }))
}

fn same_receipt_value(left: &PyValue, right: &PyValue) -> bool {
    if let (Some(left_fields), Some(right_fields)) = (left.as_object(), right.as_object()) {
        return left_fields.len() == right_fields.len()
            && left_fields.iter().all(|(key, value)| {
                right
                    .get(key)
                    .is_some_and(|other| same_receipt_value(value, other))
            });
    }
    left == right
}

#[cfg(test)]
mod tests {
    use super::*;
    use ordered_python_compat::dumps_bounded;

    fn text(value: &str) -> PyValue {
        PyValue::String(value.into())
    }

    fn integer(value: u64) -> PyValue {
        PyValue::Int(value.to_string())
    }

    fn object(fields: impl IntoIterator<Item = (&'static str, PyValue)>) -> PyValue {
        PyValue::object(fields.into_iter().map(|(key, value)| (key.into(), value)))
    }

    fn available_stats(added: u64, deleted: u64) -> PyValue {
        object([
            ("status", text("available")),
            ("lines_added", integer(added)),
            ("lines_deleted", integer(deleted)),
        ])
    }

    fn receipt() -> PyValue {
        receipt_for("create", PyValue::Null, available_stats(2, 0))
    }

    fn receipt_for(operation: &str, previous_path: PyValue, stats: PyValue) -> PyValue {
        object([
            ("schema_version", integer(1)),
            ("receipt_id", text("file-edit:fixture-1")),
            ("file_id", text("file:fixture-1")),
            ("status", text("committed")),
            ("operation", text(operation)),
            ("profile_id", text("source-profile")),
            ("workspace_id", text("workspace-1")),
            ("root_id", text("root:fixture-1")),
            ("frame_id", PyValue::Null),
            ("path", text("src/demo.py")),
            ("previous_path", previous_path),
            ("occurred_at_ms", integer(1_790_899_200_000)),
            ("sequence", integer(1_790_899_200_000_000)),
            ("version", text("file-edit:fixture-1")),
            ("stats", stats),
        ])
    }

    fn with_field(value: PyValue, key: &str, replacement: PyValue) -> PyValue {
        let mut fields = value.into_object().unwrap();
        if let Some((_, current)) = fields.iter_mut().find(|(name, _)| name == key) {
            *current = replacement;
        } else {
            fields.push((key.into(), replacement));
        }
        PyValue::Object(fields)
    }

    fn payload(receipt: PyValue) -> PyValue {
        object([
            ("created", PyValue::Bool(true)),
            ("workspace_id", text("workspace-1")),
            ("path", text("src/demo.py")),
            ("file_edit_receipt", receipt),
        ])
    }

    fn wrap_result(payload: PyValue) -> PyValue {
        let encoded = dumps_bounded(&payload, MAX_RESULT_TEXT_CHARS).unwrap();
        object([(
            "data",
            object([
                ("is_error", PyValue::Bool(false)),
                ("result", text(&encoded)),
            ]),
        )])
    }

    #[test]
    fn accepts_successful_finite_create_receipts_from_supported_tool_names() {
        let expected = receipt();
        let result = wrap_result(payload(expected.clone()));

        assert_eq!(
            from_tool_result("coding_file_create", &result),
            Ok(Some(expected.clone()))
        );
        assert_eq!(
            from_tool_result("rumi_default_tools_pack:coding_file_create", &result),
            Ok(Some(expected))
        );
    }

    #[test]
    fn ignores_other_tools_and_rejects_non_create_receipts() {
        let result = wrap_result(payload(receipt()));
        for name in ["coding_file_read", "coding_file_patch", "unknown"] {
            assert_eq!(from_tool_result(name, &result), Ok(None));
        }

        let move_receipt = receipt_for("move", text("src/original.py"), available_stats(0, 0));
        assert_eq!(
            from_tool_result("coding_file_create", &wrap_result(payload(move_receipt))),
            Ok(None)
        );
    }

    #[test]
    fn rejects_payload_receipt_mismatches() {
        let mismatched_path = with_field(payload(receipt()), "path", text("other.py"));
        assert_eq!(
            from_tool_result("coding_file_create", &wrap_result(mismatched_path)),
            Ok(None)
        );

        let mismatched_workspace =
            with_field(payload(receipt()), "workspace_id", text("other-workspace"));
        assert_eq!(
            from_tool_result("coding_file_create", &wrap_result(mismatched_workspace)),
            Ok(None)
        );

        let not_created = with_field(payload(receipt()), "created", PyValue::Bool(false));
        assert_eq!(
            from_tool_result("coding_file_create", &wrap_result(not_created)),
            Ok(None)
        );
    }

    #[test]
    fn rejects_failure_flags_statuses_and_errors_at_each_wrapper() {
        let result = wrap_result(payload(receipt()));
        for (key, value) in [
            ("is_error", PyValue::Bool(true)),
            ("approval_required", PyValue::Bool(true)),
            ("requires_approval", PyValue::Bool(true)),
            ("cancelled", PyValue::Bool(true)),
            ("success", PyValue::Bool(false)),
            ("ok", PyValue::Bool(false)),
            ("status", text("  Pending_Approval ")),
            ("state", text("STALE")),
            ("phase", text("ambiguous")),
            ("outcome", text("canceled")),
            ("error", text("failure")),
        ] {
            let rejected = with_field(result.clone(), key, value);
            assert_eq!(
                from_tool_result("coding_file_create", &rejected),
                Ok(None),
                "{key}"
            );
        }
        assert!(
            from_tool_result(
                "coding_file_create",
                &with_field(result, "error", PyValue::Null)
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn requires_both_result_branches_to_resolve_to_equal_receipts() {
        let expected = receipt();
        let child = payload(expected.clone());
        let matching = object([("data", child.clone()), ("result", child)]);
        assert_eq!(
            from_tool_result("coding_file_create", &matching),
            Ok(Some(expected.clone()))
        );

        let different = with_field(receipt(), "sequence", integer(1_790_899_200_000_001));
        let mismatching = object([("data", payload(expected)), ("result", payload(different))]);
        assert_eq!(
            from_tool_result("coding_file_create", &mismatching),
            Ok(None)
        );

        let missing = object([("data", payload(receipt())), ("result", PyValue::Null)]);
        assert_eq!(from_tool_result("coding_file_create", &missing), Ok(None));
    }

    #[test]
    fn treats_object_key_order_as_irrelevant_for_python_dict_equality() {
        let expected = receipt();
        let mut reversed = expected.clone().into_object().unwrap();
        reversed.reverse();
        let matching = object([
            ("data", payload(expected.clone())),
            ("result", payload(PyValue::Object(reversed))),
        ]);
        assert_eq!(
            from_tool_result("coding_file_create", &matching),
            Ok(Some(expected))
        );
    }

    #[test]
    fn routes_nested_json_parse_errors_to_legacy_python() {
        for encoded in [
            r#"{"receipt":1,"receipt":2}"#,
            r#"{"receipt":NaN}"#,
            r#"{"receipt":"\ud800"}"#,
            "not-json",
        ] {
            let result = object([("result", text(encoded))]);
            assert_eq!(
                from_tool_result("coding_file_create", &result),
                Err(LegacyToolResult),
                "{encoded}"
            );
        }
        let not_eligible = object([("result", text("not-json"))]);
        assert_eq!(
            from_tool_result("coding_file_read", &not_eligible),
            Ok(None)
        );
    }

    #[test]
    fn enforces_nested_text_length_and_wrapper_depth() {
        let expected = payload(receipt());
        let encoded = dumps_bounded(&expected, MAX_RESULT_TEXT_CHARS).unwrap();
        let at_limit = format!(
            "{encoded}{}",
            " ".repeat(MAX_RESULT_TEXT_CHARS - encoded.chars().count())
        );
        let exact = object([("result", text(&at_limit))]);
        assert_eq!(
            from_tool_result("coding_file_create", &exact),
            Ok(Some(receipt()))
        );

        let oversized = object([("result", text(&format!("{at_limit} ")))]);
        assert_eq!(from_tool_result("coding_file_create", &oversized), Ok(None));

        let mut at_depth = expected;
        for _ in 0..MAX_RESULT_DEPTH {
            at_depth = object([("data", at_depth)]);
        }
        assert!(
            from_tool_result("coding_file_create", &at_depth)
                .unwrap()
                .is_some()
        );
        let too_deep = object([("data", at_depth)]);
        assert_eq!(from_tool_result("coding_file_create", &too_deep), Ok(None));
    }

    #[test]
    fn validates_exact_receipt_fields_integer_paths_and_stats() {
        let at_safe_limit = with_field(receipt(), "sequence", integer(MAX_SAFE_INTEGER));
        assert!(valid_receipt(&at_safe_limit));
        let over_safe_limit = with_field(receipt(), "sequence", integer(MAX_SAFE_INTEGER + 1));
        assert!(!valid_receipt(&over_safe_limit));
        assert!(!valid_receipt(&with_field(
            receipt(),
            "sequence",
            PyValue::Bool(true)
        )));

        for path in [
            "../escape",
            "a/../b",
            "a//b",
            "a/./b",
            "/absolute",
            "C:/absolute",
            "a\\b",
        ] {
            let invalid = with_field(receipt(), "path", text(path));
            assert!(!valid_receipt(&invalid), "{path}");
        }

        let unavailable_stats = receipt_for(
            "create",
            PyValue::Null,
            object([
                ("status", text("unavailable")),
                ("reason", text("sensitive")),
            ]),
        );
        assert!(valid_receipt(&unavailable_stats));
        assert!(!valid_receipt(&with_field(
            receipt(),
            "previous_path",
            text("src/original.py")
        )));

        let invalid_reason = with_field(
            receipt(),
            "stats",
            object([
                ("status", text("unavailable")),
                ("reason", text("unknown-reason")),
            ]),
        );
        assert!(!valid_receipt(&invalid_reason));
        let extra_stats = with_field(
            receipt(),
            "stats",
            object([
                ("status", text("available")),
                ("lines_added", integer(1)),
                ("lines_deleted", integer(0)),
                ("content", text("private")),
            ]),
        );
        assert!(!valid_receipt(&extra_stats));

        let extra_receipt_field = with_field(receipt(), "unexpected", PyValue::Null);
        assert!(!valid_receipt(&extra_receipt_field));
    }
}

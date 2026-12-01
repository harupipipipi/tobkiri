//! Presentation projection shared by saved-conversation consumers.

use ordered_python_compat::{PyValue, dumps_bounded, loads};

/// Maximum raw owner snapshot accepted by the projection.
pub const RAW_OWNER_RESULT_LIMIT: usize = 1024 * 1024;

/// Maximum escaped request envelope accepted by presentation consumers.
pub const ENCODED_INPUT_LIMIT: usize = 2 * RAW_OWNER_RESULT_LIMIT + 256;

/// Maximum serialized projection size.
pub const OUTPUT_LIMIT: usize = 1024 * 1024;

/// Error returned when the owner snapshot exceeds its raw byte limit.
pub const INPUT_TOO_LARGE: &str = "application presentation input exceeds limit";

/// Error returned when the projected conversation list exceeds its byte limit.
pub const OUTPUT_TOO_LARGE: &str = "conversation list presentation exceeds limit";

const INVALID_LIST: &str = "conversation owner returned an invalid list";
const INVALID_REVISION: &str = "conversation owner returned an invalid revision";
const INVALID_OWNER_JSON: &str = "conversation owner result is invalid";

/// Project opaque owner JSON into the legacy conversation-list DTO.
pub fn project(owner_result: &str) -> Result<String, &'static str> {
    if owner_result.len() > RAW_OWNER_RESULT_LIMIT {
        return Err(INPUT_TOO_LARGE);
    }
    let owner = loads(owner_result).map_err(|_| INVALID_OWNER_JSON)?;
    project_value(owner)
}

/// Project an already decoded owner snapshot into the legacy list DTO.
pub fn project_value(owner: PyValue) -> Result<String, &'static str> {
    if owner.get("state").and_then(PyValue::as_str) == Some("error") {
        return encode(&owner);
    }

    let mut owner_fields = owner.into_object().ok_or(INVALID_LIST)?;
    let conversations = take_field(&mut owner_fields, "conversations")
        .and_then(PyValue::into_array)
        .ok_or(INVALID_LIST)?;
    let total = conversations.len();
    let revision = take_field(&mut owner_fields, "revision").ok_or(INVALID_REVISION)?;
    if !matches!(&revision, PyValue::Int(value) if !value.starts_with('-')) {
        return Err(INVALID_REVISION);
    }

    let mut rows = Vec::with_capacity(conversations.len());
    for row in conversations {
        let mut row_fields = row.into_object().ok_or(INVALID_LIST)?;
        if !row_fields
            .iter()
            .any(|(key, value)| key == "id" && matches!(value, PyValue::String(_)))
        {
            return Err(INVALID_LIST);
        }

        let model = row_fields
            .iter()
            .find(|(key, _)| key == "model_reference")
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| PyValue::String(String::new()));
        if let Some((_, value)) = row_fields.iter_mut().find(|(key, _)| key == "model") {
            *value = model;
        } else {
            row_fields.push(("model".to_owned(), model));
        }
        rows.push(PyValue::Object(row_fields));
    }

    let projected = PyValue::Object(vec![
        ("conversations".to_owned(), PyValue::Array(rows)),
        ("total".to_owned(), PyValue::Int(total.to_string())),
        ("store_revision".to_owned(), revision),
    ]);
    encode(&projected)
}

fn take_field(fields: &mut [(String, PyValue)], name: &str) -> Option<PyValue> {
    fields
        .iter_mut()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.take())
}

fn encode(value: &PyValue) -> Result<String, &'static str> {
    dumps_bounded(value, OUTPUT_LIMIT).map_err(|_| OUTPUT_TOO_LARGE)
}

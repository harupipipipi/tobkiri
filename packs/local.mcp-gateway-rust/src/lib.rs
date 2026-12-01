//! Pure request and result projection for the optional MCP Gateway operation.
//!
//! This module only validates data and prepares the legacy Host call payload.
//! Connection ownership, approval, transport, deadlines, and cancellation stay
//! in the Host.

use std::fmt;

use ordered_python_compat::{CodecError, PyValue, dumps_bounded, loads, pystrip};

#[cfg(feature = "component")]
mod component;

/// Largest accepted serialized input for [`prepare_call`].
pub const MAX_PREPARE_INPUT_BYTES: usize = 64 * 1024;

/// Largest canonical call payload admitted by the legacy bridge envelope.
///
/// The bridge request is limited to 64 KiB including 707 bytes of fixed
/// envelope and continuation data.
pub const MAX_CALL_CANONICAL_BYTES: usize = MAX_PREPARE_INPUT_BYTES - 707;

/// Largest accepted serialized input for [`project_result`].
pub const MAX_PROJECT_INPUT_BYTES: usize = 512 * 1024;

/// Largest canonical success or error outcome admitted by the legacy bridge.
///
/// The bridge result is limited to 512 KiB including 496 bytes of fixed
/// envelope data.
pub const MAX_RESULT_CANONICAL_BYTES: usize = MAX_PROJECT_INPUT_BYTES - 496;

const MAX_JSON_DEPTH: usize = 8;
const MAX_COLLECTION_ITEMS: usize = 64;
const MAX_JSON_STRING_CHARS: usize = 16 * 1024;
const MAX_JSON_KEY_CHARS: usize = 128;
const MAX_MCP_NAME_BYTES: usize = 256;
const MAX_ERROR_CODE_BYTES: usize = 64;
const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
// Canonical `{status,value}` bytes outside the serialized success value.
const SUCCESS_OUTCOME_ENVELOPE_BYTES: usize = br#"{"status":"ok","value":}"#.len();
const UNAVAILABLE_RESULT: &str = r#"{"is_error":true,"result":"MCP tool is unavailable"}"#;

/// A malformed Gateway payload or a payload that exceeds a legacy limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayError {
    /// The input does not match the legacy MCP Gateway data contract.
    Invalid,
    /// The input or canonical output exceeds a legacy byte or value bound.
    LimitExceeded,
    /// The ordered JSON codec could not allocate a bounded value.
    Resource,
}

impl GatewayError {
    /// Return whether this error should map to a limit-exceeded WIT error.
    pub const fn is_limit(self) -> bool {
        matches!(self, Self::LimitExceeded)
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Invalid => "MCP Gateway input is invalid",
            Self::LimitExceeded => "MCP Gateway input exceeds a legacy limit",
            Self::Resource => "MCP Gateway could not allocate a bounded value",
        })
    }
}

impl std::error::Error for GatewayError {}

/// Validate and canonicalize a call request for the Host MCP connection owner.
///
/// The input must contain exactly `connection_id`, `tool`, and `arguments`.
/// Object keys in the returned compact JSON are sorted recursively. This
/// function does not dispatch a call or create connection authority.
pub fn prepare_call(input: &str) -> Result<String, GatewayError> {
    if input.len() > MAX_PREPARE_INPUT_BYTES {
        return Err(GatewayError::LimitExceeded);
    }
    let request = loads(input).map_err(codec_error)?;
    let fields = exact_object(&request, &["connection_id", "tool", "arguments"])?;
    let connection_id = mcp_name(field(fields, "connection_id")?)?;
    let tool = mcp_name(field(fields, "tool")?)?;
    let arguments = field(fields, "arguments")?;
    if arguments.as_object().is_none() {
        return Err(GatewayError::Invalid);
    }
    let arguments = validate_json(arguments.clone(), 0)?;

    let request = PyValue::Object(vec![
        ("arguments".to_owned(), arguments),
        (
            "connection_id".to_owned(),
            PyValue::String(connection_id.to_owned()),
        ),
        ("tool".to_owned(), PyValue::String(tool.to_owned())),
    ]);
    dumps_bounded(&request, MAX_CALL_CANONICAL_BYTES).map_err(codec_error)
}

/// Validate and project a legacy Host MCP result to the public Gateway result.
///
/// Success returns the Host's object value as recursively sorted compact JSON.
/// A well-formed Host error maps to the same fixed unavailable result as the
/// legacy PackVM adapter; Host error details are never exposed.
pub fn project_result(input: &str) -> Result<String, GatewayError> {
    if input.len() > MAX_PROJECT_INPUT_BYTES {
        return Err(GatewayError::LimitExceeded);
    }
    let outcome = loads(input).map_err(codec_error)?;
    let mut fields = outcome.into_object().ok_or(GatewayError::Invalid)?;
    let status = field(&fields, "status")?
        .as_str()
        .ok_or(GatewayError::Invalid)?
        .to_owned();

    match status.as_str() {
        "ok" => {
            exact_fields(&fields, &["status", "value"])?;
            let _status = take_field(&mut fields, "status")?;
            let value = take_field(&mut fields, "value")?;
            if value.as_object().is_none() {
                return Err(GatewayError::Invalid);
            }
            let value = validate_json(value, 0)?;
            let max_value_bytes = MAX_RESULT_CANONICAL_BYTES - SUCCESS_OUTCOME_ENVELOPE_BYTES;
            dumps_bounded(&value, max_value_bytes).map_err(codec_error)
        }
        "error" => {
            exact_fields(&fields, &["status", "error"])?;
            let _status = take_field(&mut fields, "status")?;
            let error = take_field(&mut fields, "error")?;
            let mut error = error.into_object().ok_or(GatewayError::Invalid)?;
            exact_fields(&error, &["code", "message"])?;
            let code = take_field(&mut error, "code")?
                .into_string()
                .ok_or(GatewayError::Invalid)?;
            let message = take_field(&mut error, "message")?
                .into_string()
                .ok_or(GatewayError::Invalid)?;
            validate_error_code(&code)?;
            validate_error_message(&message)?;
            let outcome = PyValue::Object(vec![
                (
                    "error".to_owned(),
                    PyValue::Object(vec![
                        ("code".to_owned(), PyValue::String(code)),
                        ("message".to_owned(), PyValue::String(message)),
                    ]),
                ),
                ("status".to_owned(), PyValue::String("error".to_owned())),
            ]);
            dumps_bounded(&outcome, MAX_RESULT_CANONICAL_BYTES).map_err(codec_error)?;
            Ok(UNAVAILABLE_RESULT.to_owned())
        }
        _ => Err(GatewayError::Invalid),
    }
}

fn codec_error(error: CodecError) -> GatewayError {
    match error {
        CodecError::ByteLimit | CodecError::NodeLimit | CodecError::IntegerLimit => {
            GatewayError::LimitExceeded
        }
        CodecError::Resource => GatewayError::Resource,
        CodecError::Invalid | CodecError::NonFinite => GatewayError::Invalid,
    }
}

fn exact_object<'a>(
    value: &'a PyValue,
    expected_fields: &[&str],
) -> Result<&'a [(String, PyValue)], GatewayError> {
    let fields = value.as_object().ok_or(GatewayError::Invalid)?;
    exact_fields(fields, expected_fields)?;
    Ok(fields)
}

fn exact_fields(
    fields: &[(String, PyValue)],
    expected_fields: &[&str],
) -> Result<(), GatewayError> {
    if fields.len() != expected_fields.len()
        || expected_fields
            .iter()
            .any(|expected| !fields.iter().any(|(name, _)| name.as_str() == *expected))
    {
        return Err(GatewayError::Invalid);
    }
    Ok(())
}

fn field<'a>(fields: &'a [(String, PyValue)], name: &str) -> Result<&'a PyValue, GatewayError> {
    fields
        .iter()
        .find(|(key, _)| key.as_str() == name)
        .map(|(_, value)| value)
        .ok_or(GatewayError::Invalid)
}

fn take_field(fields: &mut Vec<(String, PyValue)>, name: &str) -> Result<PyValue, GatewayError> {
    let index = fields
        .iter()
        .position(|(key, _)| key == name)
        .ok_or(GatewayError::Invalid)?;
    Ok(fields.remove(index).1)
}

fn mcp_name(value: &PyValue) -> Result<&str, GatewayError> {
    let name = value.as_str().ok_or(GatewayError::Invalid)?;
    let bytes = name.as_bytes();
    let first_is_ascii_alphanumeric = bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric());
    if bytes.is_empty()
        || bytes.len() > MAX_MCP_NAME_BYTES
        || !first_is_ascii_alphanumeric
        || !bytes[1..].iter().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b':' | b'/' | b'-')
        })
    {
        return Err(GatewayError::Invalid);
    }
    Ok(name)
}

fn validate_error_code(code: &str) -> Result<(), GatewayError> {
    let bytes = code.as_bytes();
    if bytes.len() > MAX_ERROR_CODE_BYTES {
        return Err(GatewayError::LimitExceeded);
    }
    if bytes.is_empty()
        || !bytes[0].is_ascii_uppercase()
        || !bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
    {
        return Err(GatewayError::Invalid);
    }
    Ok(())
}

fn validate_error_message(message: &str) -> Result<(), GatewayError> {
    if message.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        return Err(GatewayError::LimitExceeded);
    }
    if pystrip(message).is_empty() {
        return Err(GatewayError::Invalid);
    }
    Ok(())
}

fn validate_json(mut value: PyValue, depth: usize) -> Result<PyValue, GatewayError> {
    validate_json_in_place(&mut value, depth)?;
    Ok(value)
}

fn validate_json_in_place(value: &mut PyValue, depth: usize) -> Result<(), GatewayError> {
    if depth > MAX_JSON_DEPTH {
        return Err(GatewayError::LimitExceeded);
    }
    match value {
        PyValue::Null | PyValue::Bool(_) => Ok(()),
        PyValue::Int(integer) => {
            let parsed = integer
                .parse::<i64>()
                .map_err(|_| GatewayError::LimitExceeded)?;
            if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&parsed) {
                return Err(GatewayError::LimitExceeded);
            }
            Ok(())
        }
        PyValue::Float(_) => Err(GatewayError::Invalid),
        PyValue::String(text) => {
            if text.chars().count() > MAX_JSON_STRING_CHARS {
                return Err(GatewayError::LimitExceeded);
            }
            Ok(())
        }
        PyValue::Array(values) => {
            if values.len() > MAX_COLLECTION_ITEMS {
                return Err(GatewayError::LimitExceeded);
            }
            for item in values {
                validate_json_in_place(item, depth + 1)?;
            }
            Ok(())
        }
        PyValue::Object(fields) => {
            if fields.len() > MAX_COLLECTION_ITEMS {
                return Err(GatewayError::LimitExceeded);
            }
            for (key, value) in fields.iter_mut() {
                let key_length = key.chars().count();
                if key.is_empty() {
                    return Err(GatewayError::Invalid);
                }
                if key_length > MAX_JSON_KEY_CHARS {
                    return Err(GatewayError::LimitExceeded);
                }
                validate_json_in_place(value, depth + 1)?;
            }
            fields.sort_by(|left, right| left.0.cmp(&right.0));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;

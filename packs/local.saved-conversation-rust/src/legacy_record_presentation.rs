//! Display projection over the snapshot obtained by the original owner GET.

use crate::legacy_append_receipt::matches_trace;
use crate::legacy_file_edit_receipt::{LegacyToolResult, from_tool_result};
use crate::legacy_read::{self, ReadError, field, set_field};
use ordered_python_compat::{PyValue, dumps_bounded};
use saved_conversation_presentation::OUTPUT_LIMIT;

/// Attach a display value to the same snapshot used for the owner reply.
pub(super) fn get(
    profile: &str,
    document: Option<&str>,
    conversation_id: &str,
) -> Result<String, ReadError> {
    let mut snapshot = legacy_read::get_snapshot(profile, document, conversation_id)?;
    let owner_result = legacy_read::encode_owner_snapshot(&snapshot)?;
    let presentation = project(profile, &mut snapshot)
        .and_then(|record| dumps_bounded(&record, OUTPUT_LIMIT).ok());
    legacy_read::encode_presented_owner_reply(owner_result, presentation)
}

fn project(profile: &str, snapshot: &mut PyValue) -> Option<PyValue> {
    let PyValue::Object(owner) = snapshot else {
        return None;
    };
    let record = field(owner, "conversation")?;
    let id = record.get("id")?.as_str()?.to_owned();
    let model = record
        .get("model_reference")
        .cloned()
        .unwrap_or_else(|| PyValue::String(String::new()));
    let PyValue::Object(record) = record else {
        return None;
    };
    let PyValue::Array(messages) = field(record, "messages")? else {
        return None;
    };
    for message in messages {
        project_message(profile, &id, message).ok()?;
    }
    set_field(record, "model", model);
    Some(PyValue::Object(std::mem::take(record)))
}

fn project_message(profile: &str, id: &str, message: &mut PyValue) -> Result<(), LegacyToolResult> {
    let matches_owner_trace = message.get("role").and_then(PyValue::as_str) == Some("assistant")
        && message.get("status").and_then(PyValue::as_str) == Some("complete")
        && message.get("metadata").is_some_and(|metadata| {
            metadata.get("turn_id").and_then(PyValue::as_str).is_some()
                && metadata.get("saved_tool_messages").is_some_and(|trace| {
                    message
                        .get("tool_logs")
                        .is_some_and(|logs| matches_trace(trace, logs))
                })
        });
    let PyValue::Object(fields) = message else {
        return Err(LegacyToolResult);
    };
    if let Some(PyValue::Array(logs)) = field(fields, "tool_logs") {
        for log in logs {
            let receipt = if matches_owner_trace {
                match (
                    log.get("tool_name").and_then(PyValue::as_str),
                    log.get("result"),
                ) {
                    (Some(name), Some(result)) => from_tool_result(name, result)?,
                    _ => None,
                }
            } else {
                None
            };
            if let PyValue::Object(fields) = log {
                fields.retain(|(key, _)| key != "file_edit_receipt");
                if let Some(receipt) = receipt.filter(|receipt| {
                    receipt.get("profile_id").and_then(PyValue::as_str) == Some(profile)
                }) {
                    set_field(fields, "file_edit_receipt", receipt);
                }
            }
        }
    }
    set_field(fields, "conversation_id", PyValue::String(id.into()));
    Ok(())
}

#[cfg(test)]
mod tests;

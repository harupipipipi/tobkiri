//! Title-only proposals over the original Conversation owner's locked snapshot.
//!
//! Available with the `component` feature. The additive WIT proposal supplies
//! private DATA and is not a production route. A future adapter must retain the original
//! signed invocation, lock, snapshot identity and publication check; the returned
//! DATA supplies none of those authorities. Unsupported inputs may select the
//! original owner only before any physical write or publication permit.

use crate::legacy_read::{
    MAX_BYTES, ReadError, decode_document, encode_owner_mutation, field, normalize, set_field,
    validate_identifier, validate_profile,
};
use crate::saved_model::valid_conversation_id;
use ordered_python_compat::{CodecError, PyValue, loads, pystrip};

/// A bounded proposal failure. No variant represents a successful state write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleUpdateError {
    /// The request is malformed or contains an operation beyond title updates.
    Invalid,
    /// The document belongs to another Profile or its Profile is invalid.
    Profile,
    /// The target record is absent, like the original KeyError.
    TargetNotFound,
    /// The persisted parent is absent, independently of the target lookup.
    ParentNotFound,
    /// The source identifier cannot be accepted by the original owner.
    Identifier,
    /// The immutable context link has invalid shape, version or revision.
    ContextLink,
    /// The context parent or slot identifier is invalid.
    ContextIdentity,
    /// The context link differs from the record's persisted parent.
    ContextParent,
    /// The record is its own parent.
    SelfParent,
    /// The target's exact conversation revision differs.
    Conflict,
    /// The original owner must evaluate an unsupported JSON or stored value.
    Compatibility,
    /// An input or the complete proposal exceeds the existing owner bound.
    Limit,
    /// The source document does not have the original owner's required shape.
    Document,
    /// A codec resource failure prevented evaluation.
    Resource,
}

impl From<ReadError> for TitleUpdateError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::InvalidIdentifier => Self::Identifier,
            ReadError::InvalidDocument => Self::Document,
            ReadError::Profile | ReadError::DocumentProfile => Self::Profile,
            ReadError::NotFound => Self::TargetNotFound,
            ReadError::Limits => Self::Limit,
            ReadError::LegacyCodec | ReadError::LegacyReceiptInventory => Self::Compatibility,
            ReadError::Internal => Self::Resource,
        }
    }
}

/// Produce the existing `owner_result`/`next_document` envelope without IO.
///
/// `request` contains exactly `conversation_id`, `expected_conversation_revision`
/// and `patch`, with exactly one `title` member in that patch. Like the original
/// owner, title accepts finite JSON values, including an empty string or null.
/// The original owner reads and normalizes every row before updating the target.
/// Its clock is observed exactly once after all supported preconditions succeed.
pub fn propose(
    profile: &str,
    document: &str,
    request: &str,
    mut now_ms: impl FnMut() -> Result<i64, TitleUpdateError>,
) -> Result<String, TitleUpdateError> {
    validate_profile(profile)?;
    if request.len() > MAX_BYTES {
        return Err(TitleUpdateError::Limit);
    }
    let request = loads(request).map_err(codec_error)?;
    let fields = request.as_object().ok_or(TitleUpdateError::Invalid)?;
    let id = request
        .get("conversation_id")
        .and_then(PyValue::as_str)
        .ok_or(TitleUpdateError::Invalid)?;
    let id = pystrip(id);
    validate_identifier(id)?;
    let expected = match request.get("expected_conversation_revision") {
        Some(PyValue::Int(value)) if value != "0" && !value.starts_with('-') => value,
        _ => return Err(TitleUpdateError::Invalid),
    };
    let patch = request
        .get("patch")
        .and_then(PyValue::as_object)
        .ok_or(TitleUpdateError::Invalid)?;
    if fields.len() != 3 || patch.len() != 1 || patch[0].0 != "title" {
        return Err(TitleUpdateError::Invalid);
    }
    let title = patch[0].1.clone();
    let mut state = decode_document(document, profile, None)?;
    let Some(PyValue::Object(conversations)) = field(&mut state, "conversations") else {
        return Err(TitleUpdateError::Document);
    };
    for (_, row) in conversations.iter_mut() {
        if let PyValue::Object(row) = row {
            normalize(row);
        }
    }
    let current = conversations
        .iter()
        .find(|(key, _)| key == id)
        .map(|(_, value)| value)
        .filter(|value| value.as_object().is_some())
        .ok_or(TitleUpdateError::TargetNotFound)?;
    let revision = integer(current.get("conversation_revision"))?;
    if revision != *expected {
        return Err(TitleUpdateError::Conflict);
    }
    // Title updates still perform the original immutable-link validation and
    // the existing parent's identity/existence checks. They do not relink it.
    validate_context(current)?;
    if let Some(parent) = current.get("parent_conversation_id")
        && !matches!(parent, PyValue::Null)
    {
        let parent = parent.as_str().ok_or(TitleUpdateError::Compatibility)?;
        let normalized = pystrip(parent);
        validate_identifier(normalized)?;
        if normalized == id {
            return Err(TitleUpdateError::SelfParent);
        }
        if !conversations.iter().any(|(key, _)| key == normalized) {
            return Err(TitleUpdateError::ParentNotFound);
        }
        if normalized != parent {
            // The original would relink this malformed stored parent spelling.
            return Err(TitleUpdateError::Compatibility);
        }
    }
    let revision = increment(&revision);
    let store_revision = increment(&integer(field(&mut state, "revision").as_deref())?);
    let now = now_ms()?;
    let Some(PyValue::Object(conversations)) = field(&mut state, "conversations") else {
        return Err(TitleUpdateError::Document);
    };
    let Some(PyValue::Object(current)) = field(conversations, id) else {
        return Err(TitleUpdateError::TargetNotFound);
    };
    set_field(current, "title", title);
    set_field(current, "updated_at", PyValue::Int(now.to_string()));
    set_field(current, "conversation_revision", PyValue::Int(revision));
    let result = PyValue::Object(vec![
        ("action".into(), PyValue::String("updated".into())),
        ("conversation".into(), PyValue::Object(current.clone())),
        (
            "store_revision".into(),
            PyValue::Int(store_revision.clone()),
        ),
    ]);
    set_field(&mut state, "revision", PyValue::Int(store_revision));
    encode_owner_mutation(&result, Some(PyValue::Object(state))).map_err(codec_error)
}

// Keep the original context_link failure order and its three source diagnostics.
// The append helper intentionally collapses them and cannot project title errors.
fn validate_context(current: &PyValue) -> Result<(), TitleUpdateError> {
    let Some(link) = current
        .get("context_link")
        .filter(|value| !matches!(value, PyValue::Null))
    else {
        return Ok(());
    };
    let names = [
        "version",
        "parent_conversation_id",
        "slot",
        "created_from_parent_revision",
    ];
    if !link.as_object().is_some_and(|fields| {
        fields.len() == names.len() && fields.iter().all(|(key, _)| names.contains(&key.as_str()))
    }) || link.get("version").and_then(PyValue::as_str)
        != Some("tobkiri.conversation-context-link.v1")
        || !matches!(link.get("created_from_parent_revision"), Some(PyValue::Int(value)) if value != "0" && !value.starts_with('-'))
    {
        return Err(TitleUpdateError::ContextLink);
    }
    for name in ["parent_conversation_id", "slot"] {
        if !link
            .get(name)
            .and_then(PyValue::as_str)
            .is_some_and(valid_conversation_id)
        {
            return Err(TitleUpdateError::ContextIdentity);
        }
    }
    if current.get("parent_conversation_id") != link.get("parent_conversation_id") {
        return Err(TitleUpdateError::ContextParent);
    }
    Ok(())
}

fn integer(value: Option<&PyValue>) -> Result<String, TitleUpdateError> {
    match value {
        Some(PyValue::Int(value)) => Ok(value.clone()),
        Some(PyValue::Bool(value)) => Ok(if *value { "1" } else { "0" }.into()),
        _ => Err(TitleUpdateError::Compatibility),
    }
}

// Python revisions are not machine-width counters. Retain their exact decimal
// digits rather than passing them through f64 or saturating a native integer.
fn increment(value: &str) -> String {
    let negative = value.starts_with('-');
    let mut digits = value.trim_start_matches('-').as_bytes().to_vec();
    if negative {
        for digit in digits.iter_mut().rev() {
            if *digit != b'0' {
                *digit -= 1;
                break;
            }
            *digit = b'9';
        }
        let first = digits.iter().position(|digit| *digit != b'0');
        return first.map_or_else(
            || "0".into(),
            |first| format!("-{}", String::from_utf8_lossy(&digits[first..])),
        );
    }
    for digit in digits.iter_mut().rev() {
        if *digit != b'9' {
            *digit += 1;
            return String::from_utf8(digits).expect("decimal digits");
        }
        *digit = b'0';
    }
    digits.insert(0, b'1');
    String::from_utf8(digits).expect("decimal digits")
}

fn codec_error(error: CodecError) -> TitleUpdateError {
    match error {
        CodecError::ByteLimit | CodecError::NodeLimit => TitleUpdateError::Limit,
        CodecError::Resource => TitleUpdateError::Resource,
        _ => TitleUpdateError::Compatibility,
    }
}

#[cfg(test)]
mod tests;

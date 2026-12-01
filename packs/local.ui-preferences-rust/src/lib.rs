//! Pure preference patch planning and locked-publication validation.

use ordered_python_compat::{
    CodecError, PyValue, PythonJson, dumps_bounded, dumps_pretty_document,
    dumps_python_json_bounded, dumps_sorted_owned_bounded, loads, loads_python_json,
};
use std::{cmp::Ordering, error::Error, fmt};

#[cfg(all(feature = "component", target_arch = "wasm32"))]
mod component;
#[cfg(test)]
mod tests;

const REVISION_KEY: &str = "_settings_revision";
const CONTROL_KEYS: [&str; 3] = [
    "_state_revisions",
    "_mutation_receipts",
    "_owner_migrations",
];
const DOCUMENT_LIMIT: usize = 1024 * 1024;
const REQUEST_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const PREFERENCE_STRING_LIMIT: usize = 2048;
const MAX_SAFE_JSON_INTEGER: &str = "9007199254740991";

/// Stable failures returned by the finite Preferences proposal interface.
#[derive(Debug, PartialEq, Eq)]
pub enum PreferenceError {
    Denied(&'static str),
    Invalid(&'static str),
    Corrupt(&'static str),
    Conflict,
    Codec,
    Limit,
}

impl fmt::Display for PreferenceError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(message) | Self::Invalid(message) | Self::Corrupt(message) => {
                output.write_str(message)
            }
            Self::Conflict => output.write_str("settings document revision changed"),
            Self::Codec => output.write_str("frontend settings need an unsupported JSON codec"),
            Self::Limit => output.write_str("frontend settings exceed the bounded calculation"),
        }
    }
}

impl Error for PreferenceError {}

type Result<T> = std::result::Result<T, PreferenceError>;
type Fields = Vec<(String, PyValue)>;

#[derive(Clone, Copy)]
enum PreferenceKind {
    String,
    Boolean,
}

struct Patch {
    expected_revision: String,
    changes: PyValue,
}

fn object<const N: usize>(pairs: [(&str, PyValue); N]) -> PyValue {
    PyValue::object(pairs.map(|(name, value)| (name.into(), value)))
}

fn set(fields: &mut Fields, name: &str, value: PyValue) {
    if let Some((_, current)) = fields.iter_mut().find(|(key, _)| key == name) {
        *current = value;
    } else {
        fields.push((name.into(), value));
    }
}

fn codec_error(error: CodecError) -> PreferenceError {
    match error {
        CodecError::ByteLimit | CodecError::NodeLimit => PreferenceError::Limit,
        CodecError::Invalid
        | CodecError::NonFinite
        | CodecError::IntegerLimit
        | CodecError::Resource => PreferenceError::Codec,
    }
}

fn syntax_error(error: CodecError, invalid: &'static str) -> PreferenceError {
    match error {
        CodecError::Invalid => PreferenceError::Invalid(invalid),
        other => codec_error(other),
    }
}

fn decode_python(source: &str, maximum: usize, invalid: &'static str) -> Result<PythonJson> {
    if source.len() > maximum {
        return Err(PreferenceError::Limit);
    }
    loads_python_json(source).map_err(|error| syntax_error(error, invalid))
}

fn native_value(value: &PythonJson, maximum: usize) -> Result<PyValue> {
    let encoded = dumps_python_json_bounded(value, maximum).map_err(codec_error)?;
    loads(&encoded).map_err(codec_error)
}

fn parse_patch(request: &str) -> Result<Patch> {
    let parsed = decode_python(request, REQUEST_LIMIT, "preferences request is invalid")?;
    if !parsed.is_object() {
        return Err(PreferenceError::Invalid("preferences request is invalid"));
    }
    let request = native_value(&parsed, REQUEST_LIMIT)?;
    let Some(fields) = request.as_object() else {
        return Err(PreferenceError::Invalid("preferences request is invalid"));
    };
    if fields.len() != 2
        || fields
            .iter()
            .any(|(key, _)| key != "changes" && key != "expected_revision")
    {
        return Err(PreferenceError::Denied(
            "preferences write request is invalid",
        ));
    }

    let Some(changes) = request.get("changes") else {
        return Err(PreferenceError::Denied(
            "preferences write request is invalid",
        ));
    };
    let Some(sections) = changes.as_object() else {
        return Err(PreferenceError::Invalid(
            "preferences changes must be a nonempty object",
        ));
    };
    if sections.is_empty() {
        return Err(PreferenceError::Invalid(
            "preferences changes must be a nonempty object",
        ));
    }
    validate_changes(sections)?;
    let expected_revision = match request.get("expected_revision") {
        Some(PyValue::Int(value)) if !value.starts_with('-') => value.clone(),
        _ => {
            return Err(PreferenceError::Invalid(
                "settings document revision is invalid",
            ));
        }
    };
    Ok(Patch {
        expected_revision,
        changes: changes.clone(),
    })
}

fn validate_changes(sections: &[(String, PyValue)]) -> Result<()> {
    for (section, values) in sections {
        let Some(fields) = values.as_object() else {
            return Err(PreferenceError::Denied(
                "preferences section is not writable",
            ));
        };
        if fields.is_empty() {
            return Err(PreferenceError::Denied(
                "preferences section is not writable",
            ));
        }
        for (field, value) in fields {
            let Some(kind) = preference_kind(section, field) else {
                return Err(PreferenceError::Denied("preferences field is not writable"));
            };
            match (kind, value) {
                (PreferenceKind::String, PyValue::String(value))
                    if value.chars().count() <= PREFERENCE_STRING_LIMIT => {}
                (PreferenceKind::Boolean, PyValue::Bool(_)) => {}
                _ => {
                    return Err(PreferenceError::Invalid("preferences value is invalid"));
                }
            }
        }
    }
    Ok(())
}

fn preference_kind(section: &str, field: &str) -> Option<PreferenceKind> {
    match (section, field) {
        ("general", "composer_placeholder")
        | ("general", "spotlight_shortcut")
        | ("general", "language")
        | ("chat_rendering", "unknown_block_strategy") => Some(PreferenceKind::String),
        ("general", "show_activity_in_messages")
        | ("general", "keyboard_button_navigation")
        | ("general", "manual_runtime_mode_selection")
        | ("general", "spotlight_shortcut_enabled")
        | ("general", "spotlight_shortcut_text_input")
        | ("chat_rendering", "show_widgets") => Some(PreferenceKind::Boolean),
        _ => None,
    }
}

/// Prepare the exact candidate document and narrow result for a write.
///
/// The Host supplies only the already-authorized field patch and expected
/// document revision. This operation has no filesystem or approval authority.
pub fn stage_write(document: Option<&str>, request: &str) -> Result<String> {
    let patch = parse_patch(request)?;
    let parsed_document = parse_document(document)?;
    let (current_revision, source_revision_present) = document_revision(parsed_document.as_ref())?;
    if current_revision != patch.expected_revision {
        return Err(PreferenceError::Conflict);
    }

    validate_target_sections(parsed_document.as_ref(), &patch.changes)?;
    let mut candidate = match parsed_document.as_ref() {
        Some(document) => native_value(document, DOCUMENT_LIMIT)?,
        None => PyValue::Object(Vec::new()),
    };
    let next_revision = increment_decimal(&patch.expected_revision)?;
    apply_patch(&mut candidate, &patch.changes, &next_revision)?;

    let formatted = dumps_pretty_document(&candidate, DOCUMENT_LIMIT).map_err(codec_error)?;
    if compare_decimal(&next_revision, MAX_SAFE_JSON_INTEGER) == Ordering::Greater {
        // Core JSON acknowledgements are I-JSON and cannot carry this integer.
        return Err(PreferenceError::Codec);
    }
    let reply = object([
        ("document", PyValue::String(formatted)),
        (
            "result",
            object([
                ("values", patch.changes),
                ("document_revision", PyValue::Int(next_revision)),
            ]),
        ),
        (
            "source_revision_present",
            PyValue::Bool(source_revision_present),
        ),
    ]);
    dumps_bounded(&reply, OUTPUT_LIMIT).map_err(codec_error)
}

/// Validate the locked owner revision and control metadata before publication.
///
/// The Host retains the exact string returned by stage_write and supplies
/// those same bytes here. Rebuilding against current would change the
/// original unlocked merge semantics for same-revision external edits.
pub fn validate_publication(
    current: Option<&str>,
    request: &str,
    proposed: &str,
    source_revision_present: bool,
) -> Result<()> {
    let patch = parse_patch(request)?;
    let proposed_document = parse_proposal(proposed)?;
    let proposed_value = native_value(&proposed_document, DOCUMENT_LIMIT)?;
    let canonical = dumps_pretty_document(&proposed_value, DOCUMENT_LIMIT).map_err(codec_error)?;
    if canonical != proposed {
        return Err(PreferenceError::Invalid("preferences proposal is invalid"));
    }

    let current_document = parse_document(current)?;
    let (current_revision, current_revision_present) =
        document_revision(current_document.as_ref())?;
    if current_revision != patch.expected_revision {
        return Err(PreferenceError::Conflict);
    }

    let next_revision = increment_decimal(&patch.expected_revision)?;
    validate_proposed_revision(&proposed_document, &next_revision)?;
    validate_control_metadata(
        current_document.as_ref(),
        &proposed_document,
        current_revision_present,
        source_revision_present,
    )?;
    validate_proposed_changes(&proposed_document, &patch.changes)?;
    if compare_decimal(&next_revision, MAX_SAFE_JSON_INTEGER) == Ordering::Greater {
        return Err(PreferenceError::Codec);
    }
    Ok(())
}

fn parse_document(document: Option<&str>) -> Result<Option<PythonJson>> {
    let Some(document) = document else {
        return Ok(None);
    };
    let parsed = decode_python(
        document,
        DOCUMENT_LIMIT,
        "frontend settings snapshot is corrupt",
    )
    .map_err(|error| match error {
        PreferenceError::Invalid(_) => {
            PreferenceError::Corrupt("frontend settings snapshot is corrupt")
        }
        other => other,
    })?;
    if !parsed.is_object() {
        return Err(PreferenceError::Corrupt(
            "frontend settings snapshot is corrupt",
        ));
    }
    Ok(Some(parsed))
}

fn parse_proposal(proposed: &str) -> Result<PythonJson> {
    let parsed = decode_python(proposed, DOCUMENT_LIMIT, "preferences proposal is invalid")?;
    if !parsed.is_object() {
        return Err(PreferenceError::Invalid("preferences proposal is invalid"));
    }
    Ok(parsed)
}

fn document_revision(document: Option<&PythonJson>) -> Result<(String, bool)> {
    let Some(document) = document else {
        return Ok(("0".to_owned(), false));
    };
    let value = match document.decode_field(REVISION_KEY) {
        Ok(value) => value,
        Err(_) => {
            return Err(PreferenceError::Corrupt(
                "frontend settings snapshot is corrupt",
            ));
        }
    };
    match value.as_ref() {
        None => Ok(("0".to_owned(), false)),
        Some(PyValue::Int(value)) if !value.starts_with('-') => Ok((value.clone(), true)),
        _ => Err(PreferenceError::Corrupt(
            "frontend settings snapshot is corrupt",
        )),
    }
}

fn validate_target_sections(document: Option<&PythonJson>, changes: &PyValue) -> Result<()> {
    let Some(document) = document else {
        return Ok(());
    };
    let Some(sections) = changes.as_object() else {
        return Err(PreferenceError::Invalid(
            "preferences changes must be a nonempty object",
        ));
    };
    for (section, _) in sections {
        if document.has_object_field(section) {
            continue;
        }
        match document.decode_field(section) {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => {
                return Err(PreferenceError::Corrupt(
                    "frontend settings snapshot is corrupt",
                ));
            }
        }
    }
    Ok(())
}

fn apply_patch(document: &mut PyValue, changes: &PyValue, next_revision: &str) -> Result<()> {
    let Some(mut document_fields) = document.take().into_object() else {
        return Err(PreferenceError::Corrupt(
            "frontend settings snapshot is corrupt",
        ));
    };
    let Some(sections) = changes.as_object() else {
        return Err(PreferenceError::Invalid(
            "preferences changes must be a nonempty object",
        ));
    };
    for (section, values) in sections {
        let Some(changed_fields) = values.as_object() else {
            return Err(PreferenceError::Invalid(
                "preferences section is not writable",
            ));
        };
        let index = document_fields.iter().position(|(key, _)| key == section);
        let mut section_fields = match index {
            Some(index) => match document_fields[index].1.take().into_object() {
                Some(fields) => fields,
                None => {
                    return Err(PreferenceError::Corrupt(
                        "frontend settings snapshot is corrupt",
                    ));
                }
            },
            None => Vec::new(),
        };
        for (field, value) in changed_fields {
            set(&mut section_fields, field, value.clone());
        }
        let value = PyValue::Object(section_fields);
        match index {
            Some(index) => document_fields[index].1 = value,
            None => document_fields.push((section.clone(), value)),
        }
    }
    set(
        &mut document_fields,
        REVISION_KEY,
        PyValue::Int(next_revision.to_owned()),
    );
    *document = PyValue::Object(document_fields);
    Ok(())
}

fn validate_proposed_revision(proposed: &PythonJson, expected: &str) -> Result<()> {
    let value = proposed.decode_field(REVISION_KEY).map_err(codec_error)?;
    if value == Some(PyValue::Int(expected.to_owned())) {
        Ok(())
    } else {
        Err(PreferenceError::Invalid("preferences proposal is invalid"))
    }
}

fn validate_control_metadata(
    current: Option<&PythonJson>,
    proposed: &PythonJson,
    current_revision_present: bool,
    source_revision_present: bool,
) -> Result<()> {
    if current_revision_present != source_revision_present {
        return Err(PreferenceError::Invalid(
            "settings document cannot change owner metadata",
        ));
    }
    for key in CONTROL_KEYS {
        let current_value = match current {
            Some(document) => document.decode_field(key).map_err(codec_error)?,
            None => None,
        };
        let proposed_value = proposed.decode_field(key).map_err(codec_error)?;
        match (current_value, proposed_value) {
            (None, None) => {}
            (Some(current), Some(proposed)) => {
                let current =
                    dumps_sorted_owned_bounded(current, DOCUMENT_LIMIT).map_err(codec_error)?;
                let proposed =
                    dumps_sorted_owned_bounded(proposed, DOCUMENT_LIMIT).map_err(codec_error)?;
                if current != proposed {
                    return Err(PreferenceError::Invalid(
                        "settings document cannot change owner metadata",
                    ));
                }
            }
            _ => {
                return Err(PreferenceError::Invalid(
                    "settings document cannot change owner metadata",
                ));
            }
        }
    }
    Ok(())
}

fn validate_proposed_changes(proposed: &PythonJson, changes: &PyValue) -> Result<()> {
    let Some(sections) = changes.as_object() else {
        return Err(PreferenceError::Invalid(
            "preferences changes must be a nonempty object",
        ));
    };
    for (section, changed_fields) in sections {
        let proposed_section = proposed.decode_field(section).map_err(codec_error)?;
        let Some(PyValue::Object(proposed_fields)) = proposed_section.as_ref() else {
            return Err(PreferenceError::Invalid("preferences proposal is invalid"));
        };
        let Some(changed_fields) = changed_fields.as_object() else {
            return Err(PreferenceError::Invalid("preferences proposal is invalid"));
        };
        for (field, expected) in changed_fields {
            let actual = proposed_fields
                .iter()
                .find(|(name, _)| name == field)
                .map(|(_, value)| value);
            if actual != Some(expected) {
                return Err(PreferenceError::Invalid("preferences proposal is invalid"));
            }
        }
    }
    Ok(())
}

fn increment_decimal(value: &str) -> Result<String> {
    if value.is_empty()
        || value.starts_with('-')
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(PreferenceError::Invalid(
            "settings document revision is invalid",
        ));
    }
    let mut digits = value.as_bytes().to_vec();
    for digit in digits.iter_mut().rev() {
        if *digit < b'9' {
            *digit += 1;
            return String::from_utf8(digits).map_err(|_| PreferenceError::Codec);
        }
        *digit = b'0';
    }
    digits.insert(0, b'1');
    String::from_utf8(digits).map_err(|_| PreferenceError::Codec)
}

fn compare_decimal(left: &str, right: &str) -> Ordering {
    match left.len().cmp(&right.len()) {
        Ordering::Equal => left.as_bytes().cmp(right.as_bytes()),
        ordering => ordering,
    }
}

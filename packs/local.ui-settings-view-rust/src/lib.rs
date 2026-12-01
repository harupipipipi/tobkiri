//! Pure, bounded projection for the existing Settings and full Catalog reads.

use ordered_python_compat::{
    CodecError, PyValue, PythonJson, dumps_python_json_bounded, loads, loads_bounded_python_json,
};
use std::{error::Error, fmt};

#[cfg(all(feature = "component", target_arch = "wasm32"))]
mod component;
#[cfg(test)]
mod tests;

const DOCUMENT_LIMIT: usize = 1024 * 1024;
const PRESENTATION_LIMIT: usize = 1024 * 1024;
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const PUBLIC_SETTINGS_FIELDS: &str = include_str!(
    "../../../tobkiri_runtime/ecosystem/tobkiri_ui_settings_pack/runtime/public-settings-fields.v1.json"
);

/// Stable failures returned by the pure Settings/Catalog projection.
#[derive(Debug, PartialEq, Eq)]
pub enum SettingsViewError {
    Invalid(&'static str),
    Unavailable(&'static str),
    LimitExceeded,
}

impl fmt::Display for SettingsViewError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) => output.write_str(message),
            Self::LimitExceeded => output.write_str("settings projection exceeds limits"),
        }
    }
}

impl Error for SettingsViewError {}

type Result<T> = std::result::Result<T, SettingsViewError>;

fn parse_source(source: &str, maximum: usize, invalid: &'static str) -> Result<PythonJson> {
    if source.len() > maximum {
        return Err(SettingsViewError::LimitExceeded);
    }
    loads_bounded_python_json(source).map_err(|error| match error {
        CodecError::Invalid => SettingsViewError::Invalid(invalid),
        CodecError::ByteLimit | CodecError::NodeLimit => SettingsViewError::LimitExceeded,
        CodecError::IntegerLimit | CodecError::NonFinite | CodecError::Resource => {
            SettingsViewError::Unavailable("settings projection cannot represent this legacy data")
        }
    })
}

fn output_codec_error(error: CodecError) -> SettingsViewError {
    match error {
        CodecError::ByteLimit | CodecError::NodeLimit => SettingsViewError::LimitExceeded,
        CodecError::Invalid
        | CodecError::NonFinite
        | CodecError::IntegerLimit
        | CodecError::Resource => {
            SettingsViewError::Unavailable("settings projection cannot represent this legacy data")
        }
    }
}

fn public_fields() -> Result<PyValue> {
    loads(PUBLIC_SETTINGS_FIELDS)
        .map_err(|_| SettingsViewError::Unavailable("settings disclosure policy is unavailable"))
}

fn is_public_field(policy: &PyValue, section: &str, field: &str) -> bool {
    policy
        .get(section)
        .and_then(PyValue::as_array)
        .is_some_and(|fields| fields.iter().any(|value| value.as_str() == Some(field)))
}

fn string_member<'a>(object: &'a PyValue, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(PyValue::as_str)
        .ok_or(SettingsViewError::Invalid(
            "application presentation is invalid",
        ))
}

fn project_values(
    sections: &[PyValue],
    snapshot: &PythonJson,
    policy: &PyValue,
) -> Result<PythonJson> {
    let mut projected_sections = Vec::new();
    for section in sections {
        let identifier = string_member(section, "id")?;
        let fields =
            section
                .get("fields")
                .and_then(PyValue::as_array)
                .ok_or(SettingsViewError::Invalid(
                    "application presentation is invalid",
                ))?;

        if snapshot.has_field(identifier) && !snapshot.has_object_field(identifier) {
            return Err(SettingsViewError::Invalid(
                "saved settings section is invalid",
            ));
        }

        let mut current = Vec::new();
        for field in fields {
            let name = string_member(field, "id")?;
            if !is_public_field(policy, identifier, name) {
                continue;
            }
            let control_type = field.get("type");
            if matches!(control_type, Some(PyValue::Array(_) | PyValue::Object(_))) {
                return Err(SettingsViewError::Invalid(
                    "application presentation is invalid",
                ));
            }
            if control_type
                .and_then(PyValue::as_str)
                .is_some_and(|kind| matches!(kind, "password" | "api_keys" | "external_tokens"))
            {
                continue;
            }

            if let Some(saved) = snapshot.get_nested_field(identifier, name) {
                current.push((name.to_owned(), saved));
            } else if let Some(default) = field.get("default") {
                current.push((name.to_owned(), PythonJson::from(default.clone())));
            }
        }
        projected_sections.push((identifier.to_owned(), PythonJson::object(current)));
    }
    Ok(PythonJson::object(projected_sections))
}

fn document_revision(snapshot: &PythonJson) -> Result<PyValue> {
    let revision = snapshot
        .decode_field("_settings_revision")
        .map_err(|error| match error {
            CodecError::IntegerLimit | CodecError::Resource => {
                SettingsViewError::Unavailable("settings document revision cannot be represented")
            }
            CodecError::ByteLimit | CodecError::NodeLimit => SettingsViewError::LimitExceeded,
            _ => SettingsViewError::Invalid("saved settings document revision is invalid"),
        })?;
    match revision.as_ref() {
        None => Ok(PyValue::Int("0".into())),
        Some(PyValue::Int(value)) if !value.starts_with('-') => Ok(PyValue::Int(value.clone())),
        _ => Err(SettingsViewError::Invalid(
            "saved settings document revision is invalid",
        )),
    }
}

fn settings_object(sections: PyValue, values: PythonJson, revision: PyValue) -> PythonJson {
    PythonJson::object([
        ("sections".into(), PythonJson::from(sections)),
        ("values".into(), values),
        ("document_revision".into(), PythonJson::from(revision)),
    ])
}

fn required_definition(presentation: &PythonJson, field: &str) -> Result<PythonJson> {
    presentation
        .get_nested_field("definitions", field)
        .ok_or(SettingsViewError::Invalid(
            "application presentation is unavailable",
        ))
}

fn catalog_object(presentation: &PythonJson, settings: PythonJson) -> Result<PythonJson> {
    let filters = required_definition(presentation, "sidebar_filters")?;
    let primary = required_definition(presentation, "sidebar_primary_items")?
        .into_array_elements()
        .ok_or(SettingsViewError::Invalid(
            "application presentation is invalid",
        ))?;
    let system = required_definition(presentation, "sidebar_system_items")?
        .into_array_elements()
        .ok_or(SettingsViewError::Invalid(
            "application presentation is invalid",
        ))?;
    let mut items = primary;
    items.extend(system);

    Ok(PythonJson::object([
        (
            "app".into(),
            PythonJson::object([
                (
                    "id".into(),
                    PythonJson::from(PyValue::String("defaultspack".into())),
                ),
                (
                    "name".into(),
                    PythonJson::from(PyValue::String("Tobkiri".into())),
                ),
            ]),
        ),
        ("shell".into(), required_definition(presentation, "shell")?),
        ("parts".into(), required_definition(presentation, "parts")?),
        (
            "component_bindings".into(),
            required_definition(presentation, "component_bindings")?,
        ),
        (
            "sidebar".into(),
            PythonJson::object([
                ("filters".into(), filters),
                ("items".into(), PythonJson::array(items)),
            ]),
        ),
        ("settings".into(), settings),
        (
            "chat_rendering".into(),
            PythonJson::object([(
                "renderers".into(),
                required_definition(presentation, "chat_renderers")?,
            )]),
        ),
        (
            "extension_points".into(),
            required_definition(presentation, "extension_points")?,
        ),
    ]))
}

/// Project one Settings or full Catalog response from owner data and a child
/// presentation.
///
/// The function has no routing, storage, or mutable state. The optional document
/// is the exact primary snapshot supplied by the Host; a missing document keeps
/// the legacy empty-settings behavior and no backup is consulted.
pub fn project(
    catalog: bool,
    document: Option<&str>,
    presentation_json: &str,
) -> std::result::Result<String, SettingsViewError> {
    if presentation_json.len() > PRESENTATION_LIMIT {
        return Err(SettingsViewError::LimitExceeded);
    }
    let presentation = parse_source(
        presentation_json,
        PRESENTATION_LIMIT,
        "application presentation is invalid",
    )?;
    if !presentation.is_object()
        || presentation.object_len() != Some(2)
        || !presentation.has_field("sections")
        || !presentation.has_object_field("definitions")
    {
        return Err(SettingsViewError::Invalid(
            "application presentation is invalid",
        ));
    }
    let sections = presentation
        .decode_field("sections")
        .map_err(output_codec_error)?
        .and_then(|value| value.into_array())
        .ok_or(SettingsViewError::Invalid(
            "application presentation is invalid",
        ))?;

    let snapshot = match document {
        Some(document) => parse_source(
            document,
            DOCUMENT_LIMIT,
            "frontend settings snapshot is corrupt",
        )?,
        None => loads_bounded_python_json("{}").map_err(|_| {
            SettingsViewError::Unavailable("empty settings document is unavailable")
        })?,
    };
    if !snapshot.is_object() {
        return Err(SettingsViewError::Invalid(
            "frontend settings snapshot is corrupt",
        ));
    }

    let revision = document_revision(&snapshot)?;
    let policy = public_fields()?;
    let values = project_values(&sections, &snapshot, &policy)?;
    let settings = settings_object(PyValue::Array(sections), values, revision);
    let response = if catalog {
        catalog_object(&presentation, settings)?
    } else {
        settings
    };

    dumps_python_json_bounded(&response, OUTPUT_LIMIT).map_err(output_codec_error)
}

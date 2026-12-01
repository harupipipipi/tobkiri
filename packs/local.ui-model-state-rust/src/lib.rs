//! Original UI model settings projection and atomic mutation preparation.

use ordered_python_compat::{
    CodecError, PyValue, dumps, dumps_pretty_document, loads, loads_finite_python_json,
    loads_python_json, pystr, pystrip, pytruthy,
};
use sha2::{Digest, Sha256};
use std::{error::Error, fmt};

#[cfg(feature = "component")]
mod component;
#[cfg(test)]
mod tests;

const REVISION: &str = "_settings_revision";
const REVISIONS: &str = "_state_revisions";
const RECEIPTS: &str = "_mutation_receipts";
const MAX_RECEIPTS: usize = 64;
const DOCUMENT_LIMIT: usize = 1024 * 1024;
const REQUEST_LIMIT: usize = 16 * 1024;

/// Typed failures from a read or mutation preparation.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelStateError {
    Denied(&'static str),
    Invalid(&'static str),
    Corrupt(&'static str),
    RevisionConflict { expected: u64, current: u64 },
    IdempotencyConflict,
    LegacyCodec,
    Capacity,
}

impl fmt::Display for ModelStateError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(message) | Self::Invalid(message) | Self::Corrupt(message) => {
                output.write_str(message)
            }
            Self::RevisionConflict { expected, current } => {
                write!(
                    output,
                    "state revision conflict: expected {expected}, current {current}"
                )
            }
            Self::IdempotencyConflict => {
                output.write_str("idempotency_key was already used for a different mutation")
            }
            Self::LegacyCodec => output.write_str("settings require the original JSON codec"),
            Self::Capacity => output.write_str("model settings exceed the bounded calculation"),
        }
    }
}

impl Error for ModelStateError {}

type Result<T> = std::result::Result<T, ModelStateError>;
type Fields = Vec<(String, PyValue)>;

fn object<const N: usize>(pairs: [(&str, PyValue); N]) -> PyValue {
    PyValue::object(pairs.map(|(name, value)| (name.into(), value)))
}

fn text(value: impl Into<String>) -> PyValue {
    PyValue::String(value.into())
}

fn set(fields: &mut Fields, name: &str, value: PyValue) {
    if let Some((_, old)) = fields.iter_mut().find(|(key, _)| key == name) {
        *old = value;
    } else {
        fields.push((name.into(), value));
    }
}

fn take_field(fields: &mut Fields, name: &str) -> Option<PyValue> {
    fields
        .iter_mut()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.take())
}

fn codec(error: CodecError) -> ModelStateError {
    match error {
        CodecError::Invalid | CodecError::NonFinite | CodecError::IntegerLimit => {
            ModelStateError::LegacyCodec
        }
        CodecError::ByteLimit | CodecError::NodeLimit | CodecError::Resource => {
            ModelStateError::Capacity
        }
    }
}

fn digest(value: &PyValue) -> Result<String> {
    // Every caller constructs the small, flat digest object in sorted order.
    Ok(format!(
        "sha256:{:x}",
        Sha256::digest(dumps(value).map_err(codec)?)
    ))
}

fn identity(profile: &str, principal: &str) -> Result<(String, String)> {
    if profile.is_empty() || principal.is_empty() {
        return Err(ModelStateError::Denied(
            "state operation caller is unavailable",
        ));
    }
    if profile.len().saturating_add(principal.len()) > REQUEST_LIMIT {
        return Err(ModelStateError::Capacity);
    }
    let namespace = digest(&object([
        ("caller", text(principal)),
        ("kind", text("model")),
        ("profile_id", text(profile)),
    ]))?;
    let state_ref = format!("tobkiri.ui.model:{namespace}");
    Ok((namespace, state_ref))
}

fn load_document(document: Option<&str>) -> Result<PyValue> {
    let Some(document) = document else {
        return Ok(PyValue::Object(Vec::new()));
    };
    if document.len() > DOCUMENT_LIMIT {
        return Err(ModelStateError::Capacity);
    }
    let corrupt = ModelStateError::Corrupt("frontend settings snapshot is corrupt");
    let value = match loads_finite_python_json(document) {
        Ok(value) => value,
        Err(error @ (CodecError::Invalid | CodecError::NonFinite)) => {
            return match loads_python_json(document) {
                Ok(value) if value.is_object() => Err(codec(error)),
                Ok(_) | Err(CodecError::Invalid) => Err(corrupt),
                Err(compatibility_error) => Err(codec(compatibility_error)),
            };
        }
        Err(error) => return Err(codec(error)),
    };
    if value.as_object().is_none() {
        return Err(corrupt);
    }
    Ok(value)
}

fn revision(value: Option<&PyValue>) -> Result<u64> {
    if let Some(PyValue::Int(value)) = value
        && !value.starts_with('-')
    {
        return value.parse().map_err(|_| ModelStateError::LegacyCodec);
    }
    Ok(0)
}

fn projected_string(models: Option<&PyValue>, field: &str, fallback: &str) -> PyValue {
    text(
        match models
            .and_then(|models| models.get(field))
            .filter(|value| pytruthy(value))
        {
            Some(value) => pystr(value),
            None => fallback.to_owned(),
        },
    )
}

/// Project the original state response from one atomic snapshot.
pub fn read_state(profile: &str, principal: &str, document: Option<&str>) -> Result<String> {
    let (namespace, state_ref) = identity(profile, principal)?;
    let document = load_document(document)?;
    let current = revision(
        document
            .get(REVISIONS)
            .and_then(|values| values.get(&state_ref)),
    )?;
    let models = document.get("models");
    let strategy = models
        .and_then(|models| models.get("strategy_reference"))
        .and_then(PyValue::as_str)
        .filter(|value| !value.is_empty())
        .map_or(PyValue::Null, text);
    dumps(&object([
        ("namespace", text(namespace)),
        ("revision", PyValue::Int(current.to_string())),
        (
            "values",
            object([
                (
                    "preferred_model",
                    projected_string(models, "preferred_model", "stub/default"),
                ),
                (
                    "thinking_level",
                    projected_string(models, "thinking_level", "medium"),
                ),
                ("strategy_reference", strategy),
            ]),
        ),
    ]))
    .map_err(codec)
}

fn valid_identifier(value: &str) -> bool {
    (8..=256).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn normalized_value(kind: &str, value: Option<&PyValue>) -> Result<PyValue> {
    let string = value.and_then(PyValue::as_str);
    match kind {
        "preferred_model" => string
            .filter(|raw| raw.chars().count() <= 256)
            .map(pystrip)
            .filter(|value| !value.is_empty())
            .map(text)
            .ok_or(ModelStateError::Invalid("preferred model is invalid")),
        "thinking_level" => string
            .filter(|value| matches!(*value, "none" | "low" | "medium" | "high" | "xhigh"))
            .map(text)
            .ok_or(ModelStateError::Invalid("thinking level is invalid")),
        "strategy_reference" if matches!(value, None | Some(PyValue::Null)) => Ok(PyValue::Null),
        "strategy_reference" => string
            .filter(|value| valid_identifier(value))
            .map(text)
            .ok_or(ModelStateError::Invalid("strategy reference is invalid")),
        _ => Err(ModelStateError::Invalid(
            "model mutation kind is unsupported",
        )),
    }
}

fn require_strategy(catalog: Option<&str>, reference: &str) -> Result<()> {
    let unavailable = ModelStateError::Denied("strategy catalog is unavailable");
    let catalog = loads(catalog.ok_or(ModelStateError::Denied("strategy catalog is unavailable"))?)
        .map_err(codec)?;
    let strategies = catalog
        .get("strategies")
        .and_then(PyValue::as_array)
        .ok_or(unavailable)?;
    let count = strategies
        .iter()
        .filter(|strategy| {
            strategy.get("strategy_reference").and_then(PyValue::as_str) == Some(reference)
        })
        .count();
    if count != 1 {
        return Err(ModelStateError::Denied("selected strategy is unavailable"));
    }
    Ok(())
}

/// Stage a state mutation using the Host's observed document and authorized request.
/// A null document in the reply marks a receipt replay and grants no write.
pub fn stage_state(
    profile: &str,
    principal: &str,
    document: Option<&str>,
    request: &str,
    strategy_catalog: Option<&str>,
) -> Result<String> {
    stage_state_inner(profile, principal, request, strategy_catalog, || {
        load_document(document).map(|document| (document, None))
    })
}

/// Stage recovery and a mutation or replay from the same parsed backup.
/// A rejected mutation still proposes the validated backup with its rejection class.
/// The Host retains responsibility for authorizing and publishing both documents.
pub fn stage_recovery(
    profile: &str,
    principal: &str,
    backup: &str,
    request: &str,
    strategy_catalog: Option<&str>,
) -> Result<String> {
    stage_state_inner(profile, principal, request, strategy_catalog, || {
        let document = load_document(Some(backup))?;
        let restored = dumps_pretty_document(&document, DOCUMENT_LIMIT).map_err(codec)?;
        Ok((document, Some(restored)))
    })
}

fn stage_state_inner(
    profile: &str,
    principal: &str,
    request: &str,
    strategy_catalog: Option<&str>,
    load: impl FnOnce() -> Result<(PyValue, Option<String>)>,
) -> Result<String> {
    let (namespace, state_ref) = identity(profile, principal)?;
    if request.len() > REQUEST_LIMIT {
        return Err(ModelStateError::Capacity);
    }
    let request = loads(request).map_err(codec)?;
    if request.get("profile_id").and_then(PyValue::as_str) != Some(profile) {
        return Err(ModelStateError::Denied(
            "state operation caller is unavailable",
        ));
    }
    let allowed = [
        "profile_id",
        "expected_revision",
        "mutation_id",
        "kind",
        "value",
        "_session_id",
    ];
    if !request.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(key, _)| allowed.contains(&key.as_str()))
    }) || request.get("expected_revision").is_none()
        || request.get("mutation_id").is_none()
    {
        return Err(ModelStateError::Denied("state write request is invalid"));
    }
    let Some(PyValue::Int(expected)) = request
        .get("expected_revision")
        .filter(|value| matches!(value, PyValue::Int(value) if !value.starts_with('-')))
    else {
        return Err(ModelStateError::Invalid(
            "state mutation control is invalid",
        ));
    };
    let expected = expected.parse().map_err(|_| ModelStateError::LegacyCodec)?;
    let mutation_id = request
        .get("mutation_id")
        .and_then(PyValue::as_str)
        .filter(|value| valid_identifier(value))
        .ok_or(ModelStateError::Invalid(
            "state mutation control is invalid",
        ))?;
    let kind = request
        .get("kind")
        .and_then(PyValue::as_str)
        .unwrap_or_default();
    let value = normalized_value(kind, request.get("value"))?;
    if kind == "strategy_reference"
        && let Some(reference) = value.as_str()
    {
        require_strategy(strategy_catalog, reference)?;
    }
    let fingerprint = digest(&object([("kind", text(kind)), ("value", value.clone())]))?;
    let receipt = digest(&object([
        ("input", text(&fingerprint)),
        ("mutation_id", text(mutation_id)),
        ("namespace", text(&namespace)),
    ]))?;

    let (document, restored_document) = load()?;
    let mutation = (|| -> Result<(Option<String>, PyValue)> {
        let mut fields = document.into_object().expect("validated settings object");
        let mut receipts = match take_field(&mut fields, RECEIPTS) {
            Some(value) => value.into_object().ok_or(ModelStateError::Corrupt(
                "settings mutation receipts are corrupt",
            ))?,
            None => Vec::new(),
        };
        if let Some((_, previous)) = receipts.iter().find(|(key, _)| key == mutation_id) {
            let mut result = previous
                .get("result")
                .and_then(PyValue::as_object)
                .ok_or(ModelStateError::Corrupt(
                    "settings mutation receipt is corrupt",
                ))?
                .to_vec();
            if previous.get("fingerprint").and_then(PyValue::as_str) != Some(fingerprint.as_str())
                || previous
                    .get("result")
                    .and_then(|value| value.get("state_ref"))
                    .and_then(PyValue::as_str)
                    != Some(state_ref.as_str())
            {
                return Err(ModelStateError::IdempotencyConflict);
            }
            set(&mut result, "idempotent_replay", PyValue::Bool(true));
            return Ok((None, PyValue::Object(result)));
        }
        let mut revisions = take_field(&mut fields, REVISIONS)
            .and_then(PyValue::into_object)
            .unwrap_or_default();
        let current = revision(
            revisions
                .iter()
                .find(|(key, _)| key == &state_ref)
                .map(|(_, value)| value),
        )?;
        if expected != current {
            return Err(ModelStateError::RevisionConflict { expected, current });
        }
        let next = current.checked_add(1).ok_or(ModelStateError::LegacyCodec)?;
        let document_revision = revision(
            fields
                .iter()
                .find(|(key, _)| key == REVISION)
                .map(|(_, value)| value),
        )?
        .checked_add(1)
        .ok_or(ModelStateError::LegacyCodec)?;

        let mut models = take_field(&mut fields, "models")
            .and_then(PyValue::into_object)
            .unwrap_or_default();
        set(&mut models, kind, value.clone());
        if kind == "preferred_model" {
            set(&mut models, "main_model", value.clone());
            let mut slots = take_field(&mut models, "model_slots")
                .and_then(PyValue::into_object)
                .unwrap_or_default();
            set(&mut slots, "main", value.clone());
            set(&mut models, "model_slots", PyValue::Object(slots));
        }
        set(&mut fields, "models", PyValue::Object(models));
        set(&mut revisions, &state_ref, PyValue::Int(next.to_string()));
        set(&mut fields, REVISIONS, PyValue::Object(revisions));
        set(
            &mut fields,
            REVISION,
            PyValue::Int(document_revision.to_string()),
        );

        let settled = object([
            ("kind", text(kind)),
            ("value", value),
            ("namespace", text(namespace)),
            ("mutation_id", text(mutation_id)),
            ("receipt", text(receipt)),
            ("state_ref", text(state_ref)),
            ("revision", PyValue::Int(next.to_string())),
            (
                "document_revision",
                PyValue::Int(document_revision.to_string()),
            ),
            ("idempotent_replay", PyValue::Bool(false)),
        ]);
        receipts.push((
            mutation_id.to_owned(),
            object([
                ("fingerprint", text(fingerprint)),
                ("result", settled.clone()),
            ]),
        ));
        let excess = receipts.len().saturating_sub(MAX_RECEIPTS);
        receipts.drain(..excess);
        set(&mut fields, RECEIPTS, PyValue::Object(receipts));
        let replacement =
            dumps_pretty_document(&PyValue::Object(fields), DOCUMENT_LIMIT).map_err(codec)?;
        Ok((Some(replacement), settled))
    })();
    match mutation {
        Ok((document, result)) => stage_reply(restored_document, document, result),
        Err(error) => {
            let rejection = match &error {
                ModelStateError::RevisionConflict { .. } | ModelStateError::IdempotencyConflict => {
                    "conflict"
                }
                ModelStateError::Corrupt(_) => "invalid",
                _ => return Err(error),
            };
            let Some(restored) = restored_document else {
                return Err(error);
            };
            dumps(&object([
                ("restored_document", text(restored)),
                ("rejection", text(rejection)),
            ]))
            .map_err(codec)
        }
    }
}

fn stage_reply(
    restored_document: Option<String>,
    document: Option<String>,
    result: PyValue,
) -> Result<String> {
    let mut fields = Vec::with_capacity(3);
    if let Some(restored) = restored_document {
        fields.push(("restored_document".into(), text(restored)));
    }
    fields.push(("document".into(), document.map_or(PyValue::Null, text)));
    fields.push(("result".into(), result));
    dumps(&PyValue::Object(fields)).map_err(codec)
}

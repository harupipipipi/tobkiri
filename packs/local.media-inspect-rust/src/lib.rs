//! Pure planning and public-result projection for read-only media inspection.
//!
//! Workspace selection, file access, and the pre- and post-read checks remain
//! owned by the Host. The component accepts only the original public request
//! fields and returns the exact child File Inspect request as opaque JSON.

use ordered_python_compat::{
    CodecError, PyValue, PythonJson, dumps_sorted_owned_bounded, loads, loads_python_json, pyint,
    pystr, pystrip, pytruthy,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::fmt;

#[cfg(feature = "component")]
mod component;

/// Maximum input or output UTF-8 frame, including JSON escaping overhead for
/// a four-MiB document returned by File Inspect.
pub const MAX_FRAME_BYTES: usize = 6 * 4 * 1024 * 1024 + 64 * 1024;

/// Maximum source text read by the legacy document inspection operation.
pub const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;

const TEXT_SUFFIXES: &[&str] = &[
    ".txt",
    ".md",
    ".markdown",
    ".json",
    ".csv",
    ".tsv",
    ".yaml",
    ".yml",
    ".xml",
    ".html",
];
const IMAGE_SUFFIXES: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tiff", ".svg",
];
const AUDIO_SUFFIXES: &[&str] = &[".wav", ".mp3", ".m4a", ".aac", ".flac", ".ogg"];
const VIDEO_SUFFIXES: &[&str] = &[".mp4", ".mov", ".mkv", ".webm", ".avi"];

/// Invalid input, a bounded-resource failure, or an exceeded legacy limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectError {
    /// The request or File Inspect result does not match the legacy contract.
    Invalid,
    /// A serialized frame or a document exceeds its bounded byte limit.
    LimitExceeded,
    /// A bounded allocation failed.
    Resource,
}

impl InspectError {
    /// Return whether this error should map to a limit-exceeded WIT error.
    pub const fn is_limit(self) -> bool {
        matches!(self, Self::LimitExceeded)
    }
}

impl fmt::Display for InspectError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Invalid => "media inspection input is invalid",
            Self::LimitExceeded => "media inspection input exceeds a legacy limit",
            Self::Resource => "media inspection could not allocate a bounded value",
        })
    }
}

impl std::error::Error for InspectError {}

/// Validate a public inspection request and prepare its File Inspect child call.
///
/// `input` has the exact public fields `name`, `path`, `workspace_id`,
/// `profile_id`, and `encoding`; the latter three may be omitted where the
/// original Python operation permits it. Unknown fields, including workspace
/// authority fields, are rejected. The returned JSON is either
/// `{"request": ...}` for a File Inspect call or `{"result": ...}` for the
/// legacy unsupported-document response. No file access is performed here.
pub fn prepare_inspection(input: &str) -> Result<String, InspectError> {
    if input.len() > MAX_FRAME_BYTES {
        return Err(InspectError::LimitExceeded);
    }
    require_object(input)?;
    let request: PublicRequest<'_> =
        serde_json::from_str(input).map_err(|_| InspectError::Invalid)?;
    let request = normalize_request(request)?;
    let Some(operation) = request.operation else {
        return encode_sorted(unsupported_document(&request), MAX_FRAME_BYTES);
    };
    let child = child_request(&request, operation)?;
    let wrapper = PyValue::object([("request".to_owned(), child)]);
    encode_sorted(wrapper, MAX_FRAME_BYTES)
}

/// Project a bounded File Inspect result to the legacy public response.
///
/// The input is exactly `{"request": <original public request>, "file":
/// <File Inspect result>}`. Output stays JSON text on the private WIT port so
/// nanosecond integers and parsed document values never cross a strict
/// canonical DATA boundary.
pub fn project_result(input: &str) -> Result<String, InspectError> {
    if input.len() > MAX_FRAME_BYTES {
        return Err(InspectError::LimitExceeded);
    }
    require_object(input)?;
    let envelope: ProjectEnvelope<'_> =
        serde_json::from_str(input).map_err(|_| InspectError::Invalid)?;
    require_object(envelope.request.get())?;
    require_object(envelope.file.get())?;
    let request: PublicRequest<'_> =
        serde_json::from_str(envelope.request.get()).map_err(|_| InspectError::Invalid)?;
    let request = normalize_request(request)?;
    let operation = request.operation.ok_or(InspectError::Invalid)?;
    let reply: FileReply<'_> =
        serde_json::from_str(envelope.file.get()).map_err(|_| InspectError::Invalid)?;

    let result = match operation {
        Operation::Document { json } => document_result(&request, reply, json)?,
        Operation::Image => stat_result(&request, reply, "image")?,
        Operation::Audio => stat_result(&request, reply, "audio")?,
        Operation::Recording => stat_result(&request, reply, "recording")?,
    };
    encode_sorted(result, MAX_FRAME_BYTES)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicRequest<'a> {
    #[serde(borrow)]
    name: Option<&'a RawValue>,
    #[serde(borrow)]
    path: Option<&'a RawValue>,
    #[serde(borrow)]
    workspace_id: Option<&'a RawValue>,
    #[serde(borrow)]
    profile_id: Option<&'a RawValue>,
    #[serde(borrow)]
    encoding: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectEnvelope<'a> {
    #[serde(borrow)]
    request: &'a RawValue,
    #[serde(borrow)]
    file: &'a RawValue,
}

#[derive(Deserialize)]
struct FileReply<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    size: Option<&'a RawValue>,
    #[serde(borrow)]
    is_file: Option<&'a RawValue>,
    #[serde(borrow)]
    modified_ns: Option<&'a RawValue>,
}

struct NormalizedRequest {
    path: String,
    suffix: String,
    workspace_id: Option<String>,
    profile_id: String,
    encoding: String,
    operation: Option<Operation>,
}

#[derive(Clone, Copy)]
enum Operation {
    Document { json: bool },
    Image,
    Audio,
    Recording,
}

fn normalize_request(request: PublicRequest<'_>) -> Result<NormalizedRequest, InspectError> {
    let name = decode_field(request.name)?
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or(InspectError::Invalid)?;
    let path_value = decode_field(request.path)?.unwrap_or(PyValue::Null);
    let path_text = if pytruthy(&path_value) {
        pystr(&path_value)
    } else {
        String::new()
    };
    let (path, suffix) = relative_path(&path_text)?;

    let operation = match name.as_str() {
        "document.parse" if TEXT_SUFFIXES.contains(&suffix.as_str()) => Some(Operation::Document {
            json: suffix == ".json",
        }),
        "document.parse" => None,
        "image.inspect" if IMAGE_SUFFIXES.contains(&suffix.as_str()) => Some(Operation::Image),
        "audio.inspect" if AUDIO_SUFFIXES.contains(&suffix.as_str()) => Some(Operation::Audio),
        "recording.inspect" if VIDEO_SUFFIXES.contains(&suffix.as_str()) => {
            Some(Operation::Recording)
        }
        "image.inspect" | "audio.inspect" | "recording.inspect" => {
            return Err(InspectError::Invalid);
        }
        _ => return Err(InspectError::Invalid),
    };

    // The legacy unsupported-document response is returned before it asks for
    // workspace identity, profile, or encoding.
    let Some(operation) = operation else {
        return Ok(NormalizedRequest {
            path,
            suffix,
            workspace_id: None,
            profile_id: "default".to_owned(),
            encoding: "utf-8".to_owned(),
            operation: None,
        });
    };

    let workspace_value = decode_field(request.workspace_id)?.unwrap_or(PyValue::Null);
    let workspace_id = if pytruthy(&workspace_value) {
        pystrip(&pystr(&workspace_value)).to_owned()
    } else {
        String::new()
    };
    if workspace_id.is_empty() {
        return Err(InspectError::Invalid);
    }
    let profile_value = decode_field(request.profile_id)?.unwrap_or(PyValue::Null);
    let profile_id = if pytruthy(&profile_value) {
        pystr(&profile_value)
    } else {
        "default".to_owned()
    };
    let encoding_value = decode_field(request.encoding)?.unwrap_or(PyValue::Null);
    let encoding = if pytruthy(&encoding_value) {
        pystr(&encoding_value)
    } else {
        "utf-8".to_owned()
    };

    Ok(NormalizedRequest {
        path,
        suffix,
        workspace_id: Some(workspace_id),
        profile_id,
        encoding,
        operation: Some(operation),
    })
}

fn decode_field(raw: Option<&RawValue>) -> Result<Option<PyValue>, InspectError> {
    raw.map(|value| loads(value.get()).map_err(codec_error))
        .transpose()
}

fn relative_path(raw: &str) -> Result<(String, String), InspectError> {
    let raw = pystrip(raw);
    if raw.starts_with('/') {
        return Err(InspectError::Invalid);
    }
    let parts = raw
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    if parts.is_empty() || parts.iter().any(|part| *part == "..") {
        return Err(InspectError::Invalid);
    }
    let path = parts.join("/");
    let basename = parts.last().ok_or(InspectError::Invalid)?;
    let suffix = basename
        .rfind('.')
        .filter(|index| *index > 0 && *index + 1 < basename.len())
        .map_or_else(String::new, |index| basename[index..].to_lowercase());
    Ok((path, suffix))
}

fn child_request(
    request: &NormalizedRequest,
    operation: Operation,
) -> Result<PyValue, InspectError> {
    let workspace_id = request
        .workspace_id
        .as_ref()
        .ok_or(InspectError::Invalid)?
        .clone();
    let (name, max_bytes) = match operation {
        Operation::Document { .. } => ("read", Some(MAX_TEXT_BYTES)),
        Operation::Image | Operation::Audio | Operation::Recording => ("stat", None),
    };
    let mut fields = vec![
        ("name".to_owned(), PyValue::String(name.to_owned())),
        (
            "profile_id".to_owned(),
            PyValue::String(request.profile_id.clone()),
        ),
        ("workspace_id".to_owned(), PyValue::String(workspace_id)),
        ("path".to_owned(), PyValue::String(request.path.clone())),
    ];
    if let Some(max_bytes) = max_bytes {
        fields.push(("max_bytes".to_owned(), PyValue::Int(max_bytes.to_string())));
        fields.push((
            "encoding".to_owned(),
            PyValue::String(request.encoding.clone()),
        ));
    }
    Ok(PyValue::object(fields))
}

fn unsupported_document(request: &NormalizedRequest) -> PyValue {
    PyValue::object([(
        "result".to_owned(),
        PyValue::object([
            (
                "error_type".to_owned(),
                PyValue::String("document_decoder_not_installed".to_owned()),
            ),
            ("path".to_owned(), PyValue::String(request.path.clone())),
            (
                "status".to_owned(),
                PyValue::String("unavailable".to_owned()),
            ),
            ("success".to_owned(), PyValue::Bool(false)),
            ("suffix".to_owned(), PyValue::String(request.suffix.clone())),
        ]),
    )])
}

fn document_result(
    request: &NormalizedRequest,
    reply: FileReply<'_>,
    json: bool,
) -> Result<PyValue, InspectError> {
    let content = content_string(reply.content)?;
    let content = if json {
        let parsed = loads_python_json(&content).map_err(codec_error)?;
        python_json_to_value(parsed)?
    } else {
        PyValue::String(content)
    };
    let size = legacy_integer(reply.size)?;
    Ok(PyValue::object([
        ("content".to_owned(), content),
        (
            "media_type".to_owned(),
            PyValue::String(if json {
                "application/json".to_owned()
            } else {
                "text/plain".to_owned()
            }),
        ),
        ("path".to_owned(), PyValue::String(request.path.clone())),
        ("read_only".to_owned(), PyValue::Bool(true)),
        ("size".to_owned(), size),
        ("status".to_owned(), PyValue::String("ok".to_owned())),
        ("success".to_owned(), PyValue::Bool(true)),
        (
            "workspace_id".to_owned(),
            PyValue::String(
                request
                    .workspace_id
                    .as_ref()
                    .ok_or(InspectError::Invalid)?
                    .clone(),
            ),
        ),
    ]))
}

fn stat_result(
    request: &NormalizedRequest,
    reply: FileReply<'_>,
    kind: &'static str,
) -> Result<PyValue, InspectError> {
    let is_file = decode_field(reply.is_file)?;
    if !matches!(is_file, Some(PyValue::Bool(true))) {
        return Err(InspectError::Invalid);
    }
    let size = legacy_integer(reply.size)?;
    let modified_ns = legacy_integer(reply.modified_ns)?;
    Ok(PyValue::object([
        ("decoded".to_owned(), PyValue::Bool(false)),
        ("kind".to_owned(), PyValue::String(kind.to_owned())),
        ("modified_ns".to_owned(), modified_ns),
        ("path".to_owned(), PyValue::String(request.path.clone())),
        ("read_only".to_owned(), PyValue::Bool(true)),
        ("size".to_owned(), size),
        ("status".to_owned(), PyValue::String("ok".to_owned())),
        ("suffix".to_owned(), PyValue::String(request.suffix.clone())),
        ("success".to_owned(), PyValue::Bool(true)),
        (
            "workspace_id".to_owned(),
            PyValue::String(
                request
                    .workspace_id
                    .as_ref()
                    .ok_or(InspectError::Invalid)?
                    .clone(),
            ),
        ),
    ]))
}

fn content_string(raw: Option<&RawValue>) -> Result<String, InspectError> {
    let content = match raw {
        None => String::new(),
        Some(raw) if raw.get().starts_with('"') => {
            serde_json::from_str::<String>(raw.get()).map_err(|_| InspectError::Invalid)?
        }
        Some(raw) => {
            let content = loads(raw.get()).map_err(codec_error)?;
            if pytruthy(&content) {
                pystr(&content)
            } else {
                String::new()
            }
        }
    };
    if content.len() > MAX_TEXT_BYTES {
        return Err(InspectError::LimitExceeded);
    }
    Ok(content)
}

fn require_object(input: &str) -> Result<(), InspectError> {
    if input.trim_start().starts_with('{') {
        Ok(())
    } else {
        Err(InspectError::Invalid)
    }
}

fn legacy_integer(raw: Option<&RawValue>) -> Result<PyValue, InspectError> {
    let Some(raw) = raw else {
        return Ok(PyValue::Int("0".to_owned()));
    };
    let value = loads(raw.get()).map_err(codec_error)?;
    if !pytruthy(&value) {
        return Ok(PyValue::Int("0".to_owned()));
    }
    let integer = pyint(&value).map_err(|_| InspectError::Invalid)?;
    Ok(PyValue::Int(integer))
}

fn python_json_to_value(value: PythonJson) -> Result<PyValue, InspectError> {
    let wrapper = PythonJson::object([("value".to_owned(), value)]);
    wrapper
        .decode_field("value")
        .map_err(codec_error)?
        .ok_or(InspectError::Invalid)
}

fn codec_error(error: CodecError) -> InspectError {
    match error {
        CodecError::ByteLimit | CodecError::NodeLimit | CodecError::IntegerLimit => {
            InspectError::LimitExceeded
        }
        CodecError::Resource => InspectError::Resource,
        CodecError::Invalid | CodecError::NonFinite => InspectError::Invalid,
    }
}

fn encode_sorted(value: PyValue, maximum: usize) -> Result<String, InspectError> {
    dumps_sorted_owned_bounded(value, maximum).map_err(codec_error)
}

const _: () = assert!(MAX_FRAME_BYTES <= 64 * 1024 * 1024);

#[cfg(test)]
mod tests;

use crate::PyValue;
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt, io,
};
use tobkiri_canon::{CanonValue, Variant};

pub const MAX_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_NODES: usize = 100_000;
pub const MAX_INTEGER_DIGITS: usize = 4300;
const MAX_FIELD_SELECTION_DEPTH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    Invalid,
    NonFinite,
    ByteLimit,
    NodeLimit,
    IntegerLimit,
    Resource,
}
impl fmt::Display for CodecError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Invalid => "outside ordered-finite-json-v2 domain",
            Self::NonFinite => "JSON floats must be finite",
            Self::ByteLimit => "JSON document exceeds 4 MiB UTF-8",
            Self::NodeLimit => "JSON node count exceeds 100000",
            Self::IntegerLimit => "JSON integer exceeds 4300 decimal digits",
            Self::Resource => "ordered JSON allocation failed",
        })
    }
}
impl Error for CodecError {}

/// A Python-JSON subtree retained until the ordered output encoder visits it.
/// Its opaque strings and keys may contain Python's non-scalar code points;
/// they are private and cannot enter `PyValue`'s public scalar-string domain.
pub struct PythonJson(PythonJsonNode);

enum PythonJsonNode {
    Native(PyValue),
    // In this private tree only, literal backslashes are doubled and lone
    // surrogates are represented by canonical `\uXXXX` tokens. This encoding
    // is injective, including for keys, so dict replacement uses Python's
    // decoded-code-point equality without substituting a Unicode scalar.
    Opaque(PyValue),
    Array(Vec<PythonJson>),
    Object(Vec<(String, PythonJson)>),
}

impl fmt::Debug for PythonJson {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("PythonJson(..)")
    }
}

impl Clone for PythonJson {
    fn clone(&self) -> Self {
        enum Task<'a> {
            Value(&'a PythonJson),
            Array(usize),
            Object(&'a [(String, PythonJson)]),
        }

        let mut tasks = vec![Task::Value(self)];
        let mut values = Vec::new();
        while let Some(task) = tasks.pop() {
            match task {
                Task::Value(value) => match &value.0 {
                    PythonJsonNode::Native(value) => {
                        values.push(Self(PythonJsonNode::Native(value.clone())));
                    }
                    PythonJsonNode::Opaque(value) => {
                        values.push(Self(PythonJsonNode::Opaque(value.clone())));
                    }
                    PythonJsonNode::Array(children) => {
                        tasks.push(Task::Array(children.len()));
                        tasks.extend(children.iter().rev().map(Task::Value));
                    }
                    PythonJsonNode::Object(fields) => {
                        tasks.push(Task::Object(fields));
                        tasks.extend(fields.iter().rev().map(|(_, value)| Task::Value(value)));
                    }
                },
                Task::Array(length) => {
                    let children = values.split_off(values.len() - length);
                    values.push(Self(PythonJsonNode::Array(children)));
                }
                Task::Object(fields) => {
                    let children = values.split_off(values.len() - fields.len());
                    values.push(Self(PythonJsonNode::Object(
                        fields
                            .iter()
                            .map(|(key, _)| key.clone())
                            .zip(children)
                            .collect(),
                    )));
                }
            }
        }
        values.pop().expect("one cloned root")
    }
}

impl PythonJson {
    pub fn array(values: Vec<Self>) -> Self {
        Self(PythonJsonNode::Array(values))
    }

    pub fn object(entries: impl IntoIterator<Item = (String, Self)>) -> Self {
        let mut output: Vec<(String, Self)> = Vec::new();
        for (key, value) in entries {
            if let Some((_, current)) = output.iter_mut().find(|(name, _)| name == &key) {
                *current = value;
            } else {
                output.push((key, value));
            }
        }
        Self(PythonJsonNode::Object(output))
    }

    pub fn is_object(&self) -> bool {
        match &self.0 {
            PythonJsonNode::Native(value) | PythonJsonNode::Opaque(value) => {
                value.as_object().is_some()
            }
            PythonJsonNode::Object(_) => true,
            PythonJsonNode::Array(_) => false,
        }
    }

    /// Return the number of entries in a Python dictionary.
    pub fn object_len(&self) -> Option<usize> {
        match &self.0 {
            PythonJsonNode::Native(value) | PythonJsonNode::Opaque(value) => {
                value.as_object().map(|fields| fields.len())
            }
            PythonJsonNode::Object(fields) => Some(fields.len()),
            PythonJsonNode::Array(_) => None,
        }
    }

    /// Return whether this value is a Python list.
    pub fn is_array(&self) -> bool {
        match &self.0 {
            PythonJsonNode::Native(value) | PythonJsonNode::Opaque(value) => {
                value.as_array().is_some()
            }
            PythonJsonNode::Array(_) => true,
            PythonJsonNode::Object(_) => false,
        }
    }

    /// Clone an object field while retaining any opaque Python JSON values.
    pub fn get_field(&self, key: &str) -> Option<Self> {
        match &self.0 {
            PythonJsonNode::Native(value) => value
                .get(key)
                .cloned()
                .map(|value| Self(PythonJsonNode::Native(value))),
            PythonJsonNode::Opaque(value) => opaque_field(value, key)
                .cloned()
                .map(|value| Self(PythonJsonNode::Opaque(value))),
            PythonJsonNode::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone()),
            PythonJsonNode::Array(_) => None,
        }
    }

    /// Check whether an object has the named field.
    pub fn has_field(&self, key: &str) -> bool {
        match &self.0 {
            PythonJsonNode::Native(value) => value.get(key).is_some(),
            PythonJsonNode::Opaque(value) => opaque_field(value, key).is_some(),
            PythonJsonNode::Object(fields) => fields.iter().any(|(name, _)| name == key),
            PythonJsonNode::Array(_) => false,
        }
    }

    /// Select one nested dictionary field without decoding unrelated values.
    ///
    /// This is useful for legacy documents where an unused sibling can contain
    /// a Python JSON value outside the finite native JSON domain. The returned
    /// subtree retains those values opaquely for ordered output encoding.
    pub fn get_nested_field(&self, section: &str, key: &str) -> Option<Self> {
        match &self.0 {
            PythonJsonNode::Native(value) => value
                .get(section)
                .and_then(|section| section.get(key))
                .cloned()
                .map(|value| Self(PythonJsonNode::Native(value))),
            PythonJsonNode::Opaque(value) => opaque_field(value, section)
                .and_then(|section| opaque_field(section, key))
                .cloned()
                .map(|value| Self(PythonJsonNode::Opaque(value))),
            PythonJsonNode::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == section)
                .and_then(|(_, section)| section.get_field(key)),
            PythonJsonNode::Array(_) => None,
        }
    }

    /// Consume a Python list into values while retaining opaque subtrees.
    pub fn into_array_elements(mut self) -> Option<Vec<Self>> {
        let node = std::mem::replace(&mut self.0, PythonJsonNode::Native(PyValue::Null));
        match node {
            PythonJsonNode::Native(value) => value.into_array().map(|values| {
                values
                    .into_iter()
                    .map(|value| Self(PythonJsonNode::Native(value)))
                    .collect()
            }),
            PythonJsonNode::Opaque(value) => value.into_array().map(|values| {
                values
                    .into_iter()
                    .map(|value| Self(PythonJsonNode::Opaque(value)))
                    .collect()
            }),
            PythonJsonNode::Array(values) => Some(values),
            PythonJsonNode::Object(fields) => {
                drop(fields);
                None
            }
        }
    }

    /// Check a top-level string field without admitting opaque Python data to
    /// the scalar-string domain.
    pub fn string_field_eq(&self, key: &str, expected: &str) -> bool {
        match &self.0 {
            PythonJsonNode::Native(value) => {
                value.get(key).and_then(PyValue::as_str) == Some(expected)
            }
            PythonJsonNode::Opaque(value) => opaque_field(value, key)
                .and_then(PyValue::as_str)
                .is_some_and(|value| opaque_string_eq(value, expected)),
            PythonJsonNode::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .is_some_and(|(_, value)| match &value.0 {
                    PythonJsonNode::Native(value) => value.as_str() == Some(expected),
                    PythonJsonNode::Opaque(value) => value
                        .as_str()
                        .is_some_and(|value| opaque_string_eq(value, expected)),
                    _ => false,
                }),
            PythonJsonNode::Array(_) => false,
        }
    }

    /// Check whether a top-level field is a Python dictionary.
    pub fn has_object_field(&self, key: &str) -> bool {
        match &self.0 {
            PythonJsonNode::Native(value) => value.get(key).and_then(PyValue::as_object).is_some(),
            PythonJsonNode::Opaque(value) => opaque_field(value, key)
                .and_then(PyValue::as_object)
                .is_some(),
            PythonJsonNode::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .is_some_and(|(_, value)| value.is_object()),
            PythonJsonNode::Array(_) => false,
        }
    }

    /// Decode a single field into the bounded, finite JSON domain. Other
    /// fields may remain opaque and do not affect this conversion.
    pub fn decode_field(&self, key: &str) -> Result<Option<PyValue>, CodecError> {
        let field = match &self.0 {
            PythonJsonNode::Native(value) => return Ok(value.get(key).cloned()),
            PythonJsonNode::Opaque(value) => {
                opaque_field(value, key).map(|value| Part::Value(value, true))
            }
            PythonJsonNode::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| Part::PythonJson(value)),
            PythonJsonNode::Array(_) => None,
        };
        field
            .map(|field| encode(field, MAX_BYTES, Layout::Compact).and_then(|text| loads(&text)))
            .transpose()
    }
}

fn opaque_field<'a>(value: &'a PyValue, key: &str) -> Option<&'a PyValue> {
    value
        .as_object()?
        .iter()
        .find(|(name, _)| opaque_string_eq(name, key))
        .map(|(_, value)| value)
}

fn opaque_string_eq(encoded: &str, expected: &str) -> bool {
    let mut encoded = encoded.chars();
    for character in expected.chars() {
        if encoded.next() != Some(character) || (character == '\\' && encoded.next() != Some('\\'))
        {
            return false;
        }
    }
    encoded.next().is_none()
}

impl From<PyValue> for PythonJson {
    fn from(value: PyValue) -> Self {
        Self(PythonJsonNode::Native(value))
    }
}

impl Drop for PythonJson {
    fn drop(&mut self) {
        fn children(value: &mut PythonJson, pending: &mut Vec<PythonJson>) {
            match &mut value.0 {
                PythonJsonNode::Array(values) => {
                    if pending.is_empty() {
                        std::mem::swap(pending, values);
                    } else {
                        pending.append(values);
                    }
                }
                PythonJsonNode::Object(entries) => {
                    pending.extend(entries.drain(..).map(|(_, value)| value));
                }
                PythonJsonNode::Native(_) | PythonJsonNode::Opaque(_) => {}
            }
        }
        let mut pending = Vec::new();
        children(self, &mut pending);
        while let Some(mut value) = pending.pop() {
            children(&mut value, &mut pending);
        }
    }
}

fn opaque_push(output: &mut String, text: &str) -> Result<(), CodecError> {
    output
        .try_reserve(text.len())
        .map_err(|_| CodecError::Resource)?;
    output.push_str(text);
    Ok(())
}

fn opaque_scalar(output: &mut String, value: u32) -> Result<(), CodecError> {
    if (0xd800..=0xdfff).contains(&value) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        output.try_reserve(6).map_err(|_| CodecError::Resource)?;
        output.push_str("\\u");
        for shift in [12, 8, 4, 0] {
            output.push(char::from(HEX[((value >> shift) & 0xf) as usize]));
        }
    } else {
        let value = char::from_u32(value).ok_or(CodecError::Invalid)?;
        if value == '\\' {
            opaque_push(output, "\\\\")?;
        } else {
            output
                .try_reserve(value.len_utf8())
                .map_err(|_| CodecError::Resource)?;
            output.push(value);
        }
    }
    Ok(())
}

fn hex_quad(text: &str) -> Result<u32, CodecError> {
    u32::from_str_radix(text, 16).map_err(|_| CodecError::Invalid)
}

/// Decode the ordinary json.loads string domain, including unpaired UTF-16
/// escapes. RawValue checks JSON syntax without requiring Unicode scalars.
fn opaque_string(token: &str) -> Result<String, CodecError> {
    serde_json::from_str::<&RawValue>(token).map_err(|_| CodecError::Invalid)?;
    let text = &token[1..token.len() - 1];
    let mut output = String::new();
    let mut position = 0;
    while position < text.len() {
        let character = text[position..].chars().next().ok_or(CodecError::Invalid)?;
        position += character.len_utf8();
        if character != '\\' {
            opaque_scalar(&mut output, character as u32)?;
            continue;
        }
        let escape = *text.as_bytes().get(position).ok_or(CodecError::Invalid)?;
        position += 1;
        let value = match escape {
            b'"' => '"' as u32,
            b'\\' => '\\' as u32,
            b'/' => '/' as u32,
            b'b' => 8,
            b'f' => 12,
            b'n' => '\n' as u32,
            b'r' => '\r' as u32,
            b't' => '\t' as u32,
            b'u' => {
                let quad = text
                    .get(position..position + 4)
                    .ok_or(CodecError::Invalid)?;
                let mut value = hex_quad(quad)?;
                position += 4;
                if (0xd800..=0xdbff).contains(&value)
                    && text.as_bytes()[position..].starts_with(b"\\u")
                {
                    let low = text
                        .get(position + 2..position + 6)
                        .ok_or(CodecError::Invalid)
                        .and_then(hex_quad)?;
                    if (0xdc00..=0xdfff).contains(&low) {
                        value = 0x10000 + ((value - 0xd800) << 10) + low - 0xdc00;
                        position += 6;
                    }
                }
                value
            }
            _ => return Err(CodecError::Invalid),
        };
        opaque_scalar(&mut output, value)?;
    }
    Ok(output)
}

pub(crate) fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .into();
    }
    // Use the already tested Core primitive for one finite scalar. It has no
    // object-order, nesting or integer policy to apply to this pack-owned tree.
    String::from_utf8(
        tobkiri_canon::encode(&CanonValue::Float(value), Variant::LegacyFloat)
            .expect("finite scalar is inside the LegacyFloat domain"),
    )
    .expect("canonical finite float spelling is ASCII")
}

fn visit(nodes: &mut usize) -> Result<(), CodecError> {
    *nodes += 1;
    if *nodes > MAX_NODES {
        Err(CodecError::NodeLimit)
    } else {
        Ok(())
    }
}

fn integer(token: &str) -> Result<String, CodecError> {
    let digits = token.strip_prefix('-').unwrap_or(token);
    if digits.len() > MAX_INTEGER_DIGITS {
        return Err(CodecError::IntegerLimit);
    }
    if digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || (digits.len() > 1 && digits.starts_with('0'))
    {
        return Err(CodecError::Invalid);
    }
    Ok(if token == "-0" { "0" } else { token }.into())
}

#[derive(Clone, Copy)]
enum Phase {
    FirstValue,
    Value,
    FirstKey,
    Key,
    Colon,
    Separator,
}
enum Container {
    Array(Vec<PyValue>),
    Object {
        entries: Vec<(String, PyValue)>,
        keys: BTreeSet<String>,
        positions: Option<BTreeMap<String, usize>>,
        pending: Option<String>,
    },
}
struct Frame {
    contents: Container,
    phase: Phase,
}
impl Frame {
    fn end(&self) -> u8 {
        match self.contents {
            Container::Array(_) => b']',
            Container::Object { .. } => b'}',
        }
    }
    fn finish(self) -> PyValue {
        match self.contents {
            Container::Array(values) => PyValue::Array(values),
            Container::Object { entries, .. } => PyValue::Object(entries),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParseMode {
    Strict,
    FinitePython,
    OpaquePython,
    BoundedOpaquePython,
}
impl ParseMode {
    fn is_opaque(self) -> bool {
        matches!(self, Self::OpaquePython | Self::BoundedOpaquePython)
    }
}

struct Parser<'a> {
    input: &'a str,
    position: usize,
    nodes: usize,
    mode: ParseMode,
}
impl Parser<'_> {
    fn visit(&mut self) -> Result<(), CodecError> {
        if self.mode == ParseMode::OpaquePython {
            Ok(())
        } else {
            visit(&mut self.nodes)
        }
    }
    fn whitespace(&mut self) {
        while self
            .input
            .as_bytes()
            .get(self.position)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.position += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.position).copied()
    }
    fn string(&mut self) -> Result<String, CodecError> {
        let start = self.position;
        if self.peek() != Some(b'"') {
            return Err(CodecError::Invalid);
        }
        self.position += 1;
        loop {
            match self.peek() {
                Some(b'"') => {
                    self.position += 1;
                    let token = &self.input[start..self.position];
                    if matches!(
                        self.mode,
                        ParseMode::FinitePython | ParseMode::BoundedOpaquePython
                    ) {
                        let text = &token[1..token.len() - 1];
                        if text.bytes().all(|byte| byte >= b' ' && byte != b'\\') {
                            let mut decoded = String::new();
                            decoded
                                .try_reserve(text.len())
                                .map_err(|_| CodecError::Resource)?;
                            decoded.push_str(text);
                            return Ok(decoded);
                        }
                    }
                    if self.mode.is_opaque() {
                        return opaque_string(token);
                    }
                    return serde_json::from_str(token).map_err(|_| CodecError::Invalid);
                }
                Some(b'\\') => {
                    self.position += 1;
                    if self.peek().is_none() {
                        return Err(CodecError::Invalid);
                    }
                    self.position += 1;
                }
                Some(_) => self.position += 1,
                None => return Err(CodecError::Invalid),
            }
        }
    }
    fn scalar(&mut self) -> Result<PyValue, CodecError> {
        if self.peek() == Some(b'"') {
            return self.string().map(PyValue::String);
        }
        let start = self.position;
        while self.peek().is_some_and(|byte| {
            !matches!(
                byte,
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b':' | b'[' | b']' | b'{' | b'}'
            )
        }) {
            self.position += 1;
        }
        let token = &self.input[start..self.position];
        match token {
            "null" => return Ok(PyValue::Null),
            "true" => return Ok(PyValue::Bool(true)),
            "false" => return Ok(PyValue::Bool(false)),
            "NaN" | "Infinity" | "-Infinity" => {
                return if self.mode.is_opaque() {
                    Ok(PyValue::Float(match token {
                        "NaN" => f64::NAN,
                        "Infinity" => f64::INFINITY,
                        _ => f64::NEG_INFINITY,
                    }))
                } else {
                    Err(CodecError::NonFinite)
                };
            }
            _ => {}
        }
        if matches!(
            self.mode,
            ParseMode::FinitePython | ParseMode::BoundedOpaquePython
        ) && matches!(token.as_bytes(), [b'0'..=b'9'])
        {
            return Ok(PyValue::Int(token.into()));
        }
        // RawValue validates JSON number grammar without converting arbitrary
        // integers to a private serde_json Number map or binary64 first.
        serde_json::from_str::<&RawValue>(token).map_err(|_| CodecError::Invalid)?;
        if !matches!(token.as_bytes().first(), Some(b'-' | b'0'..=b'9')) {
            return Err(CodecError::Invalid);
        }
        if token.bytes().any(|byte| matches!(byte, b'.' | b'e' | b'E')) {
            let value = token.parse::<f64>().map_err(|_| CodecError::Invalid)?;
            if !value.is_finite() && !self.mode.is_opaque() {
                return Err(CodecError::NonFinite);
            }
            Ok(PyValue::Float(value))
        } else {
            integer(token).map(PyValue::Int)
        }
    }
}

fn attach(
    value: PyValue,
    frames: &mut [Frame],
    root: &mut Option<PyValue>,
) -> Result<(), CodecError> {
    if let Some(frame) = frames.last_mut() {
        match &mut frame.contents {
            Container::Array(values) => {
                values.try_reserve(1).map_err(|_| CodecError::Resource)?;
                values.push(value);
            }
            Container::Object {
                entries,
                positions,
                pending,
                ..
            } => {
                let key = pending.take().expect("object value has a decoded key");
                if let Some(index) = positions
                    .as_ref()
                    .and_then(|positions| positions.get(&key))
                    .copied()
                {
                    entries[index].1 = value;
                    frame.phase = Phase::Separator;
                    return Ok(());
                }
                entries.try_reserve(1).map_err(|_| CodecError::Resource)?;
                if let Some(positions) = positions {
                    positions.insert(key.clone(), entries.len());
                }
                entries.push((key, value));
            }
        }
        frame.phase = Phase::Separator;
    } else {
        *root = Some(value);
    }
    Ok(())
}

fn scan_selected_value<'a, const N: usize>(
    parser: &mut Parser<'a>,
    paths: [&[&str]; N],
    active: [Option<usize>; N],
    selected: &mut [Option<&'a str>; N],
    open_containers: usize,
) -> Result<&'a str, CodecError> {
    parser.visit()?;
    parser.whitespace();
    let start = parser.position;
    match parser.peek() {
        Some(b'{') => {
            let depth = open_containers
                .checked_add(1)
                .filter(|depth| *depth <= MAX_FIELD_SELECTION_DEPTH)
                .ok_or(CodecError::NodeLimit)?;
            parser.position += 1;
            scan_selected_object(parser, paths, active, selected, depth)?;
        }
        Some(b'[') => {
            let depth = open_containers
                .checked_add(1)
                .filter(|depth| *depth <= MAX_FIELD_SELECTION_DEPTH)
                .ok_or(CodecError::NodeLimit)?;
            parser.position += 1;
            scan_selected_array(parser, paths, selected, depth)?;
        }
        _ => drop(parser.scalar()?),
    }
    Ok(&parser.input[start..parser.position])
}

fn scan_selected_object<'a, const N: usize>(
    parser: &mut Parser<'a>,
    paths: [&[&str]; N],
    active: [Option<usize>; N],
    selected: &mut [Option<&'a str>; N],
    depth: usize,
) -> Result<(), CodecError> {
    parser.whitespace();
    if parser.peek() == Some(b'}') {
        parser.position += 1;
        return Ok(());
    }

    loop {
        if parser.peek() != Some(b'"') {
            return Err(CodecError::Invalid);
        }
        parser.visit()?;
        let key = parser.string()?;
        parser.whitespace();
        if parser.peek() != Some(b':') {
            return Err(CodecError::Invalid);
        }
        parser.position += 1;

        let mut child_active = [None; N];
        let mut terminal = [false; N];
        for index in 0..N {
            let Some(segment) = active[index] else {
                continue;
            };
            if !paths[index]
                .get(segment)
                .is_some_and(|expected| opaque_string_eq(&key, expected))
            {
                continue;
            }

            // A later duplicate at any prefix replaces the earlier value,
            // including replacing an object that previously contained a hit.
            selected[index] = None;
            if segment + 1 == paths[index].len() {
                terminal[index] = true;
            } else {
                child_active[index] = Some(segment + 1);
            }
        }

        drop(key);
        let span = scan_selected_value(parser, paths, child_active, selected, depth)?;
        for index in 0..N {
            if terminal[index] {
                selected[index] = Some(span);
            }
        }

        parser.whitespace();
        match parser.peek() {
            Some(b',') => {
                parser.position += 1;
                parser.whitespace();
            }
            Some(b'}') => {
                parser.position += 1;
                return Ok(());
            }
            _ => return Err(CodecError::Invalid),
        }
    }
}

fn scan_selected_array<'a, const N: usize>(
    parser: &mut Parser<'a>,
    paths: [&[&str]; N],
    selected: &mut [Option<&'a str>; N],
    depth: usize,
) -> Result<(), CodecError> {
    parser.whitespace();
    if parser.peek() == Some(b']') {
        parser.position += 1;
        return Ok(());
    }

    loop {
        scan_selected_value(parser, paths, [None; N], selected, depth)?;
        parser.whitespace();
        match parser.peek() {
            Some(b',') => {
                parser.position += 1;
                parser.whitespace();
            }
            Some(b']') => {
                parser.position += 1;
                return Ok(());
            }
            _ => return Err(CodecError::Invalid),
        }
    }
}

/// Validate one CPython JSON object while returning borrowed spans for selected
/// dictionary paths. Every key, value, duplicate, and integer is syntax-checked;
/// unselected scalar tokens are discarded immediately. No object tree is retained. Duplicate
/// decoded keys use Python's last-value behavior. A non-object duplicate
/// ancestor clears any earlier descendant match. Spans exclude surrounding
/// whitespace and preserve the exact input spelling, including wrong types.
///
/// The selector accepts at most [`MAX_BYTES`] UTF-8 bytes, [`MAX_NODES`] parsed
/// keys and values, and 256 nested arrays or objects. The root must be an object.
pub fn select_python_json_fields<'a, const N: usize>(
    input: &'a str,
    paths: [&[&str]; N],
) -> Result<[Option<&'a str>; N], CodecError> {
    if input.len() > MAX_BYTES {
        return Err(CodecError::ByteLimit);
    }
    let mut parser = Parser {
        input,
        position: 0,
        nodes: 0,
        mode: ParseMode::BoundedOpaquePython,
    };
    parser.whitespace();
    if parser.peek() != Some(b'{') {
        return Err(CodecError::Invalid);
    }

    let mut active = [None; N];
    for index in 0..N {
        if !paths[index].is_empty() {
            active[index] = Some(0);
        }
    }
    let mut selected = [None; N];
    let root = scan_selected_value(&mut parser, paths, active, &mut selected, 0)?;
    parser.whitespace();
    if parser.position != input.len() {
        return Err(CodecError::Invalid);
    }
    for index in 0..N {
        if paths[index].is_empty() {
            selected[index] = Some(root);
        }
    }
    Ok(selected)
}

fn parse_document(input: &str, mode: ParseMode) -> Result<PyValue, CodecError> {
    if input.len() > MAX_BYTES {
        return Err(CodecError::ByteLimit);
    }
    let mut parser = Parser {
        input,
        position: 0,
        nodes: 0,
        mode,
    };
    let mut frames: Vec<Frame> = Vec::new();
    let mut root = None;
    loop {
        parser.whitespace();
        if frames.is_empty()
            && let Some(value) = root.take()
        {
            return if parser.position == input.len() {
                Ok(value)
            } else {
                Err(CodecError::Invalid)
            };
        }
        let phase = frames.last().map_or(Phase::Value, |frame| frame.phase);
        if matches!(
            phase,
            Phase::Separator | Phase::FirstValue | Phase::FirstKey
        ) && frames
            .last()
            .is_some_and(|frame| parser.peek() == Some(frame.end()))
        {
            parser.position += 1;
            let value = frames.pop().expect("matching close has a frame").finish();
            attach(value, &mut frames, &mut root)?;
            continue;
        }
        match phase {
            Phase::Separator => {
                if parser.peek() != Some(b',') {
                    return Err(CodecError::Invalid);
                }
                parser.position += 1;
                let frame = frames.last_mut().expect("separator is inside a frame");
                frame.phase = match frame.contents {
                    Container::Array(_) => Phase::Value,
                    Container::Object { .. } => Phase::Key,
                };
            }
            Phase::FirstKey | Phase::Key => {
                parser.visit()?;
                let key = parser.string()?;
                let frame = frames.last_mut().expect("key is inside an object");
                if let Container::Object {
                    keys,
                    positions,
                    pending,
                    ..
                } = &mut frame.contents
                {
                    if positions.is_none() && !keys.insert(key.clone()) {
                        return Err(CodecError::Invalid);
                    }
                    *pending = Some(key);
                }
                frame.phase = Phase::Colon;
            }
            Phase::Colon => {
                if parser.peek() != Some(b':') {
                    return Err(CodecError::Invalid);
                }
                parser.position += 1;
                frames.last_mut().expect("colon is inside an object").phase = Phase::Value;
            }
            Phase::FirstValue | Phase::Value => {
                parser.visit()?;
                let contents = match parser.peek() {
                    Some(b'[') => Some((Container::Array(Vec::new()), Phase::FirstValue)),
                    Some(b'{') => Some((
                        Container::Object {
                            entries: Vec::new(),
                            keys: BTreeSet::new(),
                            positions: (mode != ParseMode::Strict).then(BTreeMap::new),
                            pending: None,
                        },
                        Phase::FirstKey,
                    )),
                    _ => None,
                };
                if let Some((contents, phase)) = contents {
                    parser.position += 1;
                    frames.try_reserve(1).map_err(|_| CodecError::Resource)?;
                    frames.push(Frame { contents, phase });
                } else {
                    let value = parser.scalar()?;
                    attach(value, &mut frames, &mut root)?;
                }
            }
        }
    }
}

/// Decode the v2 native JSON domain. Every decoded key occurrence counts as a
/// node, and duplicate decoded keys are rejected as in the canonical Python v2.
/// Traversal has byte/node budgets and no additional fixed nesting policy.
pub fn loads(input: &str) -> Result<PyValue, CodecError> {
    parse_document(input, ParseMode::Strict)
}

/// Read a stored Python JSON document in the bounded finite domain.
/// For duplicate decoded keys, keep the first position and the last value.
/// All occurrences count toward the byte and node bounds, including
/// overwritten values, and every string and number must be representable.
pub fn loads_finite_python_json(input: &str) -> Result<PyValue, CodecError> {
    parse_document(input, ParseMode::FinitePython)
}

/// Parse an opaque argument string already enclosed by bounded ordered DATA.
/// Python JSON retains duplicate-last-value at the first key position and may
/// contain NaN/Infinity and lone surrogates. Neither is rejected before final
/// ordered output traversal. There is no added node or nesting cap here; the
/// enclosing string proves the byte envelope. Syntax/integer errors and real
/// allocation failures still occur during parsing, as in the original stage.
pub fn loads_python_json(input: &str) -> Result<PythonJson, CodecError> {
    parse_document(input, ParseMode::OpaquePython)
        .map(|value| PythonJson(PythonJsonNode::Opaque(value)))
}

/// Parse Python JSON while retaining opaque values and enforcing the standard
/// source node budget. Original occurrences, including overwritten duplicate
/// keys, are charged before dictionary replacement.
pub fn loads_bounded_python_json(input: &str) -> Result<PythonJson, CodecError> {
    parse_document(input, ParseMode::BoundedOpaquePython)
        .map(|value| PythonJson(PythonJsonNode::Opaque(value)))
}

enum Part<'a> {
    Value(&'a PyValue, bool),
    Key(&'a str, bool),
    PythonJson(&'a PythonJson),
    Next,
    Colon,
    Close(&'static str, bool),
}

struct Output {
    text: String,
    maximum: usize,
    indent: Option<usize>,
}

impl Output {
    fn append(&mut self, text: &str) -> Result<(), CodecError> {
        if text.len() > self.maximum - self.text.len() {
            return Err(CodecError::ByteLimit);
        }
        self.text
            .try_reserve(text.len())
            .map_err(|_| CodecError::Resource)?;
        self.text.push_str(text);
        Ok(())
    }

    fn line(&mut self) -> Result<(), CodecError> {
        if let Some(mut depth) = self.indent {
            const SPACES: &str = "                                                                ";
            self.append("\n")?;
            while depth >= SPACES.len() / 2 {
                self.append(SPACES)?;
                depth -= SPACES.len() / 2;
            }
            self.append(&SPACES[..depth * 2])?;
        }
        Ok(())
    }

    fn open(&mut self, delimiter: &str, nonempty: bool) -> Result<(), CodecError> {
        self.append(delimiter)?;
        if nonempty && let Some(depth) = &mut self.indent {
            *depth += 1;
            self.line()?;
        }
        Ok(())
    }

    fn close(&mut self, delimiter: &str, nonempty: bool) -> Result<(), CodecError> {
        if nonempty && let Some(depth) = &mut self.indent {
            *depth -= 1;
            self.line()?;
        }
        self.append(delimiter)
    }
}

struct StringSink<'a> {
    output: &'a mut Output,
    failure: Option<CodecError>,
}
impl io::Write for StringSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // serde_json's string formatter writes valid UTF-8 fragments or ASCII
        // escapes. Its authoritative serializer still chooses every escape.
        let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
        if let Err(error) = self.output.append(text) {
            self.failure = Some(error);
            return Err(io::Error::other("bounded JSON string output failed"));
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn string(output: &mut Output, value: &str) -> Result<(), CodecError> {
    let mut sink = StringSink {
        output,
        failure: None,
    };
    serde_json::to_writer(&mut sink, value).map_err(|_| sink.failure.unwrap_or(CodecError::Invalid))
}

fn opaque_output_string(output: &mut Output, value: &str) -> Result<(), CodecError> {
    let mut decoded = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character == '\\' && characters.next() != Some('\\') {
            // Only an actual lone-surrogate token can take this path. A
            // literal backslash from Python's string was encoded twice.
            return Err(CodecError::Invalid);
        }
        decoded
            .try_reserve(character.len_utf8())
            .map_err(|_| CodecError::Resource)?;
        decoded.push(character);
    }
    string(output, &decoded)
}

/// Encode ordered values with CPython's finite float spelling and UTF-8 JSON
/// string escaping. This uses an explicit traversal stack, as does Python v2.
pub fn dumps(value: &PyValue) -> Result<String, CodecError> {
    dumps_bounded(value, MAX_BYTES)
}

/// Encode ordered compact JSON with a caller-supplied UTF-8 byte ceiling.
pub fn dumps_bounded(value: &PyValue, maximum: usize) -> Result<String, CodecError> {
    encode(
        Part::Value(value, false),
        maximum.min(MAX_BYTES),
        Layout::Compact,
    )
}

/// Encode compact JSON with Python's recursive key ordering.
///
/// The caller supplies the admitted UTF-8 byte budget. Document projections
/// may need more than the usual frame limit when escaping source text.
pub fn dumps_sorted_owned_bounded(
    mut value: PyValue,
    maximum: usize,
) -> Result<String, CodecError> {
    let mut stack = Vec::new();
    stack.try_reserve(1).map_err(|_| CodecError::Resource)?;
    stack.push(&mut value);
    let mut nodes = 0;
    while let Some(node) = stack.pop() {
        visit(&mut nodes)?;
        match node {
            PyValue::Object(fields) => {
                if fields.len() > (MAX_NODES - nodes - stack.len()) / 2 {
                    return Err(CodecError::NodeLimit);
                }
                nodes += fields.len();
                fields.sort_unstable_by(|left, right| left.0.cmp(&right.0));
                stack
                    .try_reserve(fields.len())
                    .map_err(|_| CodecError::Resource)?;
                stack.extend(fields.iter_mut().map(|(_, value)| value));
            }
            PyValue::Array(values) => {
                if values.len() > MAX_NODES - nodes - stack.len() {
                    return Err(CodecError::NodeLimit);
                }
                stack
                    .try_reserve(values.len())
                    .map_err(|_| CodecError::Resource)?;
                stack.extend(values);
            }
            _ => {}
        }
    }
    encode(Part::Value(&value, false), maximum, Layout::Compact)
}

/// Encode a UTF-8 file like Python's `json.dumps(ensure_ascii=False, indent=2)`
/// plus one LF, using the ordered codec's finite scalar domain. Empty objects
/// and arrays remain compact. The byte ceiling includes the final newline.
pub fn dumps_pretty_document(value: &PyValue, maximum: usize) -> Result<String, CodecError> {
    encode(
        Part::Value(value, false),
        maximum.min(MAX_BYTES),
        Layout::Indented,
    )
}

/// Encode mixed native and opaque Python-JSON subtrees in one ordered traversal.
/// Surrogate, nonfinite, byte and node failures are selected only when their
/// original output position is visited, after provider normalization succeeds.
pub fn dumps_python_json(value: &PythonJson) -> Result<String, CodecError> {
    dumps_python_json_bounded(value, MAX_BYTES)
}

/// Encode mixed native and opaque Python JSON within a UTF-8 byte ceiling.
pub fn dumps_python_json_bounded(value: &PythonJson, maximum: usize) -> Result<String, CodecError> {
    encode(
        Part::PythonJson(value),
        maximum.min(MAX_BYTES),
        Layout::Compact,
    )
}

/// Encode fields in their supplied order with Python's default JSON separators.
pub fn dumps_spaced_document(value: &PyValue, maximum: usize) -> Result<String, CodecError> {
    encode(
        Part::Value(value, false),
        maximum.min(MAX_BYTES),
        Layout::Spaced,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Compact,
    Spaced,
    Indented,
}

fn encode(first: Part<'_>, maximum: usize, layout: Layout) -> Result<String, CodecError> {
    let indent = (layout == Layout::Indented).then_some(0);
    let mut output = Output {
        text: String::new(),
        maximum,
        indent,
    };
    let mut parts = Vec::new();
    parts.try_reserve(1).map_err(|_| CodecError::Resource)?;
    parts.push(first);
    let mut nodes = 0;
    while let Some(part) = parts.pop() {
        match part {
            Part::Next => {
                output.append(if layout == Layout::Spaced { ", " } else { "," })?;
                output.line()?;
            }
            Part::Colon => output.append(if layout != Layout::Compact { ": " } else { ":" })?,
            Part::Close(delimiter, nonempty) => output.close(delimiter, nonempty)?,
            Part::Key(key, opaque) => {
                visit(&mut nodes)?;
                if opaque {
                    opaque_output_string(&mut output, key)?;
                } else {
                    string(&mut output, key)?;
                }
            }
            Part::PythonJson(value) => match &value.0 {
                PythonJsonNode::Native(value) => parts.push(Part::Value(value, false)),
                PythonJsonNode::Opaque(value) => parts.push(Part::Value(value, true)),
                PythonJsonNode::Array(values) => {
                    visit(&mut nodes)?;
                    if values.len() > MAX_NODES - nodes {
                        return Err(CodecError::NodeLimit);
                    }
                    parts
                        .try_reserve(2 * values.len() + 1)
                        .map_err(|_| CodecError::Resource)?;
                    output.open("[", !values.is_empty())?;
                    parts.push(Part::Close("]", !values.is_empty()));
                    for (index, value) in values.iter().enumerate().rev() {
                        parts.push(Part::PythonJson(value));
                        if index != 0 {
                            parts.push(Part::Next);
                        }
                    }
                }
                PythonJsonNode::Object(entries) => {
                    visit(&mut nodes)?;
                    if entries.len() > (MAX_NODES - nodes) / 2 {
                        return Err(CodecError::NodeLimit);
                    }
                    parts
                        .try_reserve(4 * entries.len() + 1)
                        .map_err(|_| CodecError::Resource)?;
                    output.open("{", !entries.is_empty())?;
                    parts.push(Part::Close("}", !entries.is_empty()));
                    for (index, (key, value)) in entries.iter().enumerate().rev() {
                        parts.push(Part::PythonJson(value));
                        parts.push(Part::Colon);
                        parts.push(Part::Key(key, false));
                        if index != 0 {
                            parts.push(Part::Next);
                        }
                    }
                }
            },
            Part::Value(value, opaque) => {
                visit(&mut nodes)?;
                match value {
                    PyValue::Null => output.append("null")?,
                    PyValue::Bool(value) => output.append(if *value { "true" } else { "false" })?,
                    PyValue::Int(value) => output.append(&integer(value)?)?,
                    PyValue::Float(value) => {
                        if !value.is_finite() {
                            return Err(CodecError::NonFinite);
                        }
                        output.append(&float_repr(*value))?;
                    }
                    PyValue::String(value) => {
                        if opaque {
                            opaque_output_string(&mut output, value)?;
                        } else {
                            string(&mut output, value)?;
                        }
                    }
                    PyValue::Array(values) => {
                        if values.len() > MAX_NODES - nodes {
                            return Err(CodecError::NodeLimit);
                        }
                        parts
                            .try_reserve(2 * values.len() + 1)
                            .map_err(|_| CodecError::Resource)?;
                        output.open("[", !values.is_empty())?;
                        parts.push(Part::Close("]", !values.is_empty()));
                        for (index, value) in values.iter().enumerate().rev() {
                            parts.push(Part::Value(value, opaque));
                            if index != 0 {
                                parts.push(Part::Next);
                            }
                        }
                    }
                    PyValue::Object(entries) => {
                        if entries.len() > (MAX_NODES - nodes) / 2 {
                            return Err(CodecError::NodeLimit);
                        }
                        parts
                            .try_reserve(4 * entries.len() + 1)
                            .map_err(|_| CodecError::Resource)?;
                        let mut keys = BTreeSet::new();
                        if entries.iter().any(|(key, _)| !keys.insert(key)) {
                            return Err(CodecError::Invalid);
                        }
                        output.open("{", !entries.is_empty())?;
                        parts.push(Part::Close("}", !entries.is_empty()));
                        for (index, (key, value)) in entries.iter().enumerate().rev() {
                            parts.push(Part::Value(value, opaque));
                            parts.push(Part::Colon);
                            parts.push(Part::Key(key, opaque));
                            if index != 0 {
                                parts.push(Part::Next);
                            }
                        }
                    }
                }
            }
        }
    }
    if indent.is_some() {
        output.append("\n")?;
    }
    Ok(output.text)
}

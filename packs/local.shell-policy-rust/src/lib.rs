//! Pure classification for the existing signed Shell inspection operation.

#[cfg(all(feature = "component", not(feature = "registry-component")))]
mod component;
#[cfg(feature = "registry-component")]
mod registry_component;
mod tokenize;

#[cfg(test)]
mod tests;

use ordered_python_compat::{PyValue, dumps_spaced_document, loads, pystr, pystrip, pytruthy};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::fmt;

const OPERATION: &str = "rumi_shell_policy_pack.shell-inspect";
const INPUT_LIMIT: usize = 1280 * 1024;
const MAX_DEPTH: usize = 62;

const READ: &[&str] = &[
    "pwd",
    "ls",
    "dir",
    "cat",
    "head",
    "tail",
    "rg",
    "grep",
    "find",
    "git status",
    "git diff",
    "git log",
    "git show",
    "git grep",
    "git ls-files",
    "git rev-parse",
    "git blame",
];
const NETWORK: &[&str] = &[
    "curl",
    "wget",
    "ssh",
    "scp",
    "rsync",
    "git clone",
    "git fetch",
    "git pull",
    "git push",
    "gh",
    "npm publish",
    "cargo publish",
];
const INSTALL: &[&str] = &[
    "npm install",
    "npm i",
    "pnpm install",
    "yarn add",
    "pip install",
    "pip3 install",
    "uv pip install",
    "cargo install",
    "brew install",
];
const DESTRUCTIVE: &[&str] = &[
    "rm",
    "rmdir",
    "del",
    "erase",
    "git reset",
    "git clean",
    "git checkout",
    "git switch",
    "chmod",
    "chown",
    "sudo",
];
const CREDENTIAL: &[&str] = &[
    "gh auth",
    "git credential",
    "security find-generic-password",
    "pass",
    "op read",
    "aws configure",
];
/// A rejected classification request.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The dispatch identity or requested service operation differs from the sealed entry.
    Operation,
    /// The request does not fit the original data boundary.
    Payload,
    /// The command does not contain any text after normalization.
    MissingCommand,
    /// POSIX quoting is unterminated.
    NoClosingQuotation,
    /// POSIX escape has no following character.
    NoEscapedCharacter,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Operation => "shell policy operation is not permitted",
            Self::Payload => "invalid shell policy payload",
            Self::MissingCommand => "command is required",
            Self::NoClosingQuotation => "No closing quotation",
            Self::NoEscapedCharacter => "No escaped character",
        })
    }
}

impl std::error::Error for Error {}

#[derive(Serialize)]
struct Classification {
    // Serialize in canonical JSON key order for the sealed Registry reply.
    approval_required: bool,
    classification: &'static str,
    command_hash: String,
    executed: bool,
    normalized_command: String,
    read_only: bool,
    reason: &'static str,
    risk_level: &'static str,
    risk_reasons: Vec<&'static str>,
    shell_syntax: bool,
}

#[derive(Deserialize)]
struct InspectionInput<'a> {
    #[serde(borrow)]
    operation: Option<&'a RawValue>,
    #[serde(borrow)]
    command: Option<&'a RawValue>,
    #[serde(borrow)]
    cwd: Option<&'a RawValue>,
    #[serde(borrow)]
    shell: Option<&'a RawValue>,
}

/// Inspect one command without authority, state or runtime effects.
pub fn invoke(operation_id: &str, payload_json: &str) -> Result<String, Error> {
    if operation_id != OPERATION {
        return Err(Error::Operation);
    }
    if payload_json.len() > INPUT_LIMIT || !payload_json.trim_start().starts_with('{') {
        return Err(Error::Payload);
    }
    // Shell passes its whole argument record, including the environment. It
    // contributes nothing to this decision or hash. Validate the JSON without
    // decoding unused fields into the guest's classification data.
    let payload: InspectionInput<'_> =
        serde_json::from_str(payload_json).map_err(|_| Error::Payload)?;
    if decode_field(payload.operation)?.as_str() != Some("classify") {
        return Err(Error::Operation);
    }
    let policy = classify(
        decode_field(payload.command)?,
        decode_field(payload.cwd)?,
        pytruthy(&decode_field(payload.shell)?),
    )?;
    serde_json::to_string(&policy).map_err(|_| Error::Payload)
}

fn decode_field(raw: Option<&RawValue>) -> Result<PyValue, Error> {
    raw.map_or(Ok(PyValue::Null), |value| {
        loads(value.get()).map_err(|_| Error::Payload)
    })
}

fn classify(command: PyValue, cwd: PyValue, shell: bool) -> Result<Classification, Error> {
    let (normalized_command, argv) = command_parts(&command)?;
    let folded = fold_for_ascii_rules(&normalized_command);
    let shell_syntax = contains_shell_syntax(&normalized_command);
    let mut risk_reasons = Vec::new();
    for (matched, reason) in [
        (shell_syntax, "shell_syntax"),
        (matches_prefix(&folded, NETWORK), "network"),
        (matches_prefix(&folded, INSTALL), "install"),
        (matches_prefix(&folded, DESTRUCTIVE), "destructive"),
        (matches_prefix(&folded, CREDENTIAL), "credential"),
        (
            argv.iter().skip(1).any(|arg| is_outside_path(arg)),
            "outside_workspace_path",
        ),
        (
            argv.iter()
                .any(|arg| matches!(arg.as_str(), "--fix" | "--write" | "--bless")),
            "write_option",
        ),
    ] {
        if matched {
            risk_reasons.push(reason);
        }
    }
    let read_only = risk_reasons.is_empty() && matches_prefix(&folded, READ);
    let classification = if read_only {
        risk_reasons.push("read_only");
        "low"
    } else if risk_reasons.is_empty() {
        risk_reasons.push("command_execution");
        "medium"
    } else {
        "critical"
    };
    Ok(Classification {
        normalized_command,
        command_hash: command_hash(command, cwd, shell)?,
        classification,
        risk_level: classification,
        reason: risk_reasons[0],
        risk_reasons,
        read_only,
        approval_required: !read_only,
        shell_syntax,
        executed: false,
    })
}

fn command_parts(command: &PyValue) -> Result<(String, Vec<String>), Error> {
    if let Some(items) = command.as_array() {
        let argv: Vec<_> = items.iter().map(pystr).collect();
        let normalized = argv
            .iter()
            .map(|arg| pystrip(arg))
            .filter(|arg| !arg.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if normalized.is_empty() {
            return Err(Error::MissingCommand);
        }
        return Ok((normalized, argv));
    }
    if !pytruthy(command) {
        return Err(Error::MissingCommand);
    }
    let text = pystr(command);
    let normalized = text
        .split(|character: char| pystrip(character.encode_utf8(&mut [0; 4])).is_empty())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return Err(Error::MissingCommand);
    }
    Ok((normalized, tokenize::split(&text)?))
}

fn matches_prefix(command: &str, values: &[&str]) -> bool {
    values.iter().any(|prefix| {
        command == *prefix
            || command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn contains_shell_syntax(command: &str) -> bool {
    let mut previous = 0;
    command.bytes().any(|byte| {
        let matched = matches!(byte, b';' | b'|' | b'>' | b'<' | b'`')
            || matches!((previous, byte), (b'&', b'&') | (b'$', b'(' | b'{'));
        previous = byte;
        matched
    })
}

fn fold_for_ascii_rules(command: &str) -> String {
    // All policy keywords are ASCII. Only case folds made entirely of ASCII
    // can turn a non-ASCII scalar into part of a matching keyword.
    let prefix_limit = [READ, NETWORK, INSTALL, DESTRUCTIVE, CREDENTIAL]
        .into_iter()
        .flatten()
        .map(|rule| rule.len() + 1)
        .max()
        .expect("nonempty shell policy");
    let mut folded = String::with_capacity(prefix_limit);
    for character in command.chars() {
        if folded.len() >= prefix_limit {
            break;
        }
        let ascii = match character {
            '\u{00df}' | '\u{1e9e}' => "ss",
            '\u{017f}' => "s",
            '\u{212a}' => "k",
            '\u{fb00}' => "ff",
            '\u{fb01}' => "fi",
            '\u{fb02}' => "fl",
            '\u{fb03}' => "ffi",
            '\u{fb04}' => "ffl",
            '\u{fb05}' | '\u{fb06}' => "st",
            other => {
                folded.push(other.to_ascii_lowercase());
                continue;
            }
        };
        folded.push_str(ascii);
    }
    folded
}

fn is_outside_path(argument: &str) -> bool {
    if argument.starts_with('-') {
        return false;
    }
    if argument.starts_with(['~', '/', '\\']) {
        return true;
    }
    // CPython 3.13 ntpath accepts any one-character drive before `:/`.
    let mut characters = argument.chars();
    characters.next();
    characters.next() == Some(':') && matches!(characters.next(), Some('/' | '\\'))
}

fn command_hash(command: PyValue, cwd: PyValue, shell: bool) -> Result<String, Error> {
    let mut input = PyValue::object([
        ("command".to_owned(), command),
        ("cwd".to_owned(), cwd),
        ("shell".to_owned(), PyValue::Bool(shell)),
    ]);
    // Match Python's sort_keys=True at every depth, while preserving the
    // original order for Python dict-to-string coercion in command_parts.
    sort_hash_keys(&mut input, 0)?;
    let encoded = dumps_spaced_document(&input, ordered_python_compat::MAX_BYTES)
        .map_err(|_| Error::Payload)?;
    Ok(format!("{:x}", Sha256::digest(encoded.as_bytes())))
}

fn sort_hash_keys(value: &mut PyValue, depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Payload);
    }
    match value {
        PyValue::Object(fields) => {
            fields.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            for (_, field) in fields {
                sort_hash_keys(field, depth + 1)?;
            }
        }
        PyValue::Array(items) => {
            for item in items {
                sort_hash_keys(item, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

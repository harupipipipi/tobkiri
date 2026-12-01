//! Pure parsing for the canonical HTTP Contract request target.
//!
//! This module recognizes and validates the wire shape only. It deliberately
//! does not select a Host binding, consult the active Profile, authenticate a
//! browser, or decide whether a resolved operation may execute.

use std::{collections::BTreeMap, error::Error, fmt};

use crate::python_space;

const CONTRACT_PREFIX: &str = "/api/contracts/";
const REQUEST_LINE_LIMIT: usize = 64 * 1024;
const MAX_METHOD_LEN: usize = 6; // DELETE
const HTTP_VERSION_AND_CRLF_LEN: usize = 8 + 2; // HTTP/1.1\r\n

/// Maximum target size that fits the existing 64 KiB HTTP request-line cap.
///
/// The Python listener limits the complete request line to 64 KiB. Reserve the
/// longest supported method, separators, HTTP/1.1 version, and CRLF here so a
/// caller cannot pass a target that would have been rejected by that listener.
pub const MAX_CONTRACT_REQUEST_TARGET_BYTES: usize = REQUEST_LINE_LIMIT
    - MAX_METHOD_LEN
    - 1 // SP after the method
    - 1 // SP before the HTTP version
    - HTTP_VERSION_AND_CRLF_LEN;

/// A parsed operation selector and its single-value query parameters.
///
/// `method` is the normalized operation method. `namespace` is the canonical
/// route namespace from the request URL. `path` retains the encoded target
/// path, matching Python's route lookup behavior; Host-owned alias resolution
/// and exact binding lookup happen after this parser returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedContractRequest {
    /// Normalized canonical operation method.
    pub method: String,
    /// Canonical namespace segment from `/api/contracts/<namespace>/...`.
    pub namespace: String,
    /// Validated target path, retaining percent escapes for exact Host lookup.
    pub path: String,
    /// Parsed query with one value per key.
    pub query: BTreeMap<String, String>,
}

/// A syntax-level rejection from the canonical Contract wire parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContractWireError {
    code: &'static str,
    status: u16,
    message: &'static str,
}

impl ContractWireError {
    /// Return the existing Python Contract error code.
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// Return the HTTP response status used by the existing Contract route.
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// Return the stable, non-sensitive error message.
    pub const fn message(&self) -> &'static str {
        self.message
    }
}

impl fmt::Display for ContractWireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for ContractWireError {}

/// Parse one origin-form request target for the canonical HTTP Contract API.
///
/// Requests outside `/api/contracts/` return `Ok(None)`. Requests inside that
/// namespace either produce a validated selector or a typed error. This
/// function does not authorize the request or consult any Host-owned state.
pub fn parse_contract_request(
    method: &str,
    request_target: &str,
) -> Result<Option<ParsedContractRequest>, ContractWireError> {
    let outer_path = request_target
        .split_once('?')
        .map_or(request_target, |(path, _)| path);
    if !outer_path.starts_with(CONTRACT_PREFIX) {
        return Ok(None);
    }

    if request_target.len() > MAX_CONTRACT_REQUEST_TARGET_BYTES {
        return Err(error(
            "CONTRACT_REQUEST_TOO_LARGE",
            414,
            "Contract request target is too large",
        ));
    }

    // The Python resolver receives the original request target, so its namespace
    // split still sees a malformed query inserted before the route token.
    let remainder = &request_target[CONTRACT_PREFIX.len()..];
    let Some((raw_namespace, _)) = remainder.split_once('/') else {
        return Err(error(
            "CONTRACT_OPERATION_INVALID",
            400,
            "Invalid contract operation",
        ));
    };

    // Preserve Python's namespace trimming before canonical ID validation.
    let namespace = raw_namespace.trim_matches(python_space).to_owned();
    if !is_canonical_namespace(&namespace) {
        return Err(error("CONTRACT_PACK_INVALID", 400, "Invalid contract pack"));
    }

    // Python resolves the whole remainder after the namespace, including the
    // outer query string, as one percent-encoded selector. Its slash check
    // therefore rejects raw slashes in either the selector or query.
    let token_start = CONTRACT_PREFIX.len() + raw_namespace.len() + 1;
    let token = &request_target[token_start..];
    if token.is_empty() || token.contains('/') {
        return Err(error(
            "CONTRACT_OPERATION_INVALID",
            400,
            "Invalid contract operation",
        ));
    }

    let decoded = percent_decode(token);
    let Some((operation_method, encoded_target)) = decoded.split_once(' ') else {
        return Err(error(
            "CONTRACT_OPERATION_INVALID",
            400,
            "Invalid contract operation",
        ));
    };
    let operation_method = operation_method
        .trim_matches(python_space)
        .to_ascii_uppercase();
    let request_method = method.trim_matches(python_space).to_ascii_uppercase();
    if operation_method != request_method {
        return Err(error(
            "CONTRACT_METHOD_MISMATCH",
            405,
            "Contract operation method mismatch",
        ));
    }
    if !matches!(
        operation_method.as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
    ) {
        return Err(error(
            "CONTRACT_METHOD_UNSUPPORTED",
            405,
            "Unsupported contract operation method",
        ));
    }

    if encoded_target.contains('#') {
        return Err(error(
            "CONTRACT_PATH_INVALID",
            400,
            "Invalid contract target path",
        ));
    }
    Ok(Some(parse_target(
        operation_method,
        namespace,
        encoded_target,
    )?))
}

fn parse_target(
    method: String,
    namespace: String,
    encoded_target: &str,
) -> Result<ParsedContractRequest, ContractWireError> {
    let (path, query) = encoded_target
        .split_once('?')
        .map_or((encoded_target, ""), |(path, query)| (path, query));
    if !safe_target_path(path) {
        return Err(error(
            "CONTRACT_PATH_INVALID",
            400,
            "Invalid contract target path",
        ));
    }

    let query = parse_query(query)?;
    Ok(ParsedContractRequest {
        method,
        namespace,
        path: path.to_owned(),
        query,
    })
}

fn parse_query(query: &str) -> Result<BTreeMap<String, String>, ContractWireError> {
    let mut result = BTreeMap::new();
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if result
            .insert(key.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(error(
                "CONTRACT_QUERY_INVALID",
                400,
                "Invalid contract target query",
            ));
        }
    }
    Ok(result)
}

fn safe_target_path(path: &str) -> bool {
    if !path.starts_with("/api/")
        || path.starts_with(CONTRACT_PREFIX)
        || path.contains('\0')
        || path.contains('\\')
        || path.contains("//")
        || has_dot_segment(path)
    {
        return false;
    }

    // Keep the exact three decoding passes used before Python route lookup.
    let mut decoded = path.to_owned();
    for _ in 0..3 {
        decoded = percent_decode(&decoded);
        if decoded.contains('\0')
            || decoded.contains('\\')
            || decoded.contains("//")
            || has_dot_segment(&decoded)
        {
            return false;
        }
    }
    true
}

fn has_dot_segment(path: &str) -> bool {
    path.split('/').any(|part| matches!(part, "." | ".."))
}

fn is_canonical_namespace(namespace: &str) -> bool {
    if namespace.len() > 128
        || ["rumi.", "rumiai.", "viewer.", "legacy."]
            .iter()
            .any(|prefix| namespace.starts_with(prefix))
    {
        return false;
    }
    let mut segments = namespace.split(['.', '_', '-']);
    let Some(first) = segments.next() else {
        return false;
    };
    if first.is_empty()
        || !first.as_bytes()[0].is_ascii_lowercase()
        || !first
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        || segments.any(|segment| {
            segment.is_empty()
                || !segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return false;
    }
    true
}

/// Decode urllib-style percent escapes, leaving literal `+` bytes intact.
///
/// Invalid escapes remain literal and invalid UTF-8 is replaced, matching the
/// default error handling of Python's `unquote`.
fn percent_decode(value: &str) -> String {
    let source = value.as_bytes();
    let mut output = Vec::with_capacity(source.len());
    let mut index = 0;
    while index < source.len() {
        match source[index] {
            b'%' if index + 2 < source.len() => {
                if let (Some(high), Some(low)) =
                    (hex_nibble(source[index + 1]), hex_nibble(source[index + 2]))
                {
                    output.push((high << 4) | low);
                    index += 3;
                    continue;
                }
                output.push(source[index]);
            }
            byte => output.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const fn error(code: &'static str, status: u16, message: &'static str) -> ContractWireError {
    ContractWireError {
        code,
        status,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(method: &str, target: &str) -> ParsedContractRequest {
        parse_contract_request(method, target)
            .unwrap()
            .expect("contract route should parse")
    }

    #[test]
    fn parses_encoded_operation_and_single_value_query() {
        let parsed = parse(
            "GET",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Fruntime-surface%2Fprofile?expected_profile_revision=revision+one&flag",
        );

        assert_eq!(parsed.method, "GET");
        assert_eq!(parsed.namespace, "defaultspack");
        assert_eq!(parsed.path, "/api/runtime-surface/profile");
        assert_eq!(
            parsed.query,
            BTreeMap::from([
                ("expected_profile_revision".into(), "revision one".into()),
                ("flag".into(), "".into()),
            ])
        );
    }

    #[test]
    fn leaves_non_contract_routes_to_the_outer_router() {
        assert_eq!(
            parse_contract_request("GET", "/api/panel/auth/exchange?code=abc").unwrap(),
            None
        );
        assert_eq!(
            parse_contract_request("GET", "/api/contracts").unwrap(),
            None
        );
    }

    #[test]
    fn accepts_only_the_finite_python_contract_method_set() {
        for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            let target = format!(
                "/api/contracts/defaultspack/{}%20%2Fapi%2Fagent%2Fschedules%2Fitem",
                method
            );
            assert_eq!(parse(method, &target).method, method);
        }
    }

    #[test]
    fn reports_method_mismatch_before_unsupported_method() {
        let mismatch = parse_contract_request(
            "POST",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Fui%2Fcatalog",
        )
        .unwrap_err();
        assert_eq!(mismatch.code(), "CONTRACT_METHOD_MISMATCH");
        assert_eq!(mismatch.status(), 405);

        let unsupported = parse_contract_request(
            "OPTIONS",
            "/api/contracts/defaultspack/OPTIONS%20%2Fapi%2Fui%2Fcatalog",
        )
        .unwrap_err();
        assert_eq!(unsupported.code(), "CONTRACT_METHOD_UNSUPPORTED");
        assert_eq!(unsupported.status(), 405);
    }

    #[test]
    fn rejects_invalid_namespace_and_non_encoded_route_segments() {
        let too_long = "a".repeat(129);
        for namespace in ["Defaultspack", "rumi.retired", too_long.as_str()] {
            let target = format!("/api/contracts/{namespace}/GET%20%2Fapi%2Fui%2Fcatalog");
            let invalid_namespace = parse_contract_request("GET", &target).unwrap_err();
            assert_eq!(invalid_namespace.code(), "CONTRACT_PACK_INVALID");
        }

        let raw_slash =
            parse_contract_request("GET", "/api/contracts/defaultspack/GET%20/api/ui/catalog")
                .unwrap_err();
        assert_eq!(raw_slash.code(), "CONTRACT_OPERATION_INVALID");
    }

    #[test]
    fn rejects_unsafe_target_paths_and_recursive_contract_routes() {
        for target_path in [
            "/api/ui/../health",
            "/api/ui/a%2F..%2Fsecret",
            "/api/ui/a%252F..%252Fsecret",
            "/api/ui/a%25252F..%25252Fsecret",
            "/api/ui//catalog",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Fui",
            "https://example.test/api/ui/catalog",
        ] {
            let token = format!("GET {target_path}");
            let encoded = percent_encode_for_test(&token);
            let request_target = format!("/api/contracts/defaultspack/{encoded}");
            let error = parse_contract_request("GET", &request_target).unwrap_err();
            assert_eq!(error.code(), "CONTRACT_PATH_INVALID", "{target_path}");
        }
    }

    #[test]
    fn rejects_duplicate_query_values_but_preserves_blank_values() {
        let duplicate = parse_contract_request(
            "GET",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Fui%2Fcatalog?a=1&a=2",
        )
        .unwrap_err();
        assert_eq!(duplicate.code(), "CONTRACT_QUERY_INVALID");
        assert_eq!(duplicate.status(), 400);

        let blank = parse(
            "GET",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Fui%2Fcatalog?empty=&bare",
        );
        assert_eq!(blank.query.get("empty").map(String::as_str), Some(""));
        assert_eq!(blank.query.get("bare").map(String::as_str), Some(""));
    }

    #[test]
    fn parses_concrete_calendar_alias_shape_without_resolving_its_template() {
        let parsed = parse(
            "PUT",
            "/api/contracts/defaultspack/PUT%20%2Fapi%2Fagent%2Fschedules%2Fcalendar%253Arun",
        );

        assert_eq!(parsed.path, "/api/agent/schedules/calendar%3Arun");
        assert!(parsed.query.is_empty());
    }

    #[test]
    fn request_target_is_bounded_by_the_python_request_line_limit() {
        let target = format!(
            "/api/contracts/defaultspack/GET%20%2Fapi%2F{}",
            "x".repeat(MAX_CONTRACT_REQUEST_TARGET_BYTES)
        );
        let error = parse_contract_request("GET", &target).unwrap_err();
        assert_eq!(error.code(), "CONTRACT_REQUEST_TOO_LARGE");
        assert_eq!(error.status(), 414);
    }
    fn percent_encode_for_test(value: &str) -> String {
        value
            .bytes()
            .flat_map(|byte| {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                    vec![byte as char]
                } else {
                    format!("%{byte:02X}").chars().collect()
                }
            })
            .collect()
    }
}

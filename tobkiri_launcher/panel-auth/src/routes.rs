//! Wire contract shared by the existing Launcher WebView and native panel Host.

use std::{future::Future, net::IpAddr};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    APPROVAL_COOKIE, PANEL_COOKIE, PanelAuthBinding, PanelCookies, PanelHttpAuth, PanelHttpRequest,
    PanelHttpSession, http::accepted_peer,
};

/// Launcher-only code issuance route.
pub const PANEL_BOOTSTRAP_PATH: &str = "/api/panel/auth/bootstrap";
/// Same-origin WebView code exchange route.
pub const PANEL_EXCHANGE_PATH: &str = "/api/panel/auth/exchange";

const DESKTOP_SECRET_HEADER: &str = "x-rumi-desktop-bootstrap";
const PANEL_CSRF_HEADER: &str = "x-rumi-csrf";
// A code is 64 bytes, and the only other input is a presenter ID of up to 160
// ASCII bytes. Budget this independently of general Pack API request bodies.
const MAX_PANEL_AUTH_BODY: usize = 8 * 1024;

#[derive(Default, Deserialize)]
struct CodeRequest {
    code: Option<Value>,
    request_id: Option<Value>,
}

impl CodeRequest {
    fn code(&self) -> &str {
        text(self.code.as_ref())
    }

    fn request_id(&self) -> &str {
        text(self.request_id.as_ref())
    }
}

fn text(value: Option<&Value>) -> &str {
    value
        .and_then(Value::as_str)
        .map(|value| value.trim_matches(crate::python_space))
        .unwrap_or_default()
}

/// Authentication capture state supplied by the Host for the admitted request.
#[derive(Clone)]
pub enum PanelCaptureStatus {
    /// The currently verified Host identity.
    Current(PanelAuthBinding),
    /// The Host has begun restoring or rotating its current capture.
    Recovering,
    /// No active capture authorizes this request.
    Unavailable,
}

/// Rejection at the native panel session boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelRequestError {
    /// The request came from outside the loopback listener's HTTP authority.
    ForbiddenOrigin,
    /// No current session and browser proof admit this request.
    Unauthorized,
    /// The credential owner could not finish verification.
    Unavailable,
}

impl PanelHttpAuth {
    /// Authenticate the browser request on the same origin that exchanged its code.
    ///
    /// This reads only the method and headers. The Host still resolves the request's
    /// target, checks `PanelHttpSession::permits_target` against that resolved target,
    /// and runs normal Broker admission before acting on the request.
    pub async fn authenticate_request<Capture, CaptureFuture>(
        &self,
        peer: IpAddr,
        method: &Method,
        headers: &HeaderMap,
        capture: Capture,
    ) -> Result<PanelHttpSession, PanelRequestError>
    where
        Capture: FnOnce() -> CaptureFuture,
        CaptureFuture: Future<Output = PanelCaptureStatus>,
    {
        if !accepted_peer(peer)
            || !single_header(headers, header::HOST.as_str())
                .is_some_and(|host| self.verify_host(host))
        {
            return Err(PanelRequestError::ForbiddenOrigin);
        }
        let cookies =
            parse_cookies(single_header(headers, header::COOKIE.as_str()).unwrap_or_default());
        if cookies.panel.is_empty() && cookies.approval.is_empty() {
            return Err(PanelRequestError::Unauthorized);
        }
        let origin = single_header(headers, header::ORIGIN.as_str()).unwrap_or_default();
        let csrf_header = single_header(headers, PANEL_CSRF_HEADER).unwrap_or_default();
        match *method {
            Method::GET => {}
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
                if !csrf_header.is_empty() && self.verify_browser_origin(peer, origin) => {}
            _ => return Err(PanelRequestError::Unauthorized),
        }
        let PanelCaptureStatus::Current(binding) = capture().await else {
            return Err(PanelRequestError::Unauthorized);
        };
        self.authenticate(
            &binding,
            &PanelHttpRequest {
                method: method.as_str(),
                origin,
                csrf_header,
                cookies,
            },
            true,
        )
        .map_err(|_| PanelRequestError::Unavailable)?
        .ok_or(PanelRequestError::Unauthorized)
    }

    /// Answer an authentication route using the bound listener and current Host capture.
    ///
    /// The capture callback belongs to the Host and runs after requests meet
    /// the relevant Launcher or browser proof, before issuing credentials.
    /// Route and request metadata never select the Profile identity.
    pub async fn serve_auth_request<Capture, CaptureFuture>(
        &self,
        peer: IpAddr,
        request: Request<Incoming>,
        capture: Capture,
    ) -> Response<Full<Bytes>>
    where
        Capture: FnOnce() -> CaptureFuture,
        CaptureFuture: Future<Output = PanelCaptureStatus>,
    {
        let (parts, body) = request.into_parts();
        let origin = single_header(&parts.headers, header::ORIGIN.as_str()).unwrap_or_default();
        let respond =
            |status, data, error| envelope(status, data, error, self.allowed_origin(origin));
        let bootstrap = match (parts.method, parts.uri.path()) {
            (Method::POST, PANEL_BOOTSTRAP_PATH) => true,
            (Method::POST, PANEL_EXCHANGE_PATH) => false,
            _ => return respond(StatusCode::NOT_FOUND, Value::Null, Some("Not found")),
        };
        if !single_header(&parts.headers, header::HOST.as_str())
            .is_some_and(|host| self.verify_host(host))
        {
            return respond(StatusCode::FORBIDDEN, Value::Null, Some("Forbidden origin"));
        }

        let secret = single_header(&parts.headers, DESKTOP_SECRET_HEADER).unwrap_or_default();
        if bootstrap && !self.verify_desktop_peer(peer, secret) {
            return respond(StatusCode::UNAUTHORIZED, Value::Null, Some("Unauthorized"));
        }

        let fields = match parse_body(body).await {
            Ok(fields) => fields,
            Err((status, message)) => return respond(status, Value::Null, Some(message)),
        };
        if !bootstrap && !self.verify_browser_origin(peer, origin) {
            return respond(StatusCode::FORBIDDEN, Value::Null, Some("Forbidden origin"));
        }
        let denied = if bootstrap {
            "Unauthorized"
        } else {
            "Invalid or expired code"
        };
        let binding = match capture().await {
            PanelCaptureStatus::Current(binding) => binding,
            PanelCaptureStatus::Recovering if bootstrap => {
                return respond(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Value::Null,
                    Some("Panel recovery in progress"),
                );
            }
            _ => return respond(StatusCode::UNAUTHORIZED, Value::Null, Some(denied)),
        };

        if bootstrap {
            return match self.bootstrap(peer, secret, &binding, fields.request_id()) {
                Ok(Some(code)) => respond(
                    StatusCode::OK,
                    json!({ "code": code.code, "expires_in": code.expires_in.as_secs() }),
                    None,
                ),
                Ok(None) => respond(StatusCode::UNAUTHORIZED, Value::Null, Some(denied)),
                Err(_) => respond(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Value::Null,
                    Some("Panel authentication is unavailable"),
                ),
            };
        }

        let cookies = parse_cookies(
            single_header(&parts.headers, header::COOKIE.as_str()).unwrap_or_default(),
        );
        match self.exchange(
            peer,
            origin,
            &binding,
            fields.code(),
            cookies,
            fields.request_id(),
        ) {
            Ok(Some(authorized)) => {
                let Ok(cookie) = HeaderValue::from_str(&authorized.set_cookie) else {
                    return respond(
                        StatusCode::SERVICE_UNAVAILABLE,
                        Value::Null,
                        Some("Panel authentication is unavailable"),
                    );
                };
                let mut response = respond(
                    StatusCode::OK,
                    json!({
                        "csrf_token": authorized.csrf_token,
                        "expires_in": authorized.expires_in.as_secs(),
                        "journal_scope": authorized.journal_scope,
                    }),
                    None,
                );
                response.headers_mut().insert(header::SET_COOKIE, cookie);
                response
            }
            Ok(None) => respond(StatusCode::UNAUTHORIZED, Value::Null, Some(denied)),
            Err(_) => respond(
                StatusCode::SERVICE_UNAVAILABLE,
                Value::Null,
                Some("Panel authentication is unavailable"),
            ),
        }
    }
}

async fn parse_body(body: Incoming) -> Result<CodeRequest, (StatusCode, &'static str)> {
    let bytes = Limited::new(body, MAX_PANEL_AUTH_BODY)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large")
            } else {
                (StatusCode::BAD_REQUEST, "Invalid JSON in request body")
            }
        })?
        .to_bytes();
    if bytes.is_empty() {
        return Ok(CodeRequest::default());
    }
    // Deserialize only an object and retain the distinction between an absent
    // string and malformed JSON. Derived fields reject duplicate code and IDs.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        let message = if serde_json::from_slice::<Value>(&bytes).is_ok() {
            "Request body must be a JSON object"
        } else {
            "Invalid JSON in request body"
        };
        return Err((StatusCode::BAD_REQUEST, message));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON in request body"))
}

pub(crate) fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn parse_cookies(header: &str) -> PanelCookies<'_> {
    let mut values = PanelCookies::default();
    for segment in header.split(';') {
        let Some((name, value)) = segment.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value);
        // The generated tokens cannot contain quotes or escapes. If a quoted
        // value straddles a semicolon, discard the ambiguous jar rather than
        // treating text inside that value as a separate credential.
        if value.contains(['"', '\\']) {
            return PanelCookies::default();
        }
        match name.trim() {
            PANEL_COOKIE => values.panel = value,
            APPROVAL_COOKIE => values.approval = value,
            _ => {}
        }
    }
    values
}

pub(crate) fn envelope(
    status: StatusCode,
    data: Value,
    error: Option<&str>,
    origin: Option<&str>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(
        json!({ "success": status.is_success(), "data": data, "error": error }).to_string(),
    )));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Some(origin) = origin.and_then(|origin| HeaderValue::from_str(origin).ok()) {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

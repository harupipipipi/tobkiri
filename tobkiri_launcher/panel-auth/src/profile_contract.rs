//! Authenticate and admit the original frontend's read-only Contract requests.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    net::IpAddr,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use http_body_util::{Either, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Frame, Incoming},
    header::{self, HeaderValue},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    PanelHttpAuth, PanelHttpSession, PanelRequestError, ProfilePanelHost,
    contract_replay::{ContractRequestId, ReadReplayError, ReadReplayGuard},
    contract_wire::{ParsedContractRequest, parse_contract_request},
    routes::{envelope, single_header},
};

const REQUEST_ID_HEADER: &str = "x-tobkiri-request-id";

/// The exact operation selected by the authenticated Host's verified map.
pub struct ProfileReadBinding<'a> {
    /// Original Contract selected by the route binding.
    pub contract_id: &'a str,
    /// Original operation selected by the route binding.
    pub operation_id: &'a str,
    /// Payload keys admitted by that operation.
    pub allowed_keys: &'a [String],
    /// Resolved parameters for a Host-owned route alias.
    pub path_parameters: BTreeMap<String, String>,
}

/// The listener-authenticated read and its exact target.
pub struct AuthorizedContractRead<'a> {
    selector: ParsedContractRequest,
    binding: ProfileReadBinding<'a>,
    request_id: ContractRequestId,
}

impl AuthorizedContractRead<'_> {
    /// The accepted route selector with normalized query and alias parameters.
    pub fn selector(&self) -> &ParsedContractRequest {
        &self.selector
    }

    /// The Contract and operation authorized for the presenter or panel.
    pub fn binding(&self) -> &ProfileReadBinding<'_> {
        &self.binding
    }

    /// The canonical request identity supplied by the WebView.
    pub fn request_id(&self) -> &str {
        self.request_id.as_str()
    }
}

/// The Host's projected response for a permitted read.
pub enum ProfileReadReply {
    /// Complete, already encoded JSON response from the selected Host owner.
    /// An accounted buffer can be transferred with `Bytes::from_owner`.
    Json(Bytes),
    /// SSE frames from a bounded channel. The Host keeps authority and
    /// cancellation scoped to the producer until the receiver closes.
    Events(mpsc::Receiver<Bytes>),
}

impl ProfileReadReply {
    /// Transfer an accounted JSON owner through completion of the HTTP body.
    pub fn json_owner(owner: impl AsRef<[u8]> + Send + 'static) -> Self {
        Self::Json(Bytes::from_owner(owner))
    }
}

/// Sanitized Host rejection before producing a read response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileReadError {
    /// The original route's normalization rejected its payload before a read.
    InvalidPayload,
    /// The verified original owner rejected an invalid or absent record.
    InvalidRequest,
    /// The active capture no longer matches the selected route.
    Stale,
    /// The Broker rejected the selected operation.
    Denied,
    /// No current Broker can serve the request.
    Unavailable,
}

pub(crate) type ProfileResponseBody = Either<Full<Bytes>, ReadEvents>;

pub(crate) struct ReadEvents(mpsc::Receiver<Bytes>);

impl Body for ReadEvents {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.get_mut()
            .0
            .poll_recv(context)
            .map(|event| event.map(|bytes| Ok(Frame::data(bytes))))
    }
}

pub(crate) async fn serve_profile_contract_request(
    auth: &PanelHttpAuth,
    replay: &ReadReplayGuard,
    peer: IpAddr,
    request: Request<Incoming>,
    host: &impl ProfilePanelHost,
) -> Response<ProfileResponseBody> {
    let (parts, _) = request.into_parts();
    let origin = single_header(&parts.headers, header::ORIGIN.as_str()).unwrap_or_default();
    let origin = auth.allowed_origin(origin);
    let error = |status, code, message| contract_error(status, code, message, origin);
    let target = parts
        .uri
        .path_and_query()
        .map_or(parts.uri.path(), |uri| uri.as_str());
    let selector = match parse_contract_request(parts.method.as_str(), target) {
        Ok(Some(selector)) => selector,
        Ok(None) => return error(StatusCode::NOT_FOUND, None, "Not found"),
        Err(failure) => {
            let status = StatusCode::from_u16(failure.status()).expect("fixed wire error status");
            return error(status, Some(failure.code()), failure.message());
        }
    };
    let session = match auth
        .authenticate_request(peer, &parts.method, &parts.headers, || host.capture())
        .await
    {
        Ok(session) => session,
        Err(PanelRequestError::Unauthorized) => {
            return error(StatusCode::UNAUTHORIZED, None, "Unauthorized");
        }
        Err(PanelRequestError::ForbiddenOrigin) => {
            return error(StatusCode::FORBIDDEN, None, "Forbidden origin");
        }
        Err(PanelRequestError::Unavailable) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                "Panel authentication is unavailable",
            );
        }
    };
    let response = if let Some(request_id) =
        single_header(&parts.headers, REQUEST_ID_HEADER).and_then(ContractRequestId::parse)
    {
        if parts.method != Method::GET {
            // Mutations are owned by the durable operation journal. The read
            // transport never begins a mutation or consumes its operation ID.
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                "Control operation journal is unavailable",
            )
        } else {
            dispatch_read(host, replay, &session, selector, request_id, origin).await
        }
    } else {
        error(
            StatusCode::CONFLICT,
            Some("invalid_request_identity"),
            "Canonical request identity is missing or invalid",
        )
    };
    refresh_cookie(response, &session)
}

async fn dispatch_read(
    host: &impl ProfilePanelHost,
    replay: &ReadReplayGuard,
    session: &PanelHttpSession,
    mut selector: ParsedContractRequest,
    request_id: ContractRequestId,
    origin: Option<&str>,
) -> Response<ProfileResponseBody> {
    let error = |status, code, message| contract_error(status, code, message, origin);
    let binding = match host.resolve_read_contract(&selector, session) {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            return error(
                StatusCode::NOT_FOUND,
                Some("CONTRACT_OPERATION_UNKNOWN"),
                "Unknown contract operation",
            );
        }
        Err(failure) => return owner_error(failure, origin),
    };
    for (name, expected) in &binding.path_parameters {
        if selector
            .query
            .get(name)
            .is_some_and(|supplied| supplied != expected)
        {
            return error(
                StatusCode::BAD_REQUEST,
                Some("CONTRACT_PATH_PARAMETER_CONFLICT"),
                "Contract path parameter conflicts with the request payload",
            );
        }
        selector.query.insert(name.clone(), expected.clone());
    }
    if selector
        .query
        .keys()
        .any(|key| !binding.allowed_keys.contains(key))
    {
        return error(
            StatusCode::BAD_REQUEST,
            Some("invalid_contract_payload"),
            "Contract payload contains unknown fields",
        );
    }
    let scoped_request = selector
        .query
        .get("request_id")
        .map(String::as_str)
        .unwrap_or_default();
    if !session.permits_target(binding.contract_id, binding.operation_id, scoped_request) {
        return error(
            StatusCode::FORBIDDEN,
            Some("session_request_scope"),
            "Panel session is scoped to one approval request",
        );
    }
    if let Err(failure) = replay.consume(&session.session().journal_session, &request_id) {
        return match failure {
            ReadReplayError::Replayed => error(
                StatusCode::CONFLICT,
                None,
                "Canonical request identity is replayed",
            ),
            ReadReplayError::Capacity | ReadReplayError::Unavailable => error(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("request_replay_capacity_exhausted"),
                "Request replay protection is temporarily unavailable",
            ),
        };
    }
    let read = AuthorizedContractRead {
        selector,
        binding,
        request_id,
    };
    match host.read_contract(read, session).await {
        Ok(reply) => read_response(reply, origin),
        Err(failure) => owner_error(failure, origin),
    }
}

fn owner_error(failure: ProfileReadError, origin: Option<&str>) -> Response<ProfileResponseBody> {
    match failure {
        ProfileReadError::InvalidPayload => contract_error(
            StatusCode::BAD_REQUEST,
            Some("invalid_contract_payload"),
            "Contract payload is invalid",
            origin,
        ),
        ProfileReadError::InvalidRequest => envelope(
            StatusCode::BAD_REQUEST,
            json!({
                "host_operation_api_version":"io.tobkiri.host.operation.v1",
                "state":"error","code":"INVALID_REQUEST",
                "message":"The request is invalid","retryable":false,"write_set":[]
            }),
            Some("The request is invalid"),
            origin,
        )
        .map(Either::Left),
        ProfileReadError::Stale => contract_error(
            StatusCode::CONFLICT,
            Some("CONTRACT_MAP_STALE"),
            "HTTP contract activation identity is stale",
            origin,
        ),
        ProfileReadError::Denied => contract_error(
            StatusCode::FORBIDDEN,
            Some("UNAPPROVED"),
            "Contract read is not approved",
            origin,
        ),
        ProfileReadError::Unavailable => contract_error(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            "Captured v4 dispatch session is unavailable",
            origin,
        ),
    }
}

fn contract_error(
    status: StatusCode,
    code: Option<&str>,
    message: &str,
    origin: Option<&str>,
) -> Response<ProfileResponseBody> {
    let data = code.map_or(
        Value::Null,
        |code| json!({"state":"contract_dispatch_denied","code":code}),
    );
    envelope(status, data, Some(message), origin).map(Either::Left)
}

fn refresh_cookie(
    mut response: Response<ProfileResponseBody>,
    session: &PanelHttpSession,
) -> Response<ProfileResponseBody> {
    if let Some(cookie) = session
        .set_cookie
        .as_deref()
        .and_then(|cookie| HeaderValue::from_str(cookie).ok())
    {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

fn read_response(reply: ProfileReadReply, origin: Option<&str>) -> Response<ProfileResponseBody> {
    let (body, media_type) = match reply {
        ProfileReadReply::Json(json) => (
            Either::Left(Full::new(json)),
            "application/json; charset=utf-8",
        ),
        ProfileReadReply::Events(frames) => (
            Either::Right(ReadEvents(frames)),
            "text/event-stream; charset=utf-8",
        ),
    };
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    if matches!(response.body(), Either::Right(_)) {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-transform"),
        );
    }
    if let Some(origin) = origin.and_then(|origin| HeaderValue::from_str(origin).ok()) {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn owned_json_reply_retains_payload_until_http_bytes_drop() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Owner(Arc<AtomicBool>);
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                b"{}"
            }
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let response = read_response(ProfileReadReply::json_owner(Owner(released.clone())), None);
        assert!(!released.load(Ordering::SeqCst));
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), b"{}");
        assert!(!released.load(Ordering::SeqCst));
        drop(bytes);
        assert!(released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn original_conversation_invalid_payload_and_owner_rejection_remain_distinct() {
        let payload = owner_error(ProfileReadError::InvalidPayload, None);
        assert_eq!(payload.status(), StatusCode::BAD_REQUEST);
        let payload: Value =
            serde_json::from_slice(&payload.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            payload,
            json!({"success":false,"data":{"state":"contract_dispatch_denied","code":"invalid_contract_payload"},"error":"Contract payload is invalid"})
        );
        let owner = owner_error(
            ProfileReadError::InvalidRequest,
            Some("http://localhost:1234"),
        );
        assert_eq!(owner.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            owner.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:1234"
        );
        let owner: Value =
            serde_json::from_slice(&owner.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            owner,
            json!({"success":false,"data":{
            "host_operation_api_version":"io.tobkiri.host.operation.v1","state":"error",
            "code":"INVALID_REQUEST","message":"The request is invalid","retryable":false,"write_set":[]
        },"error":"The request is invalid"})
        );
    }
}

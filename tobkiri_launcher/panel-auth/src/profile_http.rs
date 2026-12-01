//! Same-origin delivery of the signed Profile frontend and its login page.

use std::{future::Future, io, net::IpAddr, sync::Arc};

use bytes::Bytes;
use http_body_util::{Either, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    AuthorizedContractRead, PANEL_BOOTSTRAP_PATH, PANEL_EXCHANGE_PATH, PanelCaptureStatus,
    PanelHttpAuth, PanelHttpSession, PanelListener, PanelRequestError, ParsedContractRequest,
    ProfileReadBinding, ProfileReadError, ProfileReadReply,
    contract_replay::ReadReplayGuard,
    http::accepted_peer,
    profile_assets::{ProfileUiAssetCandidate, ProfileUiRoute, classify_profile_ui_path},
    profile_contract::serve_profile_contract_request,
    routes::{envelope, single_header},
    webview_bootstrap::bootstrap_document,
};

/// Verified bytes retained by the Host until the response body is released.
pub struct ProfilePanelAsset<B> {
    body: B,
    content_type: &'static str,
}

impl<B> ProfilePanelAsset<B> {
    /// Bind the actual selected owner's bytes and resolved MIME type.
    pub fn new(body: B, content_type: &'static str) -> Self {
        Self { body, content_type }
    }

    pub(crate) fn into_parts(self) -> (B, &'static str) {
        (self.body, self.content_type)
    }
}

/// The selected asset could not be published under the current Host proof.
#[derive(Debug)]
pub struct ProfileAssetUnavailable;

/// The trusted Host already owns the selected Profile and its asset source.
pub trait ProfilePanelHost: Send + Sync + 'static {
    /// Payload ownership, including any memory charge, is transferred to HTTP.
    type AssetBody: AsRef<[u8]> + Send + 'static;

    /// The admitted, canonically URL-encoded Profile segment.
    fn profile_segment(&self) -> &str;

    /// Recheck the currently published Host capture.
    fn capture(&self) -> impl Future<Output = PanelCaptureStatus> + Send + '_;

    /// Resolve the candidate within the exact authenticated asset owner.
    fn read_asset<'a>(
        &'a self,
        session: &'a PanelHttpSession,
        candidate: ProfileUiAssetCandidate,
    ) -> impl Future<
        Output = Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable>,
    > + Send
    + 'a;

    /// Find one read binding in the Host's current verified Contract map.
    fn resolve_read_contract<'a>(
        &'a self,
        _selector: &ParsedContractRequest,
        _session: &PanelHttpSession,
    ) -> Result<Option<ProfileReadBinding<'a>>, ProfileReadError> {
        Ok(None)
    }

    /// Invoke the exact read through the Host's ordinary read-only Broker gate.
    fn read_contract<'a>(
        &'a self,
        _read: AuthorizedContractRead<'a>,
        _session: &'a PanelHttpSession,
    ) -> impl Future<Output = Result<ProfileReadReply, ProfileReadError>> + Send + 'a {
        std::future::ready(Err(ProfileReadError::Unavailable))
    }
}

impl PanelListener {
    /// Serve frontend assets, login, and the Host's read-only Contracts on one origin.
    pub async fn serve_profile_frontend(
        self,
        shutdown: CancellationToken,
        auth: Arc<PanelHttpAuth>,
        host: impl ProfilePanelHost,
    ) -> io::Result<()> {
        if !auth.verify_host(&self.local_addr().to_string()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "panel credentials belong to a different origin",
            ));
        }
        let owner = Arc::new((auth, host, ReadReplayGuard::default()));
        self.serve(shutdown, move |peer, request| {
            let owner = owner.clone();
            async move {
                let (auth, host, replay) = &*owner;
                if matches!(
                    request.uri().path(),
                    PANEL_BOOTSTRAP_PATH | PANEL_EXCHANGE_PATH
                ) {
                    auth.serve_auth_request(peer, request, || host.capture())
                        .await
                        .map(Either::Left)
                } else if request.uri().path().starts_with("/api/contracts/") {
                    serve_profile_contract_request(auth, replay, peer, request, host).await
                } else {
                    serve_profile_asset_request(auth, peer, request, host)
                        .await
                        .map(Either::Left)
                }
            }
        })
        .await
    }
}

pub(crate) async fn serve_profile_asset_request(
    auth: &PanelHttpAuth,
    peer: IpAddr,
    request: Request<Incoming>,
    host: &impl ProfilePanelHost,
) -> Response<Full<Bytes>> {
    let (parts, _) = request.into_parts();
    let path = parts.uri.path();
    let origin = single_header(&parts.headers, header::ORIGIN.as_str()).unwrap_or_default();
    let origin = auth.allowed_origin(origin);
    let error = |status, text| envelope(status, Value::Null, Some(text), origin);
    if !accepted_peer(peer)
        || !single_header(&parts.headers, header::HOST.as_str())
            .is_some_and(|host| auth.verify_host(host))
    {
        return error(StatusCode::FORBIDDEN, "Forbidden origin");
    }
    if parts.method != Method::GET {
        return error(StatusCode::NOT_FOUND, "Not found");
    }
    let candidate = match classify_profile_ui_path(path) {
        ProfileUiRoute::Candidate(candidate) => candidate,
        ProfileUiRoute::Outside => return error(StatusCode::NOT_FOUND, "Not found"),
        ProfileUiRoute::Invalid => return error(StatusCode::FORBIDDEN, "UI asset unavailable"),
    };

    let active_root = format!("/p/{}", host.profile_segment());
    let active_navigation = !host.profile_segment().is_empty() && under_mount(path, &active_root);
    let observed = if active_navigation {
        Some(host.capture().await)
    } else {
        None
    };
    let target = bootstrap_path(path, active_navigation).filter(|_| {
        observed
            .as_ref()
            .is_none_or(|status| matches!(status, PanelCaptureStatus::Current(_)))
    });
    let retained_query = if under_mount(path, "/static") {
        None
    } else {
        query_without_code(parts.uri.query())
    };
    if let (Some(target), Some(clean_query)) = (&target, &retained_query) {
        return login_page(&with_query(target, clean_query));
    }

    let session = auth
        .authenticate_request(peer, &parts.method, &parts.headers, || async {
            match observed {
                Some(status) => status,
                None => host.capture().await,
            }
        })
        .await;
    let session = match session {
        Ok(session) => session,
        Err(PanelRequestError::Unauthorized) => match target {
            Some(target) => {
                return login_page(&with_query(&target, parts.uri.query().unwrap_or_default()));
            }
            None => return error(StatusCode::UNAUTHORIZED, "Unauthorized"),
        },
        Err(PanelRequestError::ForbiddenOrigin) => {
            return error(StatusCode::FORBIDDEN, "Forbidden origin");
        }
        Err(PanelRequestError::Unavailable) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Panel authentication is unavailable",
            );
        }
    };
    if let Some(clean_query) = retained_query {
        let location = with_query(path, &clean_query);
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .header(header::CONTENT_LENGTH, "0")
            .body(Full::new(Bytes::new()))
            .expect("validated request URI");
    }
    let mut response = match host.read_asset(&session, candidate).await {
        Ok(Some(asset)) => return asset_response(asset, origin),
        Ok(None) => error(StatusCode::NOT_FOUND, "Not found"),
        Err(ProfileAssetUnavailable) => error(StatusCode::FORBIDDEN, "UI asset unavailable"),
    };
    if let Some(cookie) = session
        .set_cookie
        .and_then(|cookie| HeaderValue::from_str(&cookie).ok())
    {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

fn asset_response<B: AsRef<[u8]> + Send + 'static>(
    asset: ProfilePanelAsset<B>,
    origin: Option<&str>,
) -> Response<Full<Bytes>> {
    // Keep the exact storage owner, including prepaid bytes, alive while
    // Hyper writes its body. There is no unaccounted copy of a large asset.
    let bytes = Bytes::from_owner(asset.body);
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, asset.content_type)
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "no-store");
    if let Some(origin) = origin {
        builder = builder
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin)
            .header(header::VARY, "Origin");
    }
    builder
        .body(Full::new(bytes))
        .expect("Host-owned MIME and local Origin")
}

fn login_page(target: &str) -> Response<Full<Bytes>> {
    // The browser access request/claim flow has its own authority owner.
    // Until it is installed, provide the Launcher-issued code exchange only.
    let body = bootstrap_document(target, false);
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
        .body(Full::new(Bytes::from(body)))
        .expect("fixed bootstrap response")
}

fn under_mount(path: &str, mount: &str) -> bool {
    path == mount
        || path
            .strip_prefix(mount)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn bootstrap_path(path: &str, active_navigation: bool) -> Option<String> {
    if active_navigation {
        return Some(path.to_owned());
    }
    for mount in ["/chat", "/desktops", "/approval"] {
        let Some(tail) = path.strip_prefix(mount) else {
            continue;
        };
        match tail {
            "" | "/" => return Some(path.to_owned()),
            "/shell.html" => return Some(format!("{mount}/")),
            _ => {}
        }
    }
    None
}

fn query_without_code(query: Option<&str>) -> Option<String> {
    let mut had_code = false;
    let mut clean = form_urlencoded::Serializer::new(String::new());
    for (key, value) in form_urlencoded::parse(query?.as_bytes()) {
        if key == "code" {
            had_code = true;
        } else {
            clean.append_pair(&key, &value);
        }
    }
    had_code.then(|| clean.finish().replace("%7E", "~").replace('*', "%2A"))
}

fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

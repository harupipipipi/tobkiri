//! Ephemeral, unauthenticated delivery of the selected approval UI's public assets.

use std::{future::Future, io, net::IpAddr, sync::Arc};

use crate::{
    PanelListener, ProfileAssetUnavailable, ProfilePanelAsset,
    http::accepted_peer,
    profile_assets::{
        ApprovalUiAssetCandidate, approval_ui_shell_candidate, classify_approval_static_path,
        mime_type_for_relative_path,
    },
    routes::single_header,
};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};

const APPROVAL_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self' ipc: http://ipc.localhost; img-src 'self' data:; font-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The admitted Launcher Host's exact source for approval-page public assets.
pub trait ApprovalAssetHost: Send + Sync + 'static {
    /// Ownership of the verified bytes, including any memory charge, moves to HTTP.
    type AssetBody: AsRef<[u8]> + Send + 'static;

    /// Resolve only this canonical candidate in the already admitted capture.
    fn read_approval_asset<'a>(
        &'a self,
        candidate: ApprovalUiAssetCandidate,
    ) -> impl Future<
        Output = Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable>,
    > + Send
    + 'a;
}

impl PanelListener {
    /// Serve one bound approval page and its exact static assets until cancelled.
    pub async fn serve_approval_assets(
        self,
        shutdown: crate::ApprovalAssetStop,
        core_prompt_id: String,
        host: impl ApprovalAssetHost,
    ) -> io::Result<()> {
        if !is_core_prompt_id(&core_prompt_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Core approval prompt ID",
            ));
        }

        let port = self.local_addr().port();
        let owner = Arc::new((core_prompt_id, host));
        self.serve(shutdown, move |peer, request| {
            let owner = Arc::clone(&owner);
            async move { serve_approval_asset_request(peer, request, port, &owner.0, &owner.1).await }
        })
        .await
    }
}

async fn serve_approval_asset_request(
    peer: IpAddr,
    request: Request<Incoming>,
    listener_port: u16,
    core_prompt_id: &str,
    host: &impl ApprovalAssetHost,
) -> Response<Full<Bytes>> {
    let (parts, _) = request.into_parts();
    let authority = parts.uri.authority().map(|authority| authority.as_str());
    let origin_form = parts.uri.scheme().is_none() && authority.is_none();
    let host_header = single_header(&parts.headers, header::HOST.as_str());

    if !origin_form
        || !accepted_peer(peer)
        || !host_header.is_some_and(|value| valid_host_for_port(value, listener_port))
        || !origin_matches_host(&parts.headers, host_header.unwrap_or_default())
    {
        return fixed_error(StatusCode::FORBIDDEN, "Forbidden origin");
    }
    if parts.method != Method::GET {
        return fixed_error(StatusCode::NOT_FOUND, "Not found");
    }

    let candidate = match approval_candidate(&parts.uri, core_prompt_id) {
        Some(candidate) => candidate,
        None => return fixed_error(StatusCode::NOT_FOUND, "Not found"),
    };
    let expected_content_type = mime_type_for_relative_path(candidate.relative());

    match host.read_approval_asset(candidate).await {
        Ok(Some(asset)) => approval_asset_response(asset, expected_content_type),
        Ok(None) => fixed_error(StatusCode::NOT_FOUND, "Not found"),
        Err(ProfileAssetUnavailable) => {
            fixed_error(StatusCode::SERVICE_UNAVAILABLE, "UI unavailable")
        }
    }
}

fn approval_candidate(uri: &hyper::Uri, core_prompt_id: &str) -> Option<ApprovalUiAssetCandidate> {
    if uri.path() == "/approval" {
        let expected_query = format!("core_prompt_id={core_prompt_id}");
        return (uri.query() == Some(expected_query.as_str())).then(approval_ui_shell_candidate);
    }

    if uri.query().is_some() {
        return None;
    }
    classify_approval_static_path(uri.path())
}

fn is_core_prompt_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_host_for_port(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn origin_matches_host(headers: &hyper::HeaderMap, host: &str) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    origin == format!("http://{host}")
}

fn approval_asset_response<B: AsRef<[u8]> + Send + 'static>(
    asset: ProfilePanelAsset<B>,
    expected_content_type: &'static str,
) -> Response<Full<Bytes>> {
    let (body, content_type) = asset.into_parts();
    if content_type != expected_content_type {
        return fixed_error(StatusCode::NOT_FOUND, "Not found");
    }

    // `from_owner` retains a prepaid Pack buffer until Hyper finishes writing.
    let bytes = Bytes::from_owner(body);
    Response::builder()
        .header(header::CONTENT_TYPE, expected_content_type)
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::CONTENT_SECURITY_POLICY, APPROVAL_CSP)
        .body(Full::new(bytes))
        .expect("fixed approval asset headers")
}

fn fixed_error(status: StatusCode, text: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, text.len())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'")
        .body(Full::new(Bytes::from_static(text.as_bytes())))
        .expect("fixed approval error headers")
}

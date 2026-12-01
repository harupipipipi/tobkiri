use std::{
    future::{self, Future},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Response, StatusCode, header};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{profile_assets::ProfileUiAssetCandidate, *};

const DEEP_FIXTURE_SECRET: &str = "panel-listener-fixture-secret";
const CONTRACT_PROBE: &str = "/fixture/approval/req-existing";

struct Server {
    address: SocketAddr,
    auth: Arc<PanelHttpAuth>,
    capture: Arc<Mutex<PanelCaptureStatus>>,
    capture_release: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    capture_started: Arc<Notify>,
    captures: Arc<AtomicUsize>,
    shutdown: CancellationToken,
    worker: JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn start(binding: PanelAuthBinding) -> Self {
        let listener = PanelListener::bind(0).await.unwrap();
        let address = listener.local_addr();
        let owner = PanelAuth::new(DEEP_FIXTURE_SECRET.into()).unwrap();
        let auth = Arc::new(PanelHttpAuth::new(
            owner,
            address.port().try_into().unwrap(),
        ));
        let capture = Arc::new(Mutex::new(PanelCaptureStatus::Current(binding)));
        let capture_release = Arc::new(Mutex::new(None));
        let capture_started = Arc::new(Notify::new());
        let captures = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(listener.serve(shutdown.clone(), {
            let auth = Arc::clone(&auth);
            let capture = Arc::clone(&capture);
            let capture_release = Arc::clone(&capture_release);
            let capture_started = Arc::clone(&capture_started);
            let captures = Arc::clone(&captures);
            move |peer, request| {
                let auth = Arc::clone(&auth);
                let capture = Arc::clone(&capture);
                let capture_release = Arc::clone(&capture_release);
                let capture_started = Arc::clone(&capture_started);
                let captures = Arc::clone(&captures);
                async move {
                    let capture = || async move {
                        captures.fetch_add(1, Ordering::Relaxed);
                        capture_started.notify_one();
                        let release = { capture_release.lock().unwrap().take() };
                        if let Some(release) = release {
                            let _ = release.await;
                        }
                        capture.lock().unwrap().clone()
                    };
                    if let Some(request_id) =
                        request.uri().path().strip_prefix("/fixture/approval/")
                    {
                        let session = auth
                            .authenticate_request(
                                peer,
                                request.method(),
                                request.headers(),
                                capture,
                            )
                            .await;
                        contract_probe_reply(session, request_id)
                    } else {
                        auth.serve_auth_request(peer, request, capture).await
                    }
                }
            }
        }));
        Self {
            address,
            auth,
            capture,
            capture_release,
            capture_started,
            captures,
            shutdown,
            worker,
        }
    }

    fn current(&self, capture: PanelCaptureStatus) {
        *self.capture.lock().unwrap() = capture;
    }

    fn pause_next_capture(&self, release: oneshot::Receiver<()>) {
        *self.capture_release.lock().unwrap() = Some(release);
    }

    async fn stop(self) {
        self.shutdown.cancel();
        timeout(Duration::from_secs(5), self.worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(self.address).await.is_err());
    }

    fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    async fn post(&self, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        self.send(path, &self.address.to_string(), headers, body)
            .await
    }

    async fn send(&self, path: &str, host: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let raw = tcp_request(self.address, "POST", path, host, headers, body).await;
        Reply {
            status: raw.status,
            headers: raw.headers,
            body: serde_json::from_str(&raw.body).unwrap(),
        }
    }

    async fn code(&self, request: Value) -> String {
        let body = if request.is_null() {
            String::new()
        } else {
            request.to_string()
        };
        let reply = self
            .post(
                PANEL_BOOTSTRAP_PATH,
                &[("X-Rumi-Desktop-Bootstrap", DEEP_FIXTURE_SECRET)],
                &body,
            )
            .await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body["success"], true);
        assert_eq!(reply.body["data"]["expires_in"], 90);
        reply.body["data"]["code"].as_str().unwrap().to_owned()
    }
}

struct TcpReply {
    status: u16,
    headers: String,
    body: String,
}

impl TcpReply {
    fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

async fn tcp_request(
    address: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> TcpReply {
    let mut message = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        message.push_str(&format!("{name}: {value}\r\n"));
    }
    message.push_str("\r\n");
    message.push_str(body);
    let received = timeout(Duration::from_secs(5), async {
        let mut peer = TcpStream::connect(address).await.unwrap();
        peer.write_all(message.as_bytes()).await.unwrap();
        let mut reply = String::new();
        peer.read_to_string(&mut reply).await.unwrap();
        reply
    })
    .await
    .unwrap();
    let (head, body) = received.split_once("\r\n\r\n").unwrap();
    let (status, headers) = head.split_once("\r\n").unwrap();
    TcpReply {
        status: status.split(' ').nth(1).unwrap().parse().unwrap(),
        headers: headers.to_owned(),
        body: body.to_owned(),
    }
}

fn contract_probe_reply(
    session: Result<PanelHttpSession, PanelRequestError>,
    request_id: &str,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(b"{}")));
    *response.status_mut() = match session {
        Ok(session) => {
            if let Some(cookie) = session.set_cookie.as_ref() {
                response
                    .headers_mut()
                    .insert(header::SET_COOKIE, cookie.parse().unwrap());
            }
            if session.permits_target(
                "tobkiri.service.interactive-approval.v1",
                "interactive_approval.approve",
                request_id,
            ) {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        }
        Err(PanelRequestError::ForbiddenOrigin) => StatusCode::FORBIDDEN,
        Err(PanelRequestError::Unauthorized) => StatusCode::UNAUTHORIZED,
        Err(PanelRequestError::Unavailable) => StatusCode::SERVICE_UNAVAILABLE,
    };
    response
}

struct Reply {
    status: u16,
    headers: String,
    body: Value,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    fn session_cookie(&self, cookie_name: &str) -> &str {
        let (pair, flags) = self.header("set-cookie").unwrap().split_once("; ").unwrap();
        assert_eq!(flags, "HttpOnly; Max-Age=28800; Path=/; SameSite=Strict");
        assert_eq!(pair.split_once('=').unwrap().0, cookie_name);
        pair
    }
}

fn find_header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

fn binding(activation: &str) -> PanelAuthBinding {
    PanelAuthBinding::new(
        "defaults".into(),
        "profile-a".into(),
        activation.into(),
        "plan-a".into(),
        7,
    )
    .unwrap()
}

const SHELL_FIXTURE: &[u8] = b"<main>Tobkiri Harness</main>";
const SCRIPT_FIXTURE: &[u8] = b"export const surface = 'harness';";

struct ProfileHostFixture {
    current: Arc<Mutex<PanelAuthBinding>>,
    reads: Arc<AtomicUsize>,
    contract_reads: Arc<AtomicUsize>,
}

impl ProfilePanelHost for ProfileHostFixture {
    type AssetBody = &'static [u8];

    fn profile_segment(&self) -> &str {
        "defaults"
    }

    fn capture(&self) -> impl Future<Output = PanelCaptureStatus> + Send + '_ {
        future::ready(PanelCaptureStatus::Current(
            self.current.lock().unwrap().clone(),
        ))
    }

    fn read_asset<'a>(
        &'a self,
        session: &'a PanelHttpSession,
        candidate: ProfileUiAssetCandidate,
    ) -> impl Future<
        Output = Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable>,
    > + Send
    + 'a {
        assert_eq!(session.binding(), &*self.current.lock().unwrap());
        self.reads.fetch_add(1, Ordering::Relaxed);
        let asset = match candidate.relative() {
            "ui/main.js" => Some(ProfilePanelAsset::new(
                SCRIPT_FIXTURE,
                "application/javascript; charset=utf-8",
            )),
            path if path == "ui/shell.html" || candidate.fallback() == Some("ui/shell.html") => {
                Some(ProfilePanelAsset::new(
                    SHELL_FIXTURE,
                    "text/html; charset=utf-8",
                ))
            }
            _ => None,
        };
        future::ready(Ok(asset))
    }

    fn resolve_read_contract<'a>(
        &'a self,
        selector: &ParsedContractRequest,
        _session: &PanelHttpSession,
    ) -> Result<Option<ProfileReadBinding<'a>>, ProfileReadError> {
        let (contract_id, operation_id) =
            match (selector.namespace.as_str(), selector.path.as_str()) {
                ("defaultspack", "/api/chat/conversations") => (
                    "tobkiri.resource.conversation.v1",
                    "rumi_conversation_store_pack.conversation-resource",
                ),
                ("defaultspack", "/api/fixture/events") => ("fixture.events", "fixture.read"),
                _ => return Ok(None),
            };
        Ok(Some(ProfileReadBinding {
            contract_id,
            operation_id,
            allowed_keys: &[],
            path_parameters: Default::default(),
        }))
    }

    fn read_contract<'a>(
        &'a self,
        read: AuthorizedContractRead<'a>,
        session: &'a PanelHttpSession,
    ) -> impl Future<Output = Result<ProfileReadReply, ProfileReadError>> + Send + 'a {
        assert_eq!(session.binding(), &*self.current.lock().unwrap());
        assert_eq!(read.selector().method, "GET");
        assert!(read.selector().query.is_empty());
        self.contract_reads.fetch_add(1, Ordering::Relaxed);
        if read.binding().operation_id == "fixture.read" {
            let (send, receive) = mpsc::channel(2);
            send.try_send(Bytes::from_static(b"data: first\n\n"))
                .unwrap();
            send.try_send(Bytes::from_static(b"data: second\n\n"))
                .unwrap();
            future::ready(Ok(ProfileReadReply::Events(receive)))
        } else {
            assert_eq!(
                read.binding().contract_id,
                "tobkiri.resource.conversation.v1"
            );
            future::ready(Ok(ProfileReadReply::Json(Bytes::from_static(
                br#"{"success":true,"error":null,"data":{"conversations":[],"total":0,"store_revision":1}}"#,
            ))))
        }
    }
}

struct ApprovalAssetHostFixture {
    reads: Arc<Mutex<Vec<String>>>,
}

impl ApprovalAssetHost for ApprovalAssetHostFixture {
    type AssetBody = &'static [u8];

    fn read_approval_asset<'a>(
        &'a self,
        candidate: ApprovalUiAssetCandidate,
    ) -> impl Future<
        Output = Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable>,
    > + Send
    + 'a {
        let relative = candidate.relative().to_owned();
        self.reads.lock().unwrap().push(relative.clone());
        let asset = match relative.as_str() {
            "ui/shell.html" => Some(ProfilePanelAsset::new(
                SHELL_FIXTURE,
                "text/html; charset=utf-8",
            )),
            "ui/assets/approval.js" => Some(ProfilePanelAsset::new(
                SCRIPT_FIXTURE,
                "application/javascript; charset=utf-8",
            )),
            _ => None,
        };
        future::ready(Ok(asset))
    }
}

struct ProfileServer {
    address: SocketAddr,
    auth: Arc<PanelHttpAuth>,
    current: Arc<Mutex<PanelAuthBinding>>,
    reads: Arc<AtomicUsize>,
    contract_reads: Arc<AtomicUsize>,
    shutdown: CancellationToken,
    worker: JoinHandle<std::io::Result<()>>,
}

impl ProfileServer {
    async fn start() -> Self {
        let listener = PanelListener::bind(0).await.unwrap();
        let address = listener.local_addr();
        let auth = Arc::new(PanelHttpAuth::new(
            PanelAuth::new(DEEP_FIXTURE_SECRET.into()).unwrap(),
            address.port().try_into().unwrap(),
        ));
        let current = Arc::new(Mutex::new(binding("activation-profile")));
        let reads = Arc::new(AtomicUsize::new(0));
        let contract_reads = Arc::new(AtomicUsize::new(0));
        let shutdown = CancellationToken::new();
        let host = ProfileHostFixture {
            current: current.clone(),
            reads: reads.clone(),
            contract_reads: contract_reads.clone(),
        };
        let worker =
            tokio::spawn(listener.serve_profile_frontend(shutdown.clone(), auth.clone(), host));
        Self {
            address,
            auth,
            current,
            reads,
            contract_reads,
            shutdown,
            worker,
        }
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> TcpReply {
        tcp_request(
            self.address,
            method,
            path,
            &self.address.to_string(),
            headers,
            body,
        )
        .await
    }

    fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    async fn issue(&self, fields: Value) -> String {
        let reply = self
            .request(
                "POST",
                PANEL_BOOTSTRAP_PATH,
                &[("X-Rumi-Desktop-Bootstrap", DEEP_FIXTURE_SECRET)],
                &fields.to_string(),
            )
            .await;
        assert_eq!(reply.status, 200);
        let body: Value = serde_json::from_str(&reply.body).unwrap();
        body["data"]["code"].as_str().unwrap().to_owned()
    }

    async fn exchange(&self, fields: Value, old_cookie: &str, cookie_name: &str) -> String {
        let reply = self
            .request(
                "POST",
                PANEL_EXCHANGE_PATH,
                &[("Origin", &self.origin()), ("Cookie", old_cookie)],
                &fields.to_string(),
            )
            .await;
        assert_eq!(reply.status, 200);
        let (pair, flags) = reply
            .header("set-cookie")
            .unwrap()
            .split_once("; ")
            .unwrap();
        assert_eq!(pair.split_once('=').unwrap().0, cookie_name);
        assert_eq!(flags, "HttpOnly; Max-Age=28800; Path=/; SameSite=Strict");
        pair.to_owned()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        timeout(Duration::from_secs(5), self.worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn profile_listener_admits_only_bound_authenticated_contract_reads() {
    const LIST: &str = "/api/contracts/defaultspack/GET%20%2Fapi%2Fchat%2Fconversations";
    const REQUEST_ID: &str = "x-tobkiri-request-id";
    const FIRST: &str = "664a59bb-7099-49e3-ba02-09eb50d53329";
    const SECOND: &str = "664a59bb-7099-49e3-ba02-09eb50d53330";

    let server = ProfileServer::start().await;
    assert_eq!(
        server
            .request("GET", LIST, &[(REQUEST_ID, FIRST)], "")
            .await
            .status,
        401
    );
    let code = server.issue(json!({})).await;
    let cookie = server
        .exchange(json!({"code":code}), "", PANEL_COOKIE)
        .await;
    assert_eq!(
        server
            .request("GET", LIST, &[("Cookie", &cookie)], "")
            .await
            .status,
        409
    );
    let headers = [("Cookie", cookie.as_str()), (REQUEST_ID, FIRST)];
    let wrong_namespace = LIST.replace("/defaultspack/", "/other/");
    assert_eq!(
        server
            .request("GET", &wrong_namespace, &headers, "")
            .await
            .status,
        404
    );
    assert_eq!(
        server
            .request("GET", &format!("{LIST}%3F_session_id%3Dfake"), &headers, "")
            .await
            .status,
        400
    );
    assert_eq!(server.contract_reads.load(Ordering::Relaxed), 0);

    let listing = server.request("GET", LIST, &headers, "").await;
    assert_eq!(listing.status, 200);
    let listing_data: Value = serde_json::from_str(&listing.body).unwrap();
    assert_eq!(listing_data["data"]["store_revision"], 1);
    assert_eq!(listing_data["data"]["conversations"], json!([]));
    assert!(
        listing
            .header("set-cookie")
            .unwrap()
            .starts_with(PANEL_COOKIE)
    );
    let replay = server.request("GET", LIST, &headers, "").await;
    assert_eq!(replay.status, 409);
    let next_code = server.issue(json!({})).await;
    let fresh = server
        .exchange(json!({"code":next_code}), &cookie, PANEL_COOKIE)
        .await;
    assert_eq!(
        server
            .request("GET", LIST, &[("Cookie", &fresh), (REQUEST_ID, FIRST)], "")
            .await
            .status,
        409
    );
    assert_eq!(server.contract_reads.load(Ordering::Relaxed), 1);

    let active = server.current.lock().unwrap().clone();
    let owner = server.auth.owner();
    let main = owner
        .verify_session(&active, fresh.split_once('=').unwrap().1, false)
        .unwrap()
        .unwrap();
    owner
        .record_presenter_grant(&active, "req-fixture", &main.journal_session)
        .unwrap();
    let presenter_code = server.issue(json!({"request_id":"req-fixture"})).await;
    let presenter = server
        .exchange(
            json!({"code":presenter_code,"request_id":"req-fixture"}),
            "",
            APPROVAL_COOKIE,
        )
        .await;
    let blocked = server
        .request(
            "GET",
            LIST,
            &[("Cookie", &presenter), (REQUEST_ID, SECOND)],
            "",
        )
        .await;
    assert_eq!(blocked.status, 403);
    assert!(blocked.body.contains("session_request_scope"));

    let mutation = LIST.replace("GET%20", "POST%20");
    let unavailable = server
        .request(
            "POST",
            &mutation,
            &[
                ("Cookie", &fresh),
                (REQUEST_ID, SECOND),
                ("Origin", &server.origin()),
                ("X-Rumi-CSRF", &main.csrf_token),
            ],
            "{}",
        )
        .await;
    assert_eq!(unavailable.status, 503);
    assert_eq!(server.contract_reads.load(Ordering::Relaxed), 1);

    let events = server
        .request(
            "GET",
            "/api/contracts/defaultspack/GET%20%2Fapi%2Ffixture%2Fevents",
            &[("Cookie", &fresh), (REQUEST_ID, SECOND)],
            "",
        )
        .await;
    assert_eq!(events.status, 200);
    assert_eq!(
        events.header("content-type"),
        Some("text/event-stream; charset=utf-8")
    );
    assert_eq!(
        events.header("cache-control"),
        Some("no-cache, no-transform")
    );
    assert!(events.body.contains("data: first\n\n"));
    assert!(events.body.contains("data: second\n\n"));

    *server.current.lock().unwrap() = binding("activation-rotated");
    let stale = server
        .request("GET", LIST, &[("Cookie", &fresh), (REQUEST_ID, SECOND)], "")
        .await;
    assert_eq!(stale.status, 401);
    assert_eq!(server.contract_reads.load(Ordering::Relaxed), 2);
    server.stop().await;
}

#[tokio::test]
async fn profile_frontend_exchanges_login_and_serves_assets_on_one_origin() {
    let server = ProfileServer::start().await;
    let origin = server.origin();
    for path in [
        "/static/main.js",
        "/p",
        "/p/thread/one",
        "/p/%64efaults/chat?code=x",
    ] {
        let before = server.request("GET", path, &[], "").await;
        assert_eq!(before.status, 401);
    }
    assert_eq!(server.reads.load(Ordering::Relaxed), 0);

    let code = server.issue(json!({})).await;
    let document = server
        .request(
            "GET",
            &format!("/p/defaults/chat?x=~*+%2B&%63ode={code}&x"),
            &[("Origin", &origin)],
            "",
        )
        .await;
    assert_eq!(document.status, 200);
    assert!(document.body.contains("/p/defaults/chat?x=~%2A+%2B&x="));
    assert!(!document.body.contains(&code));
    assert_eq!(document.header("cache-control"), Some("no-store"));
    assert_eq!(document.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(document.header("x-frame-options"), Some("DENY"));
    assert!(document.header("access-control-allow-origin").is_none());
    assert!(document.header("set-cookie").is_none());
    assert_eq!(server.reads.load(Ordering::Relaxed), 0);

    let cookie = server
        .exchange(json!({"code": code}), "", PANEL_COOKIE)
        .await;
    for path in ["/p/defaults/chat", "/p", "/p/thread/one"] {
        let shell = server
            .request("GET", path, &[("Cookie", &cookie)], "")
            .await;
        assert_eq!(shell.status, 200);
        assert_eq!(shell.body.as_bytes(), SHELL_FIXTURE);
    }
    let script = server
        .request(
            "GET",
            "/static/main.js?code=ignored",
            &[("Cookie", &cookie), ("Origin", &origin)],
            "",
        )
        .await;
    assert_eq!(script.status, 200);
    assert_eq!(script.body.as_bytes(), SCRIPT_FIXTURE);
    assert_eq!(
        script.header("access-control-allow-origin"),
        Some(origin.as_str())
    );
    assert_eq!(script.header("cache-control"), Some("no-store"));
    assert!(script.header("set-cookie").is_none());

    let redirect = server
        .request(
            "GET",
            "/chat/history?%63ode=x&x=1&x",
            &[("Cookie", &cookie)],
            "",
        )
        .await;
    assert_eq!(redirect.status, 302);
    assert_eq!(redirect.header("location"), Some("/chat/history?x=1&x="));
    assert!(redirect.body.is_empty());
    assert_eq!(
        server
            .request("GET", "/static/missing.js", &[("Cookie", &cookie)], "")
            .await
            .status,
        404
    );
    *server.current.lock().unwrap() = binding("activation-rotated");
    assert_eq!(
        server
            .request("GET", "/static/main.js", &[("Cookie", &cookie)], "")
            .await
            .status,
        401
    );
    server.stop().await;
}

#[tokio::test]
async fn approval_asset_listener_serves_only_bound_shell_and_declared_static_paths() {
    const CORE_PROMPT_ID: &str = "a83db15c3a524898ab7b77abab9d8bb7";

    let listener = PanelListener::bind(0).await.unwrap();
    let address = listener.local_addr();
    let host = format!("localhost:{}", address.port());
    let origin = format!("http://{host}");
    let reads = Arc::new(Mutex::new(Vec::new()));
    let shutdown = CancellationToken::new();
    let worker = tokio::spawn(listener.serve_approval_assets(
        shutdown.clone(),
        CORE_PROMPT_ID.to_owned(),
        ApprovalAssetHostFixture {
            reads: Arc::clone(&reads),
        },
    ));

    let shell = tcp_request(
        address,
        "GET",
        &format!("/approval?core_prompt_id={CORE_PROMPT_ID}"),
        &host,
        &[
            ("Origin", &origin),
            ("Cookie", "rumi_panel_session=ignored"),
        ],
        "",
    )
    .await;
    assert_eq!(shell.status, 200);
    assert_eq!(shell.body.as_bytes(), SHELL_FIXTURE);
    assert_eq!(
        shell.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(shell.header("cache-control"), Some("no-store"));
    assert_eq!(shell.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(shell.header("referrer-policy"), Some("no-referrer"));
    assert_eq!(shell.header("x-frame-options"), Some("DENY"));
    assert!(shell.header("content-security-policy").is_some());
    assert!(shell.header("access-control-allow-origin").is_none());
    assert!(shell.header("set-cookie").is_none());

    let script = tcp_request(
        address,
        "GET",
        "/static/assets/approval.js",
        &host,
        &[("Origin", &origin)],
        "",
    )
    .await;
    assert_eq!(script.status, 200);
    assert_eq!(script.body.as_bytes(), SCRIPT_FIXTURE);
    assert_eq!(
        script.header("content-type"),
        Some("application/javascript; charset=utf-8")
    );
    assert!(script.header("access-control-allow-origin").is_none());
    assert!(script.header("set-cookie").is_none());

    let missing = tcp_request(address, "GET", "/static/unlisted/route.js", &host, &[], "").await;
    assert_eq!(missing.status, 404);
    assert_ne!(missing.body.as_bytes(), SHELL_FIXTURE);

    let bad_prompt_paths = [
        "/approval".to_owned(),
        format!("/approval?core_prompt_id={CORE_PROMPT_ID}&extra=1"),
        format!("/approval?core_prompt_id={CORE_PROMPT_ID}&"),
        "/approval?core_prompt_id=a83db15c3a524898ab7b77abab9d8bb0".to_owned(),
        format!("/approval?core_prompt_id=%61{}", &CORE_PROMPT_ID[1..]),
        "/approval/".to_owned(),
    ];
    for path in bad_prompt_paths {
        assert_eq!(
            tcp_request(address, "GET", &path, &host, &[], "")
                .await
                .status,
            404,
            "unexpected approval response for {path}"
        );
    }

    for path in [
        "/api/panel/auth/bootstrap",
        "/api/contracts/defaultspack/GET%20%2Fapi%2Fchat%2Fconversations",
        "/static/assets/approval.js?x=1",
        "/static/assets/",
        "/static/../shell.html",
        "/static/%2e%2e/shell.html",
        "/static/.hidden.js",
    ] {
        assert_eq!(
            tcp_request(address, "GET", path, &host, &[], "")
                .await
                .status,
            404,
            "unexpected approval asset response for {path}"
        );
    }
    assert_eq!(
        tcp_request(
            address,
            "POST",
            &format!("/approval?core_prompt_id={CORE_PROMPT_ID}"),
            &host,
            &[],
            "{}",
        )
        .await
        .status,
        404
    );

    let foreign_origin = tcp_request(
        address,
        "GET",
        &format!("/approval?core_prompt_id={CORE_PROMPT_ID}"),
        &host,
        &[("Origin", "http://example.test")],
        "",
    )
    .await;
    assert_eq!(foreign_origin.status, 403);
    assert!(
        foreign_origin
            .header("access-control-allow-origin")
            .is_none()
    );
    let duplicate_origin = tcp_request(
        address,
        "GET",
        "/static/assets/approval.js",
        &host,
        &[("Origin", &origin), ("Origin", &origin)],
        "",
    )
    .await;
    assert_eq!(duplicate_origin.status, 403);
    assert!(
        duplicate_origin
            .header("access-control-allow-origin")
            .is_none()
    );
    assert_eq!(
        tcp_request(
            address,
            "GET",
            "/static/assets/approval.js",
            "localhost:1",
            &[],
            "",
        )
        .await
        .status,
        403
    );

    assert_eq!(
        &*reads.lock().unwrap(),
        &[
            "ui/shell.html".to_owned(),
            "ui/assets/approval.js".to_owned(),
            "ui/unlisted/route.js".to_owned(),
        ]
    );

    shutdown.cancel();
    timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn profile_frontend_exchanges_new_codes_in_the_existing_approval_window() {
    let server = ProfileServer::start().await;
    let main_code = server.issue(json!({})).await;
    let panel_cookie = server
        .exchange(json!({"code":main_code}), "", PANEL_COOKIE)
        .await;
    let active = server.current.lock().unwrap().clone();
    let owner = server.auth.owner();
    let main = owner
        .verify_session(&active, panel_cookie.split_once('=').unwrap().1, false)
        .unwrap()
        .unwrap();
    let mut previous = String::new();
    for request_id in ["req-first", "req-next"] {
        owner
            .record_presenter_grant(&active, request_id, &main.journal_session)
            .unwrap();
        let code = server.issue(json!({"request_id": request_id})).await;
        let document = server
            .request(
                "GET",
                &format!("/approval?request_id={request_id}&code={code}"),
                &[("Cookie", &previous)],
                "",
            )
            .await;
        assert_eq!(document.status, 200);
        assert!(
            document
                .body
                .contains(&format!("/approval?request_id={request_id}"))
        );
        assert!(!document.body.contains(&code));
        assert_ne!(document.body.as_bytes(), SHELL_FIXTURE);
        previous = server
            .exchange(
                json!({"code":code,"request_id":request_id}),
                &previous,
                APPROVAL_COOKIE,
            )
            .await;
        let scoped = owner
            .verify_session(&active, previous.split_once('=').unwrap().1, false)
            .unwrap()
            .unwrap();
        assert_eq!(scoped.request_scope.as_deref(), Some(request_id));
        assert_eq!(scoped.journal_session, main.journal_session);
        let approved_shell = server
            .request("GET", "/approval", &[("Cookie", &previous)], "")
            .await;
        assert_eq!(approved_shell.body.as_bytes(), SHELL_FIXTURE);
    }
    assert!(
        owner
            .verify_session(&active, panel_cookie.split_once('=').unwrap().1, false)
            .unwrap()
            .unwrap()
            .request_scope
            .is_none()
    );
    server.stop().await;
}

#[tokio::test]
async fn existing_bootstrap_and_exchange_use_the_owned_loopback_socket() {
    let server = Server::start(binding("activation-a")).await;
    let origin = server.origin();
    let refused = server.post(PANEL_BOOTSTRAP_PATH, &[], "").await;
    assert_eq!(refused.status, 401);
    assert!(refused.header("set-cookie").is_none());
    assert_eq!(server.captures.load(Ordering::Relaxed), 0);

    let desktop = [("X-Rumi-Desktop-Bootstrap", DEEP_FIXTURE_SECRET)];
    let wrong_host = server
        .send(PANEL_BOOTSTRAP_PATH, "panel.invalid", &desktop, "")
        .await;
    assert_eq!(wrong_host.status, 403);
    assert_eq!(server.captures.load(Ordering::Relaxed), 0);

    let code = server.code(Value::Null).await;
    let body = json!({ "code": code }).to_string();
    let rejected = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", "http://localhost:1")],
            &body,
        )
        .await;
    assert_eq!(rejected.status, 403);
    assert!(rejected.header("access-control-allow-origin").is_none());
    assert_eq!(server.captures.load(Ordering::Relaxed), 1);

    let reply = server
        .post(PANEL_EXCHANGE_PATH, &[("Origin", &origin)], &body)
        .await;
    assert_eq!(reply.status, 200);
    reply.session_cookie(PANEL_COOKIE);
    assert_eq!(
        reply.header("access-control-allow-origin"),
        Some(origin.as_str())
    );
    assert_eq!(reply.header("vary"), Some("Origin"));
    let payload = reply.body["data"].as_object().unwrap();
    assert_eq!(payload.len(), 3);
    assert!(payload["csrf_token"].is_string());
    assert!(
        payload["journal_scope"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert_eq!(payload["expires_in"], 28_800);
    assert_eq!(
        server
            .post(PANEL_EXCHANGE_PATH, &[("Origin", &origin)], &body)
            .await
            .status,
        401
    );
    server.stop().await;
}

#[tokio::test]
async fn capture_callback_can_suspend_and_resolve_to_a_new_generation() {
    let server = Server::start(binding("activation-a")).await;
    let (release, resume) = oneshot::channel();
    server.pause_next_capture(resume);
    {
        let capture_started = server.capture_started.notified();
        tokio::pin!(capture_started);
        let desktop = [("X-Rumi-Desktop-Bootstrap", DEEP_FIXTURE_SECRET)];
        let request = server.post(PANEL_BOOTSTRAP_PATH, &desktop, "");
        tokio::pin!(request);

        tokio::select! {
            _ = &mut capture_started => {}
            _ = &mut request => panic!("capture callback returned before it was resumed"),
        }
        server.current(PanelCaptureStatus::Current(binding("activation-b")));
        release.send(()).unwrap();

        let reply = timeout(Duration::from_secs(5), &mut request).await.unwrap();
        assert_eq!(reply.status, 200);
        let code = reply.body["data"]["code"].as_str().unwrap().to_owned();
        let exchanged = server
            .post(
                PANEL_EXCHANGE_PATH,
                &[("Origin", &server.origin())],
                &json!({ "code": code }).to_string(),
            )
            .await;
        assert_eq!(exchanged.status, 200);
    }
    server.stop().await;
}

#[tokio::test]
async fn exchanged_cookie_authenticates_same_listener_requests_with_current_browser_proof() {
    let server = Server::start(binding("activation-a")).await;
    let origin = server.origin();
    let code = server.code(Value::Null).await;
    let exchange = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", &origin)],
            &json!({ "code": code }).to_string(),
        )
        .await;
    let cookie = exchange.session_cookie(PANEL_COOKIE);
    let csrf = exchange.body["data"]["csrf_token"].as_str().unwrap();
    let start = server.captures.load(Ordering::Relaxed);
    for headers in [
        vec![("Origin", origin.as_str()), ("X-Rumi-CSRF", csrf)],
        vec![("Cookie", cookie), ("Origin", origin.as_str())],
        vec![
            ("Cookie", cookie),
            ("Origin", "http://localhost:1"),
            ("X-Rumi-CSRF", csrf),
        ],
    ] {
        let reply = server.post(CONTRACT_PROBE, &headers, "").await;
        assert_eq!(reply.status, 401);
        assert!(reply.header("set-cookie").is_none());
    }
    assert_eq!(server.captures.load(Ordering::Relaxed), start);

    let headers = [
        ("Cookie", cookie),
        ("Origin", origin.as_str()),
        ("X-Rumi-CSRF", csrf),
    ];
    let wrong_host = server
        .send(CONTRACT_PROBE, "panel.invalid", &headers, "")
        .await;
    assert_eq!(wrong_host.status, 403);
    assert_eq!(server.captures.load(Ordering::Relaxed), start);

    let accepted = server.post(CONTRACT_PROBE, &headers, "").await;
    assert_eq!(accepted.status, 200);
    assert_eq!(accepted.session_cookie(PANEL_COOKIE), cookie);
    assert_eq!(server.captures.load(Ordering::Relaxed), start + 1);

    server.current(PanelCaptureStatus::Current(binding("activation-b")));
    let stale = server.post(CONTRACT_PROBE, &headers, "").await;
    assert_eq!(stale.status, 401);
    assert!(stale.header("set-cookie").is_none());
    assert_eq!(server.captures.load(Ordering::Relaxed), start + 2);
    server.stop().await;
}

#[tokio::test]
async fn stale_and_recovering_captures_never_issue_credentials_and_fields_are_bounded() {
    let server = Server::start(binding("activation-a")).await;
    let desktop = [("X-Rumi-Desktop-Bootstrap", DEEP_FIXTURE_SECRET)];
    let expired_capture_code = server.code(Value::Null).await;
    server.current(PanelCaptureStatus::Recovering);
    assert_eq!(
        server.post(PANEL_BOOTSTRAP_PATH, &desktop, "").await.status,
        503
    );
    server.current(PanelCaptureStatus::Unavailable);
    assert_eq!(
        server.post(PANEL_BOOTSTRAP_PATH, &desktop, "").await.status,
        401
    );
    server.current(PanelCaptureStatus::Current(binding("activation-b")));
    let old_exchange = json!({ "code": expired_capture_code }).to_string();
    assert_eq!(
        server
            .post(
                PANEL_EXCHANGE_PATH,
                &[("Origin", &server.origin())],
                &old_exchange
            )
            .await
            .status,
        401,
    );
    let calls = server.captures.load(Ordering::Relaxed);
    for invalid in ["[]", "{", r#"{"request_id":"first","request_id":"other"}"#] {
        let denied = server.post(PANEL_BOOTSTRAP_PATH, &desktop, invalid).await;
        assert_eq!(denied.status, 400);
    }
    let oversized = json!({ "request_id": "a".repeat(9 * 1024) }).to_string();
    assert_eq!(
        server
            .post(PANEL_BOOTSTRAP_PATH, &desktop, &oversized)
            .await
            .status,
        413
    );
    assert_eq!(server.captures.load(Ordering::Relaxed), calls);
    server.stop().await;
}

#[tokio::test]
async fn dedicated_window_cookie_remains_request_scoped_after_a_real_exchange() {
    let current = binding("activation-a");
    let server = Server::start(current.clone()).await;
    let origin = server.origin();
    let code = server.code(Value::Null).await;
    let response = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", &origin)],
            &json!({ "code": code }).to_string(),
        )
        .await;
    let owner_cookie = response
        .session_cookie(PANEL_COOKIE)
        .split_once('=')
        .unwrap()
        .1;
    let owner = server
        .auth
        .owner()
        .verify_session(&current, owner_cookie, false)
        .unwrap()
        .unwrap();
    let request_id = "req-existing";
    server
        .auth
        .owner()
        .record_presenter_grant(&current, request_id, &owner.journal_session)
        .unwrap();
    let code = server.code(json!({ "request_id": request_id })).await;
    let rejected = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", &origin)],
            &json!({ "code": code, "request_id": "req-other" }).to_string(),
        )
        .await;
    assert_eq!(rejected.status, 401);
    let presenter = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", &origin)],
            &json!({ "code": code, "request_id": request_id }).to_string(),
        )
        .await;
    let presenter_cookie = presenter.session_cookie(APPROVAL_COOKIE);
    let newer = binding("activation-b");
    server.current(PanelCaptureStatus::Current(newer.clone()));
    let code = server.code(Value::Null).await;
    let reauthorized = server
        .post(
            PANEL_EXCHANGE_PATH,
            &[("Origin", &origin), ("Cookie", presenter_cookie)],
            &json!({ "code": code }).to_string(),
        )
        .await;
    let cookie = reauthorized
        .session_cookie(APPROVAL_COOKIE)
        .split_once('=')
        .unwrap()
        .1;
    let proof = server
        .auth
        .authenticate(
            &newer,
            &PanelHttpRequest {
                origin: &origin,
                method: "POST",
                csrf_header: reauthorized.body["data"]["csrf_token"].as_str().unwrap(),
                cookies: PanelCookies {
                    approval: cookie,
                    ..PanelCookies::default()
                },
            },
            false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(proof.session().journal_session, owner.journal_session);
    assert!(proof.permits_target(
        "tobkiri.service.interactive-approval.v1",
        "interactive_approval.approve",
        request_id,
    ));
    assert!(!proof.permits_target(
        "tobkiri.service.interactive-approval.v1",
        "interactive_approval.approve",
        "req-other",
    ));
    let csrf = reauthorized.body["data"]["csrf_token"].as_str().unwrap();
    let headers = [
        ("Cookie", reauthorized.session_cookie(APPROVAL_COOKIE)),
        ("Origin", origin.as_str()),
        ("X-Rumi-CSRF", csrf),
    ];
    let accepted = server.post(CONTRACT_PROBE, &headers, "").await;
    assert_eq!(accepted.status, 200);
    assert_eq!(
        accepted.session_cookie(APPROVAL_COOKIE),
        reauthorized.session_cookie(APPROVAL_COOKIE)
    );
    let other = server
        .post("/fixture/approval/req-other", &headers, "")
        .await;
    assert_eq!(other.status, 403);
    server.stop().await;
}

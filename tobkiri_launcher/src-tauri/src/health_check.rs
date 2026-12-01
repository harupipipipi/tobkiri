//! Kernel health-check via HTTP.
//!
//! The Kernel exposes `GET /health` on its API port (default 8765).
//! A 200 response means the Kernel is ready to serve requests.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use log::info;
use rand::{distributions::Alphanumeric, Rng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::host_contract::ExecutionProfileIdentity;

/// Reusable blocking HTTP client for health checks.
static HEALTH_CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    success: bool,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct HealthPayload {
    panel_ready: Option<bool>,
    runtime_ready: Option<bool>,
    runtime_status: Option<String>,
    desktop_challenge_response: Option<String>,
    profile_id: Option<String>,
    profile_revision: Option<String>,
    activation_id: Option<String>,
    plan_digest: Option<String>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    needs_setup: Option<bool>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    active_profile_ready: Option<bool>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    launch_ready: Option<bool>,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    native_provider_prepare_instance: Option<String>,
}

const DESKTOP_HEALTH_CHALLENGE_HEADER: &str = "X-Rumi-Desktop-Health-Challenge";

fn generate_health_challenge() -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn hmac_sha256_hex(secret: &str, message: &str) -> String {
    const BLOCK_SIZE: usize = 64;

    let mut key = secret.as_bytes().to_vec();
    if key.len() > BLOCK_SIZE {
        key = Sha256::digest(&key).to_vec();
    }
    key.resize(BLOCK_SIZE, 0);

    let mut outer_key_pad = [0x5c; BLOCK_SIZE];
    let mut inner_key_pad = [0x36; BLOCK_SIZE];
    for (idx, byte) in key.iter().enumerate() {
        outer_key_pad[idx] ^= byte;
        inner_key_pad[idx] ^= byte;
    }

    let mut inner = Sha256::new();
    inner.update(inner_key_pad);
    inner.update(message.as_bytes());
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_key_pad);
    outer.update(inner_hash);
    hex_lower(&outer.finalize())
}

fn health_client() -> &'static reqwest::blocking::Client {
    HEALTH_CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_millis(800))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // Health verifies the durable Profile, which can exceed 800 ms on
            // a cold start. Abandoning it leaves that work running while polling
            // starts more captures against the same activation lock.
            .timeout(Duration::from_secs(30))
            .build()
            .expect("failed to build health-check HTTP client")
    })
}

fn fetch_authenticated_health(port: u16, bootstrap_secret: &str) -> Result<Option<HealthPayload>> {
    fetch_authenticated_health_with_deadline(port, bootstrap_secret, None)
}

fn fetch_authenticated_health_with_deadline(
    port: u16,
    bootstrap_secret: &str,
    deadline: Option<Instant>,
) -> Result<Option<HealthPayload>> {
    let timeout = crate::preparation_budget::request_timeout(deadline, Duration::from_secs(30))?;
    if bootstrap_secret.is_empty() {
        return Ok(None);
    }

    let challenge = generate_health_challenge();
    let url = format!("http://127.0.0.1:{port}/health");
    let resp = match health_client()
        .get(&url)
        .header(DESKTOP_HEALTH_CHALLENGE_HEADER, &challenge)
        .timeout(timeout)
        .send()
    {
        Ok(resp) => resp,
        Err(_) => {
            crate::preparation_budget::check_optional(deadline)?;
            return Ok(None);
        }
    };

    crate::preparation_budget::check_optional(deadline)?;
    if !resp.status().is_success() {
        return Ok(None);
    }

    let envelope: ApiEnvelope<HealthPayload> = match resp.json() {
        Ok(payload) => payload,
        Err(_) => {
            crate::preparation_budget::check_optional(deadline)?;
            return Ok(None);
        }
    };
    crate::preparation_budget::check_optional(deadline)?;
    if !envelope.success {
        return Ok(None);
    }

    let Some(payload) = envelope.data else {
        return Ok(None);
    };
    if payload.panel_ready == Some(false) {
        return Ok(None);
    }

    let expected = hmac_sha256_hex(bootstrap_secret, &challenge);
    if !payload
        .desktop_challenge_response
        .as_deref()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(&expected))
    {
        return Ok(None);
    }
    crate::preparation_budget::check_optional(deadline)?;
    Ok(Some(payload))
}

/// Capture the exact active execution identity from an authenticated runtime.
///
/// Newer runtimes may project the tuple directly on authenticated `/health`.
/// The compatibility fallback uses the signed Application contract namespace,
/// so the Launcher never supplies a product-specific contract constant.
pub(crate) fn authenticated_runtime_identity(
    port: u16,
    bootstrap_secret: &str,
    contract_namespace: &str,
) -> Result<ExecutionProfileIdentity> {
    authenticated_runtime_identity_with_deadline(port, bootstrap_secret, contract_namespace, None)
}

pub(crate) fn authenticated_runtime_identity_until(
    port: u16,
    bootstrap_secret: &str,
    contract_namespace: &str,
    deadline: Instant,
) -> Result<ExecutionProfileIdentity> {
    authenticated_runtime_identity_with_deadline(
        port,
        bootstrap_secret,
        contract_namespace,
        Some(deadline),
    )
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn authenticated_provider_prepare_instance_until(
    port: u16,
    bootstrap_secret: &str,
    identity: &ExecutionProfileIdentity,
    deadline: Instant,
) -> Result<Option<String>> {
    let Some(health) =
        fetch_authenticated_health_with_deadline(port, bootstrap_secret, Some(deadline))?
    else {
        return Ok(None);
    };
    if !identity_from_health(&health)?.is_some_and(|current| current.matches(identity)) {
        return Ok(None);
    }
    Ok(health.native_provider_prepare_instance.filter(|value| {
        value.len() == 32
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }))
}

fn authenticated_runtime_identity_with_deadline(
    port: u16,
    bootstrap_secret: &str,
    contract_namespace: &str,
    deadline: Option<Instant>,
) -> Result<ExecutionProfileIdentity> {
    let health = fetch_authenticated_health_with_deadline(port, bootstrap_secret, deadline)?
        .context("authenticated runtime health is unavailable")?;
    if let Some(identity) = identity_from_health(&health)? {
        return Ok(identity);
    }
    validate_contract_namespace(contract_namespace)?;

    let origin = format!("http://127.0.0.1:{port}");
    let cookie = exchange_panel_session(port, bootstrap_secret, deadline)?;
    let profile = health_client()
        .get(format!(
            "{origin}/api/contracts/{contract_namespace}/GET%20%2Fapi%2Fruntime-surface%2Fprofile"
        ))
        .header(
            reqwest::header::COOKIE,
            format!("rumi_panel_session={cookie}"),
        )
        .header("X-Tobkiri-Request-ID", random_uuid_v4())
        .timeout(crate::preparation_budget::request_timeout(
            deadline,
            Duration::from_secs(30),
        )?)
        .send()
        .context("canonical runtime profile read failed")?;
    crate::preparation_budget::check_optional(deadline)?;
    if !profile.status().is_success() {
        bail!(
            "canonical runtime profile read returned {}",
            profile.status()
        );
    }
    let envelope: ApiEnvelope<Value> = profile
        .json()
        .context("canonical runtime profile response is malformed")?;
    crate::preparation_budget::check_optional(deadline)?;
    if !envelope.success {
        bail!("canonical runtime profile read was rejected");
    }
    identity_from_runtime_surface(
        &envelope
            .data
            .context("canonical runtime profile response has no data")?,
    )
}

#[derive(Debug, Serialize)]
struct PanelExchangeRequest {
    code: String,
}

fn exchange_panel_session(
    port: u16,
    bootstrap_secret: &str,
    deadline: Option<Instant>,
) -> Result<String> {
    let code = match deadline {
        Some(deadline) => {
            crate::request_panel_bootstrap_code_with_retry_until(port, bootstrap_secret, deadline)
        }
        None => crate::request_panel_bootstrap_code_with_retry(port, bootstrap_secret),
    }
    .context("failed to issue a profile identity bootstrap code")?;
    let origin = format!("http://127.0.0.1:{port}");
    let exchange = health_client()
        .post(format!("{origin}/api/panel/auth/exchange"))
        .header("Origin", &origin)
        .json(&PanelExchangeRequest { code })
        .timeout(crate::preparation_budget::request_timeout(
            deadline,
            Duration::from_secs(30),
        )?)
        .send()
        .context("profile identity panel exchange failed")?;
    crate::preparation_budget::check_optional(deadline)?;
    if !exchange.status().is_success() {
        bail!(
            "profile identity panel exchange returned {}",
            exchange.status()
        );
    }
    exchange
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .find_map(|value| {
            let value = value.to_str().ok()?;
            let (name, rest) = value.split_once('=')?;
            (name.trim() == "rumi_panel_session")
                .then(|| rest.split(';').next().unwrap_or_default().trim().to_owned())
        })
        .filter(|value| !value.is_empty())
        .context("profile identity panel exchange did not return a session cookie")
}

fn validate_contract_namespace(value: &str) -> Result<()> {
    let mut parts = value.split(['.', '_', '-']);
    let first = parts.next().unwrap_or_default();
    if value.len() > 128
        || first.is_empty()
        || !first.as_bytes()[0].is_ascii_lowercase()
        || !first
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        || parts.any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        bail!("signed Application contract namespace is invalid");
    }
    Ok(())
}

pub(crate) fn validate_application_route(route: &str) -> Result<()> {
    profile_id_from_screen_route(route).map(|_| ())
}

pub(crate) fn profile_id_from_screen_route(route: &str) -> Result<Option<String>> {
    if let Some(qualified) = route.strip_prefix("/p/") {
        let (encoded_profile, application_route) = qualified
            .split_once('/')
            .context("Profile screen route is missing its Application route")?;
        let profile_id = decode_profile_path_segment(encoded_profile)?;
        crate::host_contract::validate_profile_id(&profile_id)?;
        if encode_profile_path_segment(&profile_id)? != encoded_profile {
            bail!("Profile screen route identity is not canonically encoded");
        }
        validate_unqualified_application_route(&format!("/{application_route}"))?;
        return Ok(Some(profile_id));
    }
    validate_unqualified_application_route(route)?;
    Ok(None)
}

pub(crate) fn encode_profile_path_segment(profile_id: &str) -> Result<String> {
    crate::host_contract::validate_profile_id(profile_id)?;
    let mut encoded = String::with_capacity(profile_id.len());
    for byte in profile_id.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    Ok(encoded)
}

fn validate_unqualified_application_route(route: &str) -> Result<()> {
    if route.is_empty()
        || route.len() > 2048
        || !route.starts_with('/')
        || route.starts_with("//")
        || route.contains(|character| matches!(character, '\\' | '?' | '#' | '%'))
        || route.bytes().any(|byte| byte.is_ascii_control())
        || route
            .split('/')
            .any(|segment| matches!(segment, "." | ".."))
    {
        bail!("active Application launch route is not a safe same-origin path");
    }
    Ok(())
}

fn decode_profile_path_segment(value: &str) -> Result<String> {
    if value.is_empty() || value.len() > 512 {
        bail!("Profile screen route identity is invalid");
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                bail!("Profile screen route identity is invalid");
            }
            let high =
                hex_value(bytes[index + 1]).context("Profile screen route identity is invalid")?;
            let low =
                hex_value(bytes[index + 2]).context("Profile screen route identity is invalid")?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            if !bytes[index].is_ascii_alphanumeric()
                && !matches!(bytes[index], b'-' | b'_' | b'.' | b'~')
            {
                bail!("Profile screen route identity is invalid");
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).context("Profile screen route identity is not UTF-8")
}

fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'A'..=b'F' => Some(value - b'A' + 10),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}

fn identity_from_health(payload: &HealthPayload) -> Result<Option<ExecutionProfileIdentity>> {
    let values = (
        payload.profile_id.as_deref(),
        payload.profile_revision.as_deref(),
        payload.activation_id.as_deref(),
        payload.plan_digest.as_deref(),
    );
    if values.0.is_none() && values.1.is_none() && values.2.is_none() && values.3.is_none() {
        return Ok(None);
    }
    let identity = ExecutionProfileIdentity::new(
        values.0.context("health profile_id is incomplete")?,
        values.1.context("health profile_revision is incomplete")?,
        values.2.context("health activation_id is incomplete")?,
        values.3.context("health plan_digest is incomplete")?,
    )?;
    Ok(Some(identity))
}

fn identity_from_runtime_surface(data: &Value) -> Result<ExecutionProfileIdentity> {
    let profile_id = data
        .get("profile_id")
        .and_then(Value::as_str)
        .context("runtime profile response is missing profile_id")?;
    let profile_revision = data
        .get("profile_revision")
        .and_then(Value::as_str)
        .context("runtime profile response is missing profile_revision")?;
    let plan_digest = data
        .get("plan_digest")
        .and_then(Value::as_str)
        .context("runtime profile response is missing plan_digest")?;
    let activation_id = data
        .get("activation_id")
        .and_then(Value::as_str)
        .or_else(|| {
            data.get("activation_record")
                .and_then(|value| value.get("activation_id"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            data.get("data")
                .and_then(|value| value.get("activation_record"))
                .and_then(|value| value.get("activation_id"))
                .and_then(Value::as_str)
        })
        .context("runtime profile response is missing activation_id")?;
    ExecutionProfileIdentity::new(profile_id, profile_revision, activation_id, plan_digest)
}

fn random_uuid_v4() -> String {
    let mut bytes = [0_u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Send a health-check request that proves the listener knows the desktop
/// bootstrap secret without disclosing that secret to an untrusted local port.
pub fn check_authenticated_health(port: u16, bootstrap_secret: &str) -> Result<bool> {
    Ok(fetch_authenticated_health(port, bootstrap_secret)?.is_some())
}

pub(crate) fn check_authenticated_health_until(
    port: u16,
    bootstrap_secret: &str,
    deadline: Instant,
) -> Result<bool> {
    Ok(fetch_authenticated_health_with_deadline(port, bootstrap_secret, Some(deadline))?.is_some())
}

/// Return whether an authenticated Kernel has completed runtime activation.
pub fn check_authenticated_runtime_ready(port: u16, bootstrap_secret: &str) -> Result<bool> {
    Ok(fetch_authenticated_health(port, bootstrap_secret)?
        .and_then(|payload| payload.runtime_ready)
        .unwrap_or(false))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthenticatedRuntimeReadiness {
    Pending,
    Ready,
    Failed,
    ProfileReconfirmationRequired,
}

fn runtime_readiness_from_health(payload: Option<HealthPayload>) -> AuthenticatedRuntimeReadiness {
    let Some(payload) = payload else {
        return AuthenticatedRuntimeReadiness::Pending;
    };
    match payload.runtime_status.as_deref() {
        Some("error") => AuthenticatedRuntimeReadiness::Failed,
        Some("profile_reconfirmation_required") => {
            AuthenticatedRuntimeReadiness::ProfileReconfirmationRequired
        }
        _ if payload.runtime_ready == Some(true) => AuthenticatedRuntimeReadiness::Ready,
        _ => AuthenticatedRuntimeReadiness::Pending,
    }
}

/// Inspect authenticated runtime readiness separately from panel availability.
pub(crate) fn check_authenticated_runtime_readiness(
    port: u16,
    bootstrap_secret: &str,
) -> Result<AuthenticatedRuntimeReadiness> {
    Ok(runtime_readiness_from_health(fetch_authenticated_health(
        port,
        bootstrap_secret,
    )?))
}

pub(crate) fn check_authenticated_runtime_readiness_until(
    port: u16,
    bootstrap_secret: &str,
    deadline: Instant,
) -> Result<AuthenticatedRuntimeReadiness> {
    Ok(runtime_readiness_from_health(
        fetch_authenticated_health_with_deadline(port, bootstrap_secret, Some(deadline))?,
    ))
}

/// Verify that the active capture already satisfies the Setup reconcile route.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn authenticate_ready_setup_runtime(
    port: u16,
    bootstrap_secret: &str,
    expected: &ExecutionProfileIdentity,
) -> Result<bool> {
    let Some(health) = fetch_authenticated_health(port, bootstrap_secret)? else {
        return Ok(false);
    };
    setup_runtime_matches(&health, expected)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) fn authenticate_setup_reconfirmation(port: u16, bootstrap_secret: &str) -> Result<bool> {
    let Some(health) = fetch_authenticated_health(port, bootstrap_secret)? else {
        return Ok(false);
    };
    setup_reconfirmation_matches(&health)
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn setup_reconfirmation_matches(health: &HealthPayload) -> Result<bool> {
    if health.panel_ready != Some(true)
        || health.runtime_ready != Some(false)
        || health.runtime_status.as_deref() != Some("profile_reconfirmation_required")
        || health.needs_setup != Some(true)
        || health.active_profile_ready != Some(false)
        || health.launch_ready != Some(false)
    {
        return Ok(false);
    }
    Ok(identity_from_health(health)?.is_none())
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn setup_runtime_matches(
    health: &HealthPayload,
    expected: &ExecutionProfileIdentity,
) -> Result<bool> {
    if health.panel_ready != Some(true)
        || health.runtime_ready != Some(true)
        || health.runtime_status.as_deref() != Some("runtime_ready")
        || health.needs_setup != Some(false)
        || health.active_profile_ready != Some(true)
    {
        return Ok(false);
    }
    Ok(identity_from_health(health)?.is_some_and(|actual| actual.matches(expected)))
}

/// Send a single health-check request.
///
/// Returns `Ok(true)` if the Kernel responded with HTTP 200,
/// `Ok(false)` for any other status or a connection error.
pub fn check_health(port: u16) -> Result<bool> {
    check_health_with_timeout(port, Duration::from_secs(5))
}

fn check_health_with_timeout(port: u16, timeout: Duration) -> Result<bool> {
    let url = format!("http://127.0.0.1:{port}/health");

    match health_client().get(&url).timeout(timeout).send() {
        Ok(resp) => {
            if !resp.status().is_success() {
                return Ok(false);
            }

            let envelope: ApiEnvelope<HealthPayload> = match resp.json() {
                Ok(payload) => payload,
                Err(_) => return Ok(true),
            };

            if !envelope.success {
                return Ok(false);
            }

            Ok(envelope
                .data
                .and_then(|payload| payload.panel_ready)
                .unwrap_or(true))
        }
        Err(_) => Ok(false),
    }
}

/// Poll `GET /health` until the Kernel is ready or `timeout_secs` elapses.
///
/// Checks every 200 ms.
pub fn wait_for_healthy(port: u16, timeout_secs: u64) -> Result<()> {
    info!("Waiting for Kernel health-check on port {port} (timeout {timeout_secs}s) ...");

    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(timeout_secs);
    let interval = Duration::from_millis(200);

    while start.elapsed() < timeout {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        if check_health_with_timeout(port, remaining.min(Duration::from_secs(5)))? {
            info!("Kernel healthy after ~{:?}", start.elapsed());
            return Ok(());
        }
        std::thread::sleep(interval.min(timeout.saturating_sub(start.elapsed())));
    }

    bail!("Kernel did not become healthy within {timeout_secs}s on port {port}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_preparation_budget_rejects_all_authenticated_reads() {
        let deadline = Instant::now();
        assert!(check_authenticated_health_until(0, "secret", deadline)
            .unwrap_err()
            .to_string()
            .contains("deadline expired"));
        assert!(
            check_authenticated_runtime_readiness_until(0, "secret", deadline)
                .unwrap_err()
                .to_string()
                .contains("deadline expired")
        );
        assert!(
            authenticated_runtime_identity_until(0, "secret", "defaultspack", deadline)
                .unwrap_err()
                .to_string()
                .contains("deadline expired")
        );
    }

    #[test]
    fn health_waits_for_inflight_profile_verification() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        for bounded_wait in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                std::thread::sleep(Duration::from_millis(1100));
                let body = r#"{"success":true,"data":{"panel_ready":true}}"#;
                let response = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                if !bounded_wait {
                    response.unwrap();
                }
            });
            if bounded_wait {
                assert!(wait_for_healthy(port, 1).is_err());
            } else {
                assert!(check_health(port).unwrap());
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn check_health_unreachable_port() {
        let result = check_health(1);
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[test]
    fn hmac_sha256_hex_matches_known_vector() {
        assert_eq!(
            hmac_sha256_hex("key", "The quick brown fox jumps over the lazy dog"),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn profile_screen_routes_validate_identity_and_inner_application_route() {
        for route in [
            "/p/profile-a/chat",
            "/p/%E5%88%A9%E7%94%A8%E8%80%85/coding",
            "/p/profile%21%27%28%29%2A/chat",
            "/chat",
        ] {
            validate_application_route(route).unwrap();
        }
        for route in [
            "/p/profile-a",
            "/p//chat",
            "/p/profile%2Fa/chat",
            "/p/profile%2Da/chat",
            "/p/profile%2da/chat",
            "/p/profile!'()*/chat",
            "/p/profile-a/../chat",
            "/p/profile-a/chat?code=x",
        ] {
            assert!(validate_application_route(route).is_err(), "{route}");
        }
    }

    #[test]
    fn authenticated_health_identity_requires_all_four_bindings() {
        let payload = HealthPayload {
            panel_ready: Some(true),
            runtime_ready: Some(true),
            runtime_status: Some("runtime_ready".into()),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            needs_setup: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            active_profile_ready: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            launch_ready: None,
            desktop_challenge_response: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            native_provider_prepare_instance: None,
            profile_id: Some("profile-a".into()),
            profile_revision: Some(format!("sha256:{}", "a".repeat(64))),
            activation_id: Some("activation:profile-a-2026".into()),
            plan_digest: Some(format!("sha256:{}", "b".repeat(64))),
        };
        let identity = identity_from_health(&payload).unwrap().unwrap();
        assert_eq!(identity.profile_id, "profile-a");
        assert_eq!(identity.activation_id, "activation:profile-a-2026");
    }

    #[test]
    fn authenticated_health_identity_rejects_missing_activation_binding() {
        let payload = HealthPayload {
            panel_ready: Some(true),
            runtime_ready: Some(true),
            runtime_status: Some("runtime_ready".into()),
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            needs_setup: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            active_profile_ready: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            launch_ready: None,
            desktop_challenge_response: None,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            native_provider_prepare_instance: None,
            profile_id: Some("profile-a".into()),
            profile_revision: Some(format!("sha256:{}", "a".repeat(64))),
            activation_id: None,
            plan_digest: Some(format!("sha256:{}", "b".repeat(64))),
        };
        assert!(identity_from_health(&payload).is_err());
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn setup_runtime_requires_ready_capture_and_exact_active_identity() {
        let ready = serde_json::json!({
            "panel_ready": true,
            "runtime_ready": true,
            "runtime_status": "runtime_ready",
            "needs_setup": false,
            "active_profile_ready": true,
            "profile_id": "profile-a",
            "profile_revision": format!("sha256:{}", "a".repeat(64)),
            "activation_id": "activation:profile-a-2026",
            "plan_digest": format!("sha256:{}", "b".repeat(64)),
        });
        let payload = serde_json::from_value(ready.clone()).unwrap();
        let expected = identity_from_health(&payload).unwrap().unwrap();
        assert!(setup_runtime_matches(&payload, &expected).unwrap());

        for (key, state) in [
            ("panel_ready", serde_json::json!(false)),
            ("runtime_ready", serde_json::json!(false)),
            (
                "runtime_status",
                serde_json::json!("profile_reconfirmation_required"),
            ),
            ("needs_setup", serde_json::json!(true)),
            ("active_profile_ready", serde_json::Value::Null),
            (
                "activation_id",
                serde_json::json!("activation:profile-a-2027"),
            ),
        ] {
            let mut invalid = ready.clone();
            invalid[key] = state;
            let payload = serde_json::from_value(invalid).unwrap();
            assert!(
                !setup_runtime_matches(&payload, &expected).unwrap(),
                "{key}"
            );
        }
        let mut control_session = ready.clone();
        for key in [
            "profile_id",
            "profile_revision",
            "activation_id",
            "plan_digest",
        ] {
            control_session.as_object_mut().unwrap().remove(key);
        }
        assert!(!setup_runtime_matches(
            &serde_json::from_value(control_session).unwrap(),
            &expected,
        )
        .unwrap());

        let mut missing_identity = ready;
        missing_identity
            .as_object_mut()
            .unwrap()
            .remove("plan_digest");
        assert!(setup_runtime_matches(
            &serde_json::from_value(missing_identity).unwrap(),
            &expected,
        )
        .is_err());
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn profile_reconfirmation_requires_panel_only_health_without_execution_identity() {
        let reconfirmation = serde_json::json!({
            "panel_ready": true,
            "runtime_ready": false,
            "runtime_status": "profile_reconfirmation_required",
            "needs_setup": true,
            "active_profile_ready": false,
            "launch_ready": false,
        });
        assert!(setup_reconfirmation_matches(
            &serde_json::from_value(reconfirmation.clone()).unwrap()
        )
        .unwrap());
        for (key, invalid) in [
            ("runtime_status", serde_json::json!("panel_ready")),
            ("panel_ready", serde_json::json!(false)),
            ("runtime_ready", serde_json::json!(true)),
            ("needs_setup", serde_json::json!(false)),
            ("active_profile_ready", serde_json::Value::Null),
            ("launch_ready", serde_json::json!(true)),
        ] {
            let mut health = reconfirmation.clone();
            health[key] = invalid;
            assert!(
                !setup_reconfirmation_matches(&serde_json::from_value(health).unwrap()).unwrap(),
                "{key}"
            );
        }
        let mut execution = reconfirmation;
        execution["profile_id"] = serde_json::json!("profile-a");
        execution["profile_revision"] = serde_json::json!(format!("sha256:{}", "a".repeat(64)));
        execution["activation_id"] = serde_json::json!("activation:profile-a-2026");
        execution["plan_digest"] = serde_json::json!(format!("sha256:{}", "b".repeat(64)));
        assert!(
            !setup_reconfirmation_matches(&serde_json::from_value(execution).unwrap()).unwrap()
        );
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn setup_runtime_ready_requires_a_recent_bootstrap_challenge() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let expected = ExecutionProfileIdentity::new(
            "profile-a",
            format!("sha256:{}", "a".repeat(64)),
            "activation:profile-a-2026",
            format!("sha256:{}", "b".repeat(64)),
        )
        .unwrap();
        for current_challenge in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let identity = expected.clone();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                assert!(request_line.starts_with("GET /health "));
                let challenge = reader
                    .lines()
                    .map(|line| line.unwrap())
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case(DESKTOP_HEALTH_CHALLENGE_HEADER)
                            .then(|| value.trim().to_owned())
                    })
                    .unwrap();
                let response_challenge = if current_challenge {
                    &challenge
                } else {
                    "previous"
                };
                let body = serde_json::json!({"success": true, "data": {
                    "panel_ready": true,
                    "runtime_ready": true,
                    "runtime_status": "runtime_ready",
                    "needs_setup": false,
                    "active_profile_ready": true,
                    "profile_id": identity.profile_id,
                    "profile_revision": identity.profile_revision,
                    "activation_id": identity.activation_id,
                    "plan_digest": identity.plan_digest,
                    "desktop_challenge_response": hmac_sha256_hex("fixture", response_challenge),
                }})
                .to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            });
            assert_eq!(
                authenticate_ready_setup_runtime(port, "fixture", &expected).unwrap(),
                current_challenge,
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn shell_runtime_readiness_rejects_panel_only_and_failed_runtime() {
        let mut payload: HealthPayload = serde_json::from_value(serde_json::json!({
            "panel_ready": true,
            "runtime_ready": false,
            "runtime_status": "panel_ready"
        }))
        .unwrap();
        assert_eq!(
            runtime_readiness_from_health(Some(payload)),
            AuthenticatedRuntimeReadiness::Pending
        );

        payload = serde_json::from_value(serde_json::json!({
            "panel_ready": true,
            "runtime_ready": false,
            "runtime_status": "error"
        }))
        .unwrap();
        assert_eq!(
            runtime_readiness_from_health(Some(payload)),
            AuthenticatedRuntimeReadiness::Failed
        );

        payload = serde_json::from_value(serde_json::json!({
            "panel_ready": true,
            "runtime_ready": false,
            "runtime_status": "profile_reconfirmation_required"
        }))
        .unwrap();
        assert_eq!(
            runtime_readiness_from_health(Some(payload)),
            AuthenticatedRuntimeReadiness::ProfileReconfirmationRequired
        );

        payload = serde_json::from_value(serde_json::json!({
            "panel_ready": true,
            "runtime_ready": true,
            "runtime_status": "runtime_ready"
        }))
        .unwrap();
        assert_eq!(
            runtime_readiness_from_health(Some(payload)),
            AuthenticatedRuntimeReadiness::Ready
        );
    }

    #[test]
    fn runtime_surface_identity_requires_all_four_bindings() {
        let data = serde_json::json!({
            "profile_id": "profile-a",
            "profile_revision": format!("sha256:{}", "a".repeat(64)),
            "plan_digest": format!("sha256:{}", "b".repeat(64)),
            "data": {
                "activation_record": {"activation_id": "activation:profile-a-2026"}
            }
        });
        let identity = identity_from_runtime_surface(&data).unwrap();
        assert_eq!(identity.profile_id, "profile-a");
        assert_eq!(identity.activation_id, "activation:profile-a-2026");
    }

    #[test]
    fn runtime_surface_identity_rejects_missing_activation_binding() {
        let data = serde_json::json!({
            "profile_id": "profile-a",
            "profile_revision": format!("sha256:{}", "a".repeat(64)),
            "plan_digest": format!("sha256:{}", "b".repeat(64))
        });
        assert!(identity_from_runtime_surface(&data).is_err());
    }

    #[test]
    fn signed_contract_namespace_rejects_path_injection() {
        assert!(validate_contract_namespace("fixture.application-2").is_ok());
        assert!(validate_contract_namespace("../escape").is_err());
        assert!(validate_contract_namespace("fixture/application").is_err());
        assert!(validate_contract_namespace("Fixture.application").is_err());
    }
}

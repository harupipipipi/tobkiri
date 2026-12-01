//! In-process credentials for the Launcher panel and its approval window.
//!
//! The listener obtains each binding from a current Host capture. The Broker
//! supplies the journal owner only after verifying the approval request.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub mod profile_assets;

mod http;
pub use http::{
    APPROVAL_COOKIE, PANEL_COOKIE, PanelCookies, PanelHttpAuth, PanelHttpExchange,
    PanelHttpRequest, PanelHttpSession,
};

#[cfg(feature = "listener")]
mod approval_assets;
#[cfg(feature = "listener")]
mod contract_replay;
#[cfg(feature = "listener")]
mod contract_wire;
#[cfg(feature = "listener")]
mod listener;
#[cfg(feature = "listener")]
mod profile_contract;
#[cfg(feature = "listener")]
mod profile_http;
#[cfg(feature = "listener")]
mod routes;
#[cfg(feature = "listener")]
mod webview_bootstrap;

#[cfg(feature = "listener")]
pub use approval_assets::ApprovalAssetHost;
#[cfg(feature = "listener")]
pub use contract_wire::ParsedContractRequest;
#[cfg(feature = "listener")]
pub use listener::PanelListener;
#[cfg(feature = "listener")]
pub use profile_assets::ApprovalUiAssetCandidate;
#[cfg(feature = "listener")]
pub use profile_contract::{
    AuthorizedContractRead, ProfileReadBinding, ProfileReadError, ProfileReadReply,
};
#[cfg(feature = "listener")]
pub use profile_http::{ProfileAssetUnavailable, ProfilePanelAsset, ProfilePanelHost};
#[cfg(feature = "listener")]
pub use routes::{
    PANEL_BOOTSTRAP_PATH, PANEL_EXCHANGE_PATH, PanelCaptureStatus, PanelRequestError,
};
#[cfg(feature = "listener")]
pub use tokio_util::sync::CancellationToken as ApprovalAssetStop;

// Private implementation experiment; no ordinary listener route is registered.
#[cfg(all(test, feature = "listener"))]
mod bootstrap_health;

#[cfg(all(test, feature = "listener"))]
mod listener_tests;

const CODE_TTL: Duration = Duration::from_secs(90);
const SESSION_TTL: Duration = Duration::from_secs(8 * 60 * 60);
const JOURNAL_LABEL: &[u8] = b"tobkiri.panel.mutation-journal.v1\0";
const VM_DISABLED_LABEL: &[u8] = b"tobkiri.desktop-health.packvm-disabled.v1";

type Fingerprint = [u8; 32];
type Proof = Hmac<Sha256>;

/// The identity of one Host-verified execution or Setup capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelAuthBinding {
    profile_id: String,
    profile_revision: String,
    activation_id: String,
    plan_digest: String,
    security_epoch: u64,
}

impl PanelAuthBinding {
    /// Project identity from an already verified and current Host capture.
    pub fn new(
        profile_id: String,
        profile_revision: String,
        activation_id: String,
        plan_digest: String,
        security_epoch: u64,
    ) -> Result<Self, PanelAuthError> {
        if security_epoch == 0
            || [&profile_id, &profile_revision, &activation_id, &plan_digest]
                .into_iter()
                .any(|field| field.trim().is_empty())
        {
            return Err(PanelAuthError::InvalidCapture);
        }
        Ok(Self {
            profile_id,
            profile_revision,
            activation_id,
            plan_digest,
            security_epoch,
        })
    }

    /// Return the currentness epoch of the authenticated Host capture.
    pub fn security_epoch(&self) -> u64 {
        self.security_epoch
    }
}

/// Login code forwarded by the Launcher to the panel.
pub struct LoginCode {
    pub code: String,
    pub expires_in: Duration,
}

/// Credentials returned to the listener after a code exchange.
pub struct PanelExchange {
    pub session_cookie: String,
    pub csrf_token: String,
    pub expires_in: Duration,
    pub journal_scope: String,
    pub request_scope: Option<String>,
}

/// Host-only authorization attached to an authenticated panel request.
pub struct PanelSession {
    pub journal_session: String,
    pub csrf_token: String,
    pub expires_in: Duration,
    pub request_scope: Option<String>,
}

/// Errors from the native authentication owner.
#[derive(Debug, thiserror::Error)]
pub enum PanelAuthError {
    /// The credential owner could not complete the operation.
    #[error("panel authentication is unavailable")]
    Unavailable,
    /// The Host supplied an incomplete capture identity.
    #[error("panel authentication capture is invalid")]
    InvalidCapture,
    /// The Broker supplied an invalid presenter grant.
    #[error("approval presenter grant is invalid")]
    InvalidPresenter,
}

struct Expiring<T> {
    until: Instant,
    value: T,
}

struct PendingCode {
    binding: PanelAuthBinding,
    request_scope: Option<String>,
}

struct PresenterGrant {
    binding: PanelAuthBinding,
    journal_session: String,
    code: Option<Fingerprint>,
}

struct ActiveSession {
    binding: PanelAuthBinding,
    journal_session: String,
    csrf_token: String,
    request_scope: Option<String>,
}

#[derive(Default)]
struct Credentials {
    codes: HashMap<Fingerprint, Expiring<PendingCode>>,
    sessions: HashMap<Fingerprint, Expiring<ActiveSession>>,
    presenters: HashMap<String, Expiring<PresenterGrant>>,
}

impl Credentials {
    fn expire(&mut self, now: Instant) {
        self.codes.retain(|_, code| code.until > now);
        self.sessions.retain(|_, session| session.until > now);
        self.presenters.retain(|_, grant| grant.until > now);
    }
}

/// In-memory owner of a single panel listener's credentials and journal scope.
pub struct PanelAuth {
    secret: Zeroizing<String>,
    secret_digest: Fingerprint,
    journal_scope: String,
    credentials: Mutex<Credentials>,
}

impl PanelAuth {
    /// Create the credential owner from the existing sealed Launcher secret.
    pub fn new(bootstrap_secret: String) -> Result<Self, PanelAuthError> {
        let secret = Zeroizing::new(bootstrap_secret);
        if secret.is_empty() {
            return Err(PanelAuthError::Unavailable);
        }
        let journal_digest = Sha256::new()
            .chain_update(JOURNAL_LABEL)
            .chain_update(secret.as_bytes())
            .finalize();
        Ok(Self {
            secret_digest: fingerprint(&secret),
            secret,
            journal_scope: format!("sha256:{}", hex::encode(journal_digest)),
            credentials: Mutex::default(),
        })
    }

    /// Authenticate the Launcher at the trusted loopback boundary.
    pub fn verifies_bootstrap_secret(&self, candidate: &str) -> bool {
        bool::from(self.secret_digest.ct_eq(&fingerprint(candidate)))
    }

    /// Sign a bounded Launcher health challenge in the existing wire format.
    pub fn desktop_challenge(&self, challenge: &str, packvm_disabled: bool) -> Option<String> {
        // Match Python's unicode scalar count and its strip() boundary.
        if challenge.is_empty()
            || challenge.chars().take(257).count() > 256
            || challenge.trim_matches(python_space) != challenge
        {
            return None;
        }
        let key = self.secret.as_bytes();
        let proof = if packvm_disabled {
            let scoped_key = hmac(VM_DISABLED_LABEL, key);
            hmac(&scoped_key, challenge.as_bytes())
        } else {
            hmac(key, challenge.as_bytes())
        };
        Some(hex::encode(proof))
    }

    /// Record a presenter grant using the journal owner confirmed by the Broker.
    pub fn record_presenter_grant(
        &self,
        binding: &PanelAuthBinding,
        request_id: &str,
        journal_session: &str,
    ) -> Result<(), PanelAuthError> {
        if !valid_request_id(request_id)
            || journal_session.is_empty()
            || journal_session.chars().take(513).count() > 512
            || journal_session.contains('.')
        {
            return Err(PanelAuthError::InvalidPresenter);
        }
        let mut state = self
            .credentials
            .lock()
            .map_err(|_| PanelAuthError::Unavailable)?;
        let now = Instant::now();
        state.expire(now);
        state.presenters.insert(
            request_id.to_owned(),
            Expiring {
                until: now + CODE_TTL,
                value: PresenterGrant {
                    binding: binding.clone(),
                    journal_session: journal_session.to_owned(),
                    code: None,
                },
            },
        );
        Ok(())
    }

    /// Issue a login code after the caller authenticates the Launcher.
    pub fn issue_login_code(
        &self,
        binding: &PanelAuthBinding,
        presenter_request_id: &str,
    ) -> Result<LoginCode, PanelAuthError> {
        let code = token()?;
        let digest = fingerprint(&code);
        let mut state = self
            .credentials
            .lock()
            .map_err(|_| PanelAuthError::Unavailable)?;
        let now = Instant::now();
        state.expire(now);
        if state.codes.contains_key(&digest) {
            return Err(PanelAuthError::Unavailable);
        }
        let request_scope = state
            .presenters
            .get_mut(presenter_request_id)
            .filter(|grant| grant.value.binding == *binding && grant.value.code.is_none())
            .map(|grant| {
                grant.value.code = Some(digest);
                presenter_request_id.to_owned()
            });
        state.codes.insert(
            digest,
            Expiring {
                until: now + CODE_TTL,
                value: PendingCode {
                    binding: binding.clone(),
                    request_scope,
                },
            },
        );
        Ok(LoginCode {
            code,
            expires_in: CODE_TTL,
        })
    }

    /// Consume a code and mint the session and CSRF pair for its exact binding.
    pub fn exchange_code(
        &self,
        binding: &PanelAuthBinding,
        code: &str,
        previous_cookie: &str,
        presenter_request_id: &str,
    ) -> Result<Option<PanelExchange>, PanelAuthError> {
        if code.is_empty() {
            return Ok(None);
        }
        let code_digest = fingerprint(code);
        let mut state = self
            .credentials
            .lock()
            .map_err(|_| PanelAuthError::Unavailable)?;
        let now = Instant::now();
        state.expire(now);
        let Some(code) = state.codes.get(&code_digest) else {
            return Ok(None);
        };
        if code.value.binding != *binding {
            return Ok(None);
        }
        let request_scope = code.value.request_scope.clone();
        let grant = if let Some(request_id) = request_scope.as_ref() {
            let Some(grant) = state.presenters.get(request_id).filter(|grant| {
                request_id == presenter_request_id
                    && grant.value.binding == *binding
                    && grant.value.code == Some(code_digest)
            }) else {
                return Ok(None);
            };
            Some(&grant.value)
        } else {
            None
        };
        let session_cookie = token()?;
        let csrf_token = token()?;
        let session_digest = fingerprint(&session_cookie);
        if state.sessions.contains_key(&session_digest) {
            return Err(PanelAuthError::Unavailable);
        }
        let previous_digest = fingerprint(previous_cookie);
        let (journal_session, request_scope) = if let Some(grant) = grant {
            let journal_session = grant.journal_session.clone();
            state.presenters.remove(presenter_request_id);
            (journal_session, request_scope)
        } else if let Some(previous) = state.sessions.get(&previous_digest).filter(|previous| {
            previous.value.binding.profile_id == binding.profile_id
                && previous.value.binding.security_epoch == binding.security_epoch
        }) {
            let parent = (
                previous.value.journal_session.clone(),
                previous.value.request_scope.clone(),
            );
            state.sessions.remove(&previous_digest);
            parent
        } else {
            (hex::encode(session_digest), None)
        };
        state.codes.remove(&code_digest);
        state.sessions.insert(
            session_digest,
            Expiring {
                until: now + SESSION_TTL,
                value: ActiveSession {
                    binding: binding.clone(),
                    journal_session,
                    csrf_token: csrf_token.clone(),
                    request_scope: request_scope.clone(),
                },
            },
        );
        Ok(Some(PanelExchange {
            session_cookie,
            csrf_token,
            expires_in: SESSION_TTL,
            journal_scope: self.journal_scope.clone(),
            request_scope,
        }))
    }

    /// Verify the session against the current binding and optionally renew its idle deadline.
    pub fn verify_session(
        &self,
        binding: &PanelAuthBinding,
        cookie: &str,
        renew: bool,
    ) -> Result<Option<PanelSession>, PanelAuthError> {
        let mut state = self
            .credentials
            .lock()
            .map_err(|_| PanelAuthError::Unavailable)?;
        let now = Instant::now();
        state.expire(now);
        let Some(session) = state
            .sessions
            .get_mut(&fingerprint(cookie))
            .filter(|session| session.value.binding == *binding)
        else {
            return Ok(None);
        };
        if renew {
            session.until = now + SESSION_TTL;
        }
        Ok(Some(PanelSession {
            journal_session: session.value.journal_session.clone(),
            csrf_token: session.value.csrf_token.clone(),
            expires_in: SESSION_TTL,
            request_scope: session.value.request_scope.clone(),
        }))
    }

    /// Invalidate the named cookie upon logout.
    pub fn revoke_session(&self, cookie: &str) -> Result<(), PanelAuthError> {
        let mut state = self
            .credentials
            .lock()
            .map_err(|_| PanelAuthError::Unavailable)?;
        state.sessions.remove(&fingerprint(cookie));
        Ok(())
    }
}

fn token() -> Result<String, PanelAuthError> {
    let mut random = Zeroizing::new([0; 48]);
    getrandom::fill(&mut *random).map_err(|_| PanelAuthError::Unavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(&random[..]))
}

fn fingerprint(value: &str) -> Fingerprint {
    Sha256::digest(value).into()
}

fn hmac(key: &[u8], value: &[u8]) -> Fingerprint {
    let mut signer = Proof::new_from_slice(key).expect("HMAC accepts any key length");
    signer.update(value);
    signer.finalize().into_bytes().into()
}

fn valid_request_id(value: &str) -> bool {
    (1..=160).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

#[cfg(test)]
mod tests;

//! Authentication at the existing loopback panel HTTP boundary.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    time::Duration,
};

use subtle::ConstantTimeEq;

use crate::{LoginCode, PanelAuth, PanelAuthBinding, PanelAuthError, PanelSession, fingerprint};

/// The ordinary panel session cookie.
pub const PANEL_COOKIE: &str = "rumi_panel_session";
/// The dedicated approval window's confined session cookie.
pub const APPROVAL_COOKIE: &str = "rumi_approval_session";

/// Selected values of the two existing cookies, decoded by the HTTP listener.
#[derive(Clone, Copy, Default)]
pub struct PanelCookies<'a> {
    pub panel: &'a str,
    pub approval: &'a str,
}

impl<'a> PanelCookies<'a> {
    fn named(self) -> [(&'static str, &'a str); 2] {
        [(PANEL_COOKIE, self.panel), (APPROVAL_COOKIE, self.approval)]
    }

    fn previous_cookie(self) -> &'a str {
        self.named()
            .into_iter()
            .map(|(_, cookie)| cookie)
            .find(|cookie| !cookie.is_empty())
            .unwrap_or_default()
    }
}

/// Metadata taken by the listener from the HTTP request.
pub struct PanelHttpRequest<'a> {
    pub method: &'a str,
    pub origin: &'a str,
    pub csrf_header: &'a str,
    pub cookies: PanelCookies<'a>,
}

/// The existing exchange body fields plus the separate Set-Cookie header.
pub struct PanelHttpExchange {
    pub set_cookie: String,
    pub csrf_token: String,
    pub expires_in: Duration,
    pub journal_scope: String,
}

/// Authenticated host-only request state and a same-surface refresh header.
pub struct PanelHttpSession {
    binding: PanelAuthBinding,
    session: PanelSession,
    pub set_cookie: Option<String>,
}

impl PanelHttpSession {
    /// Identity used when verifying the request cookie.
    pub fn binding(&self) -> &PanelAuthBinding {
        &self.binding
    }

    /// Retrieve the authenticated journal owner and its confinement.
    pub fn session(&self) -> &PanelSession {
        &self.session
    }

    /// Apply the approval window's confinement before ordinary Broker authorization.
    pub fn permits_target(&self, contract: &str, operation: &str, request_id: &str) -> bool {
        self.session.request_scope.as_ref().is_none_or(|scope| {
            contract == "tobkiri.service.interactive-approval.v1"
                && matches!(
                    operation,
                    "interactive_approval.get"
                        | "interactive_approval.approve"
                        | "interactive_approval.deny"
                )
                && scope == request_id
        })
    }
}

/// Connect a listener's real port and Host captures to one credential owner.
pub struct PanelHttpAuth {
    owner: PanelAuth,
    origins: [String; 2],
}

impl PanelHttpAuth {
    /// The port must come from the bound loopback listener.
    pub fn new(owner: PanelAuth, port: NonZeroU16) -> Self {
        Self {
            owner,
            origins: [
                format!("http://127.0.0.1:{port}"),
                format!("http://localhost:{port}"),
            ],
        }
    }

    /// The trusted Broker uses this owner to record a verified presenter grant.
    pub fn owner(&self) -> &PanelAuth {
        &self.owner
    }

    /// Return a CORS origin only for the two exact listener origins.
    pub fn allowed_origin<'a>(&self, origin: &'a str) -> Option<&'a str> {
        self.origins
            .iter()
            .any(|allowed| allowed == origin)
            .then_some(origin)
    }

    pub(crate) fn verify_desktop_peer(&self, peer: IpAddr, secret: &str) -> bool {
        accepted_peer(peer) && self.owner.verifies_bootstrap_secret(secret)
    }

    pub(crate) fn verify_browser_origin(&self, peer: IpAddr, origin: &str) -> bool {
        accepted_peer(peer) && self.allowed_origin(origin).is_some()
    }

    #[cfg(feature = "listener")]
    pub(crate) fn verify_host(&self, host: &str) -> bool {
        self.origins
            .iter()
            .any(|origin| origin.strip_prefix("http://") == Some(host))
    }

    /// Issue a code after the Launcher proves its secret from a loopback socket.
    pub fn bootstrap(
        &self,
        peer: IpAddr,
        bootstrap_secret: &str,
        binding: &PanelAuthBinding,
        request_id: &str,
    ) -> Result<Option<LoginCode>, PanelAuthError> {
        if !self.verify_desktop_peer(peer, bootstrap_secret) {
            return Ok(None);
        }
        self.owner.issue_login_code(binding, request_id).map(Some)
    }

    /// Exchange the existing one-time code on the exact listener origin.
    pub fn exchange(
        &self,
        peer: IpAddr,
        origin: &str,
        binding: &PanelAuthBinding,
        code: &str,
        cookies: PanelCookies<'_>,
        request_id: &str,
    ) -> Result<Option<PanelHttpExchange>, PanelAuthError> {
        if !self.verify_browser_origin(peer, origin) {
            return Ok(None);
        }
        self.owner
            .exchange_code(binding, code, cookies.previous_cookie(), request_id)
            .map(|exchange| {
                exchange.map(|exchange| {
                    let name = if exchange.request_scope.is_some() {
                        APPROVAL_COOKIE
                    } else {
                        PANEL_COOKIE
                    };
                    PanelHttpExchange {
                        set_cookie: set_cookie(name, &exchange.session_cookie, exchange.expires_in),
                        csrf_token: exchange.csrf_token,
                        expires_in: exchange.expires_in,
                        journal_scope: exchange.journal_scope,
                    }
                })
            })
    }

    /// Verify the present cookie and enforce Origin + CSRF for mutation requests.
    pub fn authenticate(
        &self,
        binding: &PanelAuthBinding,
        request: &PanelHttpRequest<'_>,
        renew: bool,
    ) -> Result<Option<PanelHttpSession>, PanelAuthError> {
        let mutation = ["POST", "PUT", "PATCH", "DELETE"]
            .iter()
            .any(|method| request.method.eq_ignore_ascii_case(method));
        for (name, cookie) in request.cookies.named() {
            if cookie.is_empty() {
                continue;
            }
            let Some(session) = self.owner.verify_session(binding, cookie, renew)? else {
                continue;
            };
            if mutation
                && (self.allowed_origin(request.origin).is_none()
                    || !bool::from(
                        fingerprint(request.csrf_header).ct_eq(&fingerprint(&session.csrf_token)),
                    ))
            {
                return Ok(None);
            }
            return Ok(Some(PanelHttpSession {
                binding: binding.clone(),
                set_cookie: renew.then(|| set_cookie(name, cookie, session.expires_in)),
                session,
            }));
        }
        Ok(None)
    }
}

pub(crate) fn accepted_peer(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST,
        IpAddr::V6(v6) => {
            v6 == Ipv6Addr::LOCALHOST || v6.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST)
        }
    }
}

fn set_cookie(name: &str, value: &str, ttl: Duration) -> String {
    format!(
        "{name}={value}; HttpOnly; Max-Age={}; Path=/; SameSite=Strict",
        ttl.as_secs()
    )
}

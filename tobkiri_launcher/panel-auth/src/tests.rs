use std::sync::Barrier;

use super::*;

fn binding() -> PanelAuthBinding {
    PanelAuthBinding::new(
        "defaults".into(),
        "profile-a".into(),
        "activation-a".into(),
        "plan-a".into(),
        7,
    )
    .unwrap()
}

fn owner() -> PanelAuth {
    PanelAuth::new("desktop-bootstrap".into()).unwrap()
}

fn login(auth: &PanelAuth, binding: &PanelAuthBinding, previous_cookie: &str) -> PanelExchange {
    let code = auth.issue_login_code(binding, "").unwrap();
    auth.exchange_code(binding, &code.code, previous_cookie, "")
        .unwrap()
        .unwrap()
}

fn verified(
    auth: &PanelAuth,
    binding: &PanelAuthBinding,
    exchange: &PanelExchange,
) -> PanelSession {
    auth.verify_session(binding, &exchange.session_cookie, false)
        .unwrap()
        .unwrap()
}

#[test]
fn health_proofs_and_journal_match_the_existing_python_owner() {
    // These vectors come from PanelAuthManager with the same dummy secret,
    // Unicode challenge, and five-part binding.
    let auth = owner();
    assert!(auth.verifies_bootstrap_secret("desktop-bootstrap"));
    assert!(!auth.verifies_bootstrap_secret("desktop-bootstraq"));
    assert!(!auth.verifies_bootstrap_secret(""));
    assert!(PanelAuth::new(String::new()).is_err());
    assert_eq!(
        auth.desktop_challenge("challenge-α", false).as_deref(),
        Some("cd2e3cdd6f1aa8d7441b14d8d544d88e292a037c6a85c8af198b810721a07614")
    );
    assert_eq!(
        auth.desktop_challenge("challenge-α", true).as_deref(),
        Some("0b33a5230b7a3d5b269e94eafe65fc0fee0478b608cc9d9e1fcc6f20dcc4d1ec")
    );
    for invalid in ["", " challenge", "challenge\u{1f}", "challenge\u{a0}"] {
        assert!(auth.desktop_challenge(invalid, true).is_none());
    }
    assert!(auth.desktop_challenge(&"α".repeat(256), false).is_some());
    assert!(auth.desktop_challenge(&"α".repeat(257), false).is_none());

    assert_eq!(
        login(&auth, &binding(), "").journal_scope,
        "sha256:83860922cb75e6ba68e2e4bea36f325bc91a7df84db0e0ed453618244b0d26e8"
    );
}

#[test]
fn code_and_cookie_require_all_five_parts_of_the_capture() {
    let auth = owner();
    let binding = binding();
    let different_captures = [
        PanelAuthBinding {
            profile_id: "other".into(),
            ..binding.clone()
        },
        PanelAuthBinding {
            profile_revision: "other".into(),
            ..binding.clone()
        },
        PanelAuthBinding {
            activation_id: "other".into(),
            ..binding.clone()
        },
        PanelAuthBinding {
            plan_digest: "other".into(),
            ..binding.clone()
        },
        PanelAuthBinding {
            security_epoch: 8,
            ..binding.clone()
        },
    ];

    let code = auth.issue_login_code(&binding, "").unwrap();
    assert_eq!(code.expires_in.as_secs(), 90);
    assert_eq!(URL_SAFE_NO_PAD.decode(&code.code).unwrap().len(), 48);
    for different in &different_captures {
        assert!(
            auth.exchange_code(different, &code.code, "", "")
                .unwrap()
                .is_none()
        );
    }
    let session = auth
        .exchange_code(&binding, &code.code, "", "")
        .unwrap()
        .unwrap();
    assert_eq!(session.expires_in.as_secs(), 28_800);
    assert_eq!(
        URL_SAFE_NO_PAD
            .decode(&session.session_cookie)
            .unwrap()
            .len(),
        48
    );
    assert_eq!(
        URL_SAFE_NO_PAD.decode(&session.csrf_token).unwrap().len(),
        48
    );
    assert_ne!(session.session_cookie, session.csrf_token);
    assert_eq!(
        verified(&auth, &binding, &session).csrf_token,
        session.csrf_token
    );
    for different in &different_captures {
        assert!(
            auth.verify_session(different, &session.session_cookie, true)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        auth.exchange_code(&binding, &code.code, "", "")
            .unwrap()
            .is_none()
    );
}

#[test]
fn only_one_concurrent_exchange_consumes_the_code() {
    let auth = owner();
    let binding = binding();
    let code = auth.issue_login_code(&binding, "").unwrap().code;
    let barrier = Barrier::new(2);
    let exchange = || {
        barrier.wait();
        auth.exchange_code(&binding, &code, "", "")
            .unwrap()
            .is_some()
    };
    std::thread::scope(|scope| {
        let peer = scope.spawn(exchange);
        assert_ne!(exchange(), peer.join().unwrap());
    });
}

#[test]
fn fresh_code_rotates_credentials_and_preserves_only_same_incarnation_journal() {
    let auth = owner();
    let before = binding();
    let first = login(&auth, &before, "");
    let journal = verified(&auth, &before, &first).journal_session;
    let after = PanelAuthBinding {
        profile_revision: "profile-b".into(),
        activation_id: "activation-b".into(),
        plan_digest: "plan-b".into(),
        ..before.clone()
    };
    assert!(
        auth.verify_session(&after, &first.session_cookie, true)
            .unwrap()
            .is_none()
    );
    let second = login(&auth, &after, &first.session_cookie);
    assert_ne!(first.session_cookie, second.session_cookie);
    assert_ne!(first.csrf_token, second.csrf_token);
    assert!(
        auth.verify_session(&before, &first.session_cookie, false)
            .unwrap()
            .is_none()
    );
    assert_eq!(verified(&auth, &after, &second).journal_session, journal);

    for changed in [
        PanelAuthBinding {
            profile_id: "other".into(),
            ..after.clone()
        },
        PanelAuthBinding {
            security_epoch: 8,
            ..after.clone()
        },
    ] {
        let minted = login(&auth, &changed, &second.session_cookie);
        assert_ne!(verified(&auth, &changed, &minted).journal_session, journal);
        assert_eq!(verified(&auth, &after, &second).journal_session, journal);
    }
    auth.revoke_session(&second.session_cookie).unwrap();
    let after_revocation = login(&auth, &after, &second.session_cookie);
    assert_ne!(
        verified(&auth, &after, &after_revocation).journal_session,
        journal
    );
}

#[test]
fn presenter_code_keeps_the_exact_journal_and_scope_through_reauthorization() {
    let auth = owner();
    let binding = binding();
    let regular_cookie = login(&auth, &binding, "");
    let journal = verified(&auth, &binding, &regular_cookie).journal_session;
    let request = "req-presenter";
    for invalid in ["", "request with spaces", "request.1", "依頼"] {
        assert!(matches!(
            auth.record_presenter_grant(&binding, invalid, &journal),
            Err(PanelAuthError::InvalidPresenter)
        ));
    }
    auth.record_presenter_grant(&binding, request, &journal)
        .unwrap();
    let dedicated = auth.issue_login_code(&binding, request).unwrap().code;
    let unmarked = auth.issue_login_code(&binding, request).unwrap().code;
    for invalid in ["", "req-other"] {
        assert!(
            auth.exchange_code(&binding, &dedicated, "", invalid)
                .unwrap()
                .is_none()
        );
    }
    let ordinary = auth
        .exchange_code(&binding, &unmarked, "", request)
        .unwrap()
        .unwrap();
    assert!(ordinary.request_scope.is_none());
    assert_ne!(
        verified(&auth, &binding, &ordinary).journal_session,
        journal
    );

    let presenter = auth
        .exchange_code(&binding, &dedicated, "", request)
        .unwrap()
        .unwrap();
    assert_eq!(presenter.request_scope.as_deref(), Some(request));
    let presenter_session = verified(&auth, &binding, &presenter);
    assert_eq!(presenter_session.request_scope.as_deref(), Some(request));
    assert_eq!(presenter_session.journal_session, journal);
    assert!(
        verified(&auth, &binding, &regular_cookie)
            .request_scope
            .is_none()
    );
    assert!(
        auth.exchange_code(&binding, &dedicated, "", request)
            .unwrap()
            .is_none()
    );

    let newer = PanelAuthBinding {
        activation_id: "activation-b".into(),
        ..binding
    };
    let renewed = login(&auth, &newer, &presenter.session_cookie);
    assert_eq!(renewed.request_scope.as_deref(), Some(request));
    assert_eq!(verified(&auth, &newer, &renewed).journal_session, journal);
}

#[test]
fn expiry_and_renewal_are_checked_before_authorizing_access() {
    let auth = owner();
    let binding = binding();
    let session = login(&auth, &binding, "");
    let digest = fingerprint(&session.session_cookie);
    let soon = Instant::now() + Duration::from_secs(60);
    auth.credentials
        .lock()
        .unwrap()
        .sessions
        .get_mut(&digest)
        .unwrap()
        .until = soon;
    auth.verify_session(&binding, &session.session_cookie, false)
        .unwrap()
        .unwrap();
    assert_eq!(
        auth.credentials.lock().unwrap().sessions[&digest].until,
        soon
    );
    auth.verify_session(&binding, &session.session_cookie, true)
        .unwrap()
        .unwrap();
    assert!(auth.credentials.lock().unwrap().sessions[&digest].until > soon);

    let code = auth.issue_login_code(&binding, "").unwrap().code;
    auth.record_presenter_grant(&binding, "req-for-expiry", "owner-journal")
        .unwrap();
    let presenter = auth
        .issue_login_code(&binding, "req-for-expiry")
        .unwrap()
        .code;
    {
        let now = Instant::now();
        let mut credentials = auth.credentials.lock().unwrap();
        credentials.sessions.get_mut(&digest).unwrap().until = now;
        credentials
            .codes
            .get_mut(&fingerprint(&code))
            .unwrap()
            .until = now;
        credentials
            .presenters
            .get_mut("req-for-expiry")
            .unwrap()
            .until = now;
    }
    assert!(
        auth.verify_session(&binding, &session.session_cookie, true)
            .unwrap()
            .is_none()
    );
    assert!(
        auth.exchange_code(&binding, &code, "", "")
            .unwrap()
            .is_none()
    );
    assert!(
        auth.exchange_code(&binding, &presenter, "", "req-for-expiry")
            .unwrap()
            .is_none()
    );
}

const ORIGIN: &str = "http://127.0.0.1:8765";

fn http_owner() -> PanelHttpAuth {
    PanelHttpAuth::new(owner(), 8765.try_into().unwrap())
}

fn cookie(response: &PanelHttpExchange, expected_name: &str) -> String {
    let (pair, attributes) = response.set_cookie.split_once("; ").unwrap();
    assert_eq!(
        attributes,
        "HttpOnly; Max-Age=28800; Path=/; SameSite=Strict"
    );
    let (name, value) = pair.split_once('=').unwrap();
    assert_eq!(name, expected_name);
    value.to_owned()
}

#[test]
fn http_bootstrap_and_exchange_require_loopback_and_the_bound_origin() {
    let http = http_owner();
    let binding = binding();
    let localhost = "127.0.0.1".parse().unwrap();
    let non_loopback = "192.0.2.1".parse().unwrap();
    let cookies = PanelCookies::default();
    assert!(
        http.bootstrap(non_loopback, "desktop-bootstrap", &binding, "")
            .unwrap()
            .is_none()
    );
    assert!(
        http.bootstrap(localhost, "wrong", &binding, "")
            .unwrap()
            .is_none()
    );
    let code = http
        .bootstrap(localhost, "desktop-bootstrap", &binding, "")
        .unwrap()
        .unwrap()
        .code;
    for bad_origin in [
        "",
        "null",
        "http://localhost:8766",
        "http://127.0.0.1:8765/",
        "http://127.0.0.1.example:8765",
        "https://localhost:8765",
    ] {
        assert!(
            http.exchange(localhost, bad_origin, &binding, &code, cookies, "")
                .unwrap()
                .is_none()
        );
    }
    assert!(
        http.exchange(non_loopback, ORIGIN, &binding, &code, cookies, "")
            .unwrap()
            .is_none()
    );
    let response = http
        .exchange(
            localhost,
            "http://localhost:8765",
            &binding,
            &code,
            cookies,
            "",
        )
        .unwrap()
        .unwrap();
    assert!(!cookie(&response, PANEL_COOKIE).is_empty());
    assert!(
        http.exchange(localhost, ORIGIN, &binding, &code, cookies, "")
            .unwrap()
            .is_none()
    );
}

#[test]
fn http_uses_strict_separate_cookies_and_confines_the_approval_window() {
    let http = http_owner();
    let before = binding();
    let localhost = "::ffff:127.0.0.1".parse().unwrap();
    let ordinary = login(http.owner(), &before, "");
    let journal = verified(http.owner(), &before, &ordinary).journal_session;
    let request_id = "req-http";
    http.owner()
        .record_presenter_grant(&before, request_id, &journal)
        .unwrap();
    let code = http
        .bootstrap(localhost, "desktop-bootstrap", &before, request_id)
        .unwrap()
        .unwrap()
        .code;
    let response = http
        .exchange(
            localhost,
            ORIGIN,
            &before,
            &code,
            PanelCookies::default(),
            request_id,
        )
        .unwrap()
        .unwrap();
    let approval_cookie = cookie(&response, APPROVAL_COOKIE);

    let approval_only = PanelCookies {
        approval: &approval_cookie,
        ..PanelCookies::default()
    };
    let verified_request = PanelHttpRequest {
        method: "POST",
        origin: ORIGIN,
        csrf_header: &response.csrf_token,
        cookies: approval_only,
    };
    let presenter = http
        .authenticate(&before, &verified_request, true)
        .unwrap()
        .unwrap();
    assert_eq!(presenter.session().journal_session, journal);
    assert_eq!(
        presenter.set_cookie.as_deref(),
        Some(response.set_cookie.as_str())
    );
    let contract = "tobkiri.service.interactive-approval.v1";
    for allowed in [
        "interactive_approval.get",
        "interactive_approval.approve",
        "interactive_approval.deny",
    ] {
        assert!(presenter.permits_target(contract, allowed, request_id));
    }
    for (target, operation, id) in [
        (contract, "interactive_approval.open", request_id),
        (contract, "interactive_approval.get", "request-other"),
        ("outside", "interactive_approval.get", request_id),
    ] {
        assert!(!presenter.permits_target(target, operation, id));
    }

    let together = PanelCookies {
        panel: &ordinary.session_cookie,
        approval: &approval_cookie,
    };
    let both = PanelHttpRequest {
        cookies: together,
        ..verified_request
    };
    assert!(http.authenticate(&before, &both, true).unwrap().is_none());
    let ordinary_request = PanelHttpRequest {
        csrf_header: &ordinary.csrf_token,
        ..both
    };
    let ordinary_auth = http
        .authenticate(&before, &ordinary_request, true)
        .unwrap()
        .unwrap();
    assert!(ordinary_auth.session().request_scope.is_none());
    assert!(ordinary_auth.set_cookie.unwrap().starts_with(PANEL_COOKIE));

    let invalid_panel = PanelHttpRequest {
        cookies: PanelCookies {
            panel: "unknown",
            approval: &approval_cookie,
        },
        ..verified_request
    };
    assert!(
        http.authenticate(&before, &invalid_panel, false)
            .unwrap()
            .unwrap()
            .set_cookie
            .is_none()
    );

    let after = PanelAuthBinding {
        activation_id: "activation-b".into(),
        ..before
    };
    let refreshed = http
        .bootstrap(localhost, "desktop-bootstrap", &after, "")
        .unwrap()
        .unwrap()
        .code;
    let scoped = http
        .exchange(localhost, ORIGIN, &after, &refreshed, approval_only, "")
        .unwrap()
        .unwrap();
    let new_cookie = cookie(&scoped, APPROVAL_COOKIE);
    assert!(
        http.owner()
            .verify_session(&after, &approval_cookie, false)
            .unwrap()
            .is_none()
    );
    let session = http
        .owner()
        .verify_session(&after, &new_cookie, false)
        .unwrap()
        .unwrap();
    assert_eq!(session.journal_session, journal);
    assert_eq!(session.request_scope.as_deref(), Some(request_id));
}

#[test]
fn http_checks_origin_and_csrf_for_each_mutation_method() {
    let http = http_owner();
    let binding = binding();
    let credentials = login(http.owner(), &binding, "");
    let cookies = PanelCookies {
        panel: &credentials.session_cookie,
        ..PanelCookies::default()
    };
    for method in ["post", "PUT", "PATCH", "DELETE"] {
        let invalid = PanelHttpRequest {
            method,
            origin: "http://localhost:8766",
            csrf_header: &credentials.csrf_token,
            cookies,
        };
        assert!(
            http.authenticate(&binding, &invalid, false)
                .unwrap()
                .is_none()
        );
        let invalid = PanelHttpRequest {
            origin: ORIGIN,
            csrf_header: "forged",
            ..invalid
        };
        assert!(
            http.authenticate(&binding, &invalid, false)
                .unwrap()
                .is_none()
        );
        let valid = PanelHttpRequest {
            csrf_header: &credentials.csrf_token,
            ..invalid
        };
        assert!(
            http.authenticate(&binding, &valid, false)
                .unwrap()
                .is_some()
        );
    }
    let read = PanelHttpRequest {
        method: "GET",
        origin: "",
        csrf_header: "",
        cookies,
    };
    assert!(http.authenticate(&binding, &read, false).unwrap().is_some());
}

#[test]
fn host_capture_must_have_all_fields_and_a_valid_epoch() {
    for (profile, revision, activation, plan, epoch) in [
        ("defaults", "profile-a", "activation-a", "plan-a", 0),
        ("", "profile-a", "activation-a", "plan-a", 7),
        ("defaults", "", "activation-a", "plan-a", 7),
        ("defaults", "profile-a", "", "plan-a", 7),
        ("defaults", "profile-a", "activation-a", "", 7),
    ] {
        assert!(matches!(
            PanelAuthBinding::new(
                profile.into(),
                revision.into(),
                activation.into(),
                plan.into(),
                epoch
            ),
            Err(PanelAuthError::InvalidCapture)
        ));
    }
}

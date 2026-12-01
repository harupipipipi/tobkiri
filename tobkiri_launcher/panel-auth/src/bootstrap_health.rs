//! Private projection seam; no listener registration or capture authority.
//!
//! PanelListener already owns bounded Hyper framing and joined retirement.
//! A future Host must supply actual current bootstrap observations before these
//! responses may be routed. This module intentionally has no deployment-proof,
//! execution-identity, asset-availability, port, or source-admission constructor.
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Response, StatusCode};
use serde_json::{Value, json};

use crate::{PanelAuth, routes::envelope};

/// Observations only, never an authority capability or an execution-ready claim.
enum ProfileObservation<'a> {
    Fresh { template_available: bool },
    Reconfirmation { diagnostic: &'a str },
    ActiveRuntime,
}

#[derive(Clone, Copy)]
enum ReadinessObservation {
    Starting,
    PanelReady,
    Reconfirmation,
}

/// The original lifecycle refuses to capture while activation/health owns it.
#[derive(Clone, Copy)]
struct CaptureFence {
    transition_active: bool,
    activation_locked: bool,
    health_capture_busy: bool,
    epoch_before: u64,
    epoch_after: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum ProjectionBoundary {
    ActiveRuntimeHandoff,
    UnsupportedObservation,
}

fn setup_data(
    profile: &ProfileObservation<'_>,
    readiness: ReadinessObservation,
) -> Result<Value, ProjectionBoundary> {
    if matches!(profile, ProfileObservation::ActiveRuntime) {
        return Err(ProjectionBoundary::ActiveRuntimeHandoff);
    }
    let reconfirmation = matches!(profile, ProfileObservation::Reconfirmation { .. });
    if reconfirmation != matches!(readiness, ReadinessObservation::Reconfirmation) {
        return Err(ProjectionBoundary::UnsupportedObservation);
    }
    let mut data = match profile {
        ProfileObservation::Fresh { template_available } => json!({
            "needs_setup": template_available,
            "reason": if *template_available { "explicit_bootstrap_confirmation_required" } else { "profile_activation_required" },
            "setup_state": if *template_available { "profile_transaction_required" } else { "profile_activation_required" },
            "host_catalog_verified": true,
            "profile_ceremony_available": !template_available,
            "active_profile_ready": false,
            "launch_ready": false,
            "defaults_bootstrap_required": template_available,
        }),
        ProfileObservation::Reconfirmation { diagnostic } => json!({
            "needs_setup": true,
            "reason": "profile_reconfirmation_required",
            "setup_state": "profile_reconfirmation_required",
            "denial_diagnostic": diagnostic,
            "host_catalog_verified": true,
            "profile_ceremony_available": true,
            "active_profile_ready": false,
            "launch_ready": false,
            "defaults_bootstrap_required": false,
        }),
        ProfileObservation::ActiveRuntime => unreachable!(),
    };
    data["panel_ready"] = json!(!matches!(readiness, ReadinessObservation::Starting));
    data["runtime_ready"] = json!(false);
    data["runtime_status"] = json!(match readiness {
        ReadinessObservation::Starting => "starting",
        ReadinessObservation::PanelReady => "panel_ready",
        ReadinessObservation::Reconfirmation => "profile_reconfirmation_required",
    });
    data["runtime_error"] = match profile {
        ProfileObservation::Reconfirmation { diagnostic } => json!(diagnostic),
        _ => Value::Null,
    };
    Ok(data)
}

fn setup_status(
    profile: &ProfileObservation<'_>,
    readiness: ReadinessObservation,
) -> Result<Response<Full<Bytes>>, ProjectionBoundary> {
    Ok(envelope(
        StatusCode::OK,
        setup_data(profile, readiness)?,
        None,
        None,
    ))
}

fn health(
    profile: &ProfileObservation<'_>,
    readiness: ReadinessObservation,
    fence: CaptureFence,
    challenge: &str,
    auth: &PanelAuth,
) -> Result<Response<Full<Bytes>>, ProjectionBoundary> {
    let status = setup_data(profile, readiness)?;
    let pending = fence.transition_active
        || fence.activation_locked
        || fence.health_capture_busy
        || fence.epoch_before != fence.epoch_after;
    let mut data = if pending {
        let panel_ready = !matches!(readiness, ReadinessObservation::Starting);
        json!({
            "status":"ok", "needs_setup":true, "panel_ready":panel_ready,
            "runtime_ready":false,
            "runtime_status":if panel_ready { "panel_ready" } else { "starting" },
            "runtime_error":null, "host_catalog_verified":false,
            "profile_ceremony_available":false, "active_profile_ready":false,
            "launch_ready":false, "defaults_bootstrap_required":false,
        })
    } else {
        json!({
            "status":"ok", "needs_setup":status["needs_setup"],
            "panel_ready":status["panel_ready"], "runtime_ready":status["runtime_ready"],
            "runtime_status":status["runtime_status"], "runtime_error":status["runtime_error"],
            "host_catalog_verified":status["host_catalog_verified"],
            "profile_ceremony_available":status["profile_ceremony_available"],
            "active_profile_ready":status["active_profile_ready"],
            "launch_ready":status["launch_ready"],
            "defaults_bootstrap_required":status["defaults_bootstrap_required"],
        })
    };
    // The ordinary MAC authenticates the response, not caller authorization.
    // No disabled-mode flag/proof is inferred or synthesized by this seam.
    if let Some(proof) = auth.desktop_challenge(challenge, false) {
        data["desktop_challenge_response"] = json!(proof);
    }
    Ok(envelope(StatusCode::OK, data, None, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    const SECRET: &str = "synthetic-public-fixture-secret";
    fn fence() -> CaptureFence {
        CaptureFence {
            transition_active: false,
            activation_locked: false,
            health_capture_busy: false,
            epoch_before: 7,
            epoch_after: 7,
        }
    }
    async fn body(response: Response<Full<Bytes>>) -> Value {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[hyper::header::CONTENT_TYPE],
            "application/json; charset=utf-8"
        );
        assert!(
            response
                .headers()
                .get(hyper::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn original_ten_case_oracle_without_unproved_deployment_fields() {
        let oracle: Value =
            serde_json::from_str(include_str!("bootstrap_health_oracle.json")).unwrap();
        assert_eq!(
            oracle["source_sha"],
            "e105f9c6b2ba75279d1be38c4e26dbc12362c167"
        );
        let auth = PanelAuth::new(SECRET.into()).unwrap();
        let cases = oracle["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 10);
        for case in cases {
            let input = &case["input"];
            let profile = if input["reconfirm"] == true {
                ProfileObservation::Reconfirmation {
                    diagnostic: "synthetic-shell-reconfirmation",
                }
            } else {
                ProfileObservation::Fresh {
                    template_available: input["bootstrap"] == "template_available",
                }
            };
            let readiness = if input["reconfirm"] == true {
                ReadinessObservation::Reconfirmation
            } else {
                ReadinessObservation::PanelReady
            };
            let mut fence = fence();
            fence.transition_active = input["transition"] == true;
            fence.activation_locked = input["activation_lock"] == true;
            if input["change_epoch"] == true {
                fence.epoch_after += 1;
            }
            let response = health(
                &profile,
                readiness,
                fence,
                input["challenge"].as_str().unwrap(),
                &auth,
            )
            .unwrap();
            assert_eq!(body(response).await, case["health"], "{}", case["name"]);
            assert_eq!(
                body(setup_status(&profile, readiness).unwrap()).await,
                case["setup_status"],
                "{}",
                case["name"]
            );
        }
    }

    #[tokio::test]
    async fn pending_starting_capture_is_not_catalog_or_runtime_readiness() {
        let auth = PanelAuth::new(SECRET.into()).unwrap();
        let mut fence = fence();
        fence.health_capture_busy = true;
        let response = body(
            health(
                &ProfileObservation::Fresh {
                    template_available: true,
                },
                ReadinessObservation::Starting,
                fence,
                "current",
                &auth,
            )
            .unwrap(),
        )
        .await;
        assert_eq!(response["data"]["panel_ready"], false);
        assert_eq!(response["data"]["runtime_status"], "starting");
        assert_eq!(response["data"]["host_catalog_verified"], false);
        assert_eq!(response["data"]["runtime_ready"], false);
        for field in [
            "packvm_disabled",
            "desktop_packvm_disabled_response",
            "profile_id",
            "native_provider_prepare_instance",
            "saved_turn_store_id",
        ] {
            assert!(response["data"].get(field).is_none());
        }
    }

    #[test]
    fn active_and_inconsistent_observations_have_no_ready_response() {
        let auth = PanelAuth::new(SECRET.into()).unwrap();
        assert!(matches!(
            health(
                &ProfileObservation::ActiveRuntime,
                ReadinessObservation::PanelReady,
                fence(),
                "current",
                &auth
            ),
            Err(ProjectionBoundary::ActiveRuntimeHandoff)
        ));
        assert!(matches!(
            setup_status(
                &ProfileObservation::ActiveRuntime,
                ReadinessObservation::PanelReady
            ),
            Err(ProjectionBoundary::ActiveRuntimeHandoff)
        ));
        assert!(matches!(
            setup_status(
                &ProfileObservation::Fresh {
                    template_available: true
                },
                ReadinessObservation::Reconfirmation
            ),
            Err(ProjectionBoundary::UnsupportedObservation)
        ));
        assert!(matches!(
            setup_status(
                &ProfileObservation::Reconfirmation {
                    diagnostic: "original"
                },
                ReadinessObservation::PanelReady
            ),
            Err(ProjectionBoundary::UnsupportedObservation)
        ));
    }

    #[test]
    fn existing_signer_preserves_unicode_boundary_and_stale_challenge_semantics() {
        let auth = PanelAuth::new(SECRET.into()).unwrap();
        assert!(auth.desktop_challenge(&"é".repeat(256), false).is_some());
        assert!(auth.desktop_challenge(&"é".repeat(257), false).is_none());
        assert!(auth.desktop_challenge("\u{001c}current", false).is_none());
        assert!(auth.desktop_challenge("current\u{001f}", false).is_none());
        assert!(auth.desktop_challenge("", false).is_none());
        assert_ne!(
            auth.desktop_challenge("previous", false),
            auth.desktop_challenge("current", false)
        );
    }
}

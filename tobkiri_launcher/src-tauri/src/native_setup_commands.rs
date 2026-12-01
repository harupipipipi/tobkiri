use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{State, Url, WebviewWindow};

use crate::{kernel_manager::KernelManager, AppConfig};

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "native_setup_review_diagnostics.rs"]
mod review_diagnostics;

const CALLER_DENIED: &str = "Tobkiri Setup requires the main Setup window";

fn validate_setup_caller(label: &str, url: &Url, port: u16) -> Result<(), &'static str> {
    crate::validate_panel_session_caller_context(label, url, port).map_err(|_| CALLER_DENIED)?;
    if url.path() != "/panel/setup"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(CALLER_DENIED);
    }
    Ok(())
}

fn validate_window(window: &WebviewWindow, port: u16) -> Result<(), &'static str> {
    let url = window.url().map_err(|_| CALLER_DENIED)?;
    validate_setup_caller(window.label(), &url, port)
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NativeSetupRoute {
    Legacy,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Native,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Unavailable,
}

#[tauri::command]
pub(crate) async fn native_setup_route(
    window: WebviewWindow,
    config: State<'_, AppConfig>,
    kernel: State<'_, Arc<Mutex<KernelManager>>>,
) -> Result<NativeSetupRoute, &'static str> {
    validate_window(&window, config.kernel_port)?;
    setup_route(config.inner(), kernel.inner()).await
}

async fn setup_route(
    config: &AppConfig,
    kernel: &Arc<Mutex<KernelManager>>,
) -> Result<NativeSetupRoute, &'static str> {
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    {
        let config = config.clone();
        let kernel = Arc::clone(kernel);
        tauri::async_runtime::spawn_blocking(move || {
            let generation = {
                let mut manager = kernel.lock().map_err(|_| "Tobkiri Kernel is unavailable")?;
                if manager.requires_native_setup() {
                    return Ok(if manager.native_setup_launch().is_some() {
                        NativeSetupRoute::Native
                    } else {
                        NativeSetupRoute::Unavailable
                    });
                }
                manager.launch_generation()
            };
            if generation == 0
                && crate::kernel_manager::native_first_setup_enabled(&config)
                && !crate::defaultspack_authority::has_verified_active_profile(&config)
                    .map_err(|_| "Tobkiri Setup authority could not be verified")?
            {
                return Ok(NativeSetupRoute::Unavailable);
            }
            Ok(NativeSetupRoute::Legacy)
        })
        .await
        .map_err(|_| "Tobkiri Setup route could not be read")?
    }
    #[cfg(not(all(target_os = "macos", feature = "native-first-setup")))]
    {
        let _ = (config, kernel);
        Ok(NativeSetupRoute::Legacy)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum NativeSetupListing {
    Http,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Native {
        listing: String,
    },
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    RegisteredReview {
        listing: String,
    },
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    RegisteredRecovered {
        listing: String,
    },
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Rejected {
        message: &'static str,
    },
}

/// Read the original listing for a verified Setup launch or active runtime.
#[tauri::command]
pub(crate) async fn native_setup_listing(
    window: WebviewWindow,
    config: State<'_, AppConfig>,
    kernel: State<'_, Arc<Mutex<KernelManager>>>,
    active_only: Option<bool>,
    include_source_additions: Option<bool>,
) -> Result<NativeSetupListing, &'static str> {
    validate_window(&window, config.kernel_port)?;
    let active_only = active_only.unwrap_or(false);
    let include_source_additions = include_source_additions.unwrap_or(false);
    if active_only && include_source_additions {
        return Err("The Tobkiri Setup listing selector is invalid");
    }
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    {
        use crate::native_harness_bootstrap::{read_registered_setup_listing, read_setup_listing};
        use tauri::Manager;
        let app = window.app_handle();
        let listing = match (
            setup_route(config.inner(), kernel.inner()).await?,
            active_only || include_source_additions,
        ) {
            (NativeSetupRoute::Legacy, _) => {
                read_registered_setup_listing(
                    app,
                    config.inner(),
                    kernel.inner(),
                    active_only,
                    include_source_additions,
                )
                .await
            }
            (NativeSetupRoute::Native, false) => read_setup_listing(app).await,
            (_, true) => {
                return Ok(NativeSetupListing::Http);
            }
            (NativeSetupRoute::Unavailable, false) => {
                return Err("The desktop Setup route could not be verified");
            }
        }
        .map_err(|_| "The verified Tobkiri Setup listing is unavailable")?;
        validate_window(&window, config.kernel_port)?;
        Ok(listing)
    }
    #[cfg(not(all(target_os = "macos", feature = "native-first-setup")))]
    {
        let _ = kernel;
        Ok(NativeSetupListing::Http)
    }
}

/// Check the managed Kernel after Setup recovery, without replaying reconciliation.
#[tauri::command]
pub(crate) async fn native_setup_runtime_ready(
    window: WebviewWindow,
    config: State<'_, AppConfig>,
    kernel: State<'_, Arc<Mutex<KernelManager>>>,
) -> Result<bool, &'static str> {
    validate_window(&window, config.kernel_port)?;
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    {
        let port = config.kernel_port;
        let config = config.inner().clone();
        let kernel = Arc::clone(kernel.inner());
        let ready = tauri::async_runtime::spawn_blocking(move || {
            KernelManager::setup_runtime_already_reconciled(&kernel, &config)
        })
        .await
        .map_err(|_| "Tobkiri Setup readiness could not be read")?
        .map_err(|_| "Tobkiri Setup readiness could not be verified")?;
        validate_window(&window, port)?;
        Ok(ready)
    }
    #[cfg(not(all(target_os = "macos", feature = "native-first-setup")))]
    {
        let _ = kernel;
        Ok(false)
    }
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum NativeReviewReply {
    Unavailable,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Published,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    VerificationRequired,
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    Rejected {
        response: String,
    },
}

/// The panel requests a review. The isolated WebKit view accepts the approval.
#[tauri::command]
pub(crate) async fn start_native_setup_review(
    window: WebviewWindow,
    config: State<'_, AppConfig>,
    kernel: State<'_, Arc<Mutex<KernelManager>>>,
    registered_confirmation_digest: Option<String>,
) -> Result<NativeReviewReply, &'static str> {
    validate_window(&window, config.kernel_port)?;
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    {
        use crate::native_harness_bootstrap::{
            prepare_registered_setup_review, prepare_setup_review, SetupReviewCompletion,
            SetupReviewStartError,
        };
        use tauri::Manager;

        // This digest only selects the proposal. The isolated view still owns
        // the approval and the worker verifies the proposal again for publication.
        let review_started = std::time::Instant::now();
        let reviewed = if let Some(digest) = registered_confirmation_digest.as_deref() {
            let Some(hex) = digest.strip_prefix("sha256:") else {
                return Err("The registered Setup proposal digest is invalid");
            };
            if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("The registered Setup proposal digest is invalid");
            }
            prepare_registered_setup_review(
                window.app_handle(),
                config.inner(),
                kernel.inner(),
                digest,
            )
            .await
        } else {
            prepare_setup_review(window.app_handle()).await
        };
        if let Err(error) = &reviewed {
            review_diagnostics::record(error, review_started.elapsed());
        }
        return Ok(match reviewed {
            Ok(SetupReviewCompletion::Published) => NativeReviewReply::Published,
            Ok(SetupReviewCompletion::Rejected(response)) => {
                NativeReviewReply::Rejected { response }
            }
            // Registered paired review can have staged or settled Core before
            // returning, but has not dispatched original publication. Retry
            // the isolated review, which checks the exact recorded candidate.
            Err(SetupReviewStartError::Paired(_)) if registered_confirmation_digest.is_some() => {
                NativeReviewReply::Unavailable
            }
            Err(
                SetupReviewStartError::Paired(_)
                | SetupReviewStartError::Activation(_)
                | SetupReviewStartError::Restart(_),
            ) => NativeReviewReply::VerificationRequired,
            Err(_) => NativeReviewReply::Unavailable,
        });
    }
    #[cfg(not(all(target_os = "macos", feature = "native-first-setup")))]
    {
        let _ = (kernel, registered_confirmation_digest);
        Ok(NativeReviewReply::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_setup_ipc_requires_the_exact_main_loopback_setup_route() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/native-first-setup.json")).unwrap();
        assert_eq!(capability["local"], false);
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        assert_eq!(
            capability["permissions"],
            serde_json::json!([
                "allow-native-setup-route",
                "allow-native-setup-listing",
                "allow-native-setup-runtime-ready",
                "allow-start-native-setup-review",
            ])
        );
        // Tauri's custom-protocol IPC checks the Origin header, which carries
        // no route path. The live window checks below enforce the Setup path.
        assert_eq!(
            capability["remote"]["urls"],
            serde_json::json!(["http://127.0.0.1:*/*", "http://localhost:*/*"])
        );
        let setup = Url::parse("http://127.0.0.1:8765/panel/setup").unwrap();
        assert!(validate_setup_caller("main", &setup, 8765).is_ok());
        assert!(validate_setup_caller("secondary", &setup, 8765).is_err());
        assert!(validate_setup_caller("main", &setup, 8766).is_err());
        for denied in [
            "http://localhost:8765/panel",
            "http://localhost:8765/panel/setup/",
            "http://localhost:8765/panel/setup?x=1",
            "http://localhost:8765/panel/setup#x",
            "http://local@localhost:8765/panel/setup",
            "http://example.invalid:8765/panel/setup",
            "https://localhost:8765/panel/setup",
        ] {
            assert!(validate_setup_caller("main", &Url::parse(denied).unwrap(), 8765).is_err());
        }
    }
}

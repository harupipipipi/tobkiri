mod artifact_integrity;
mod ci_e2e_app_data;
mod config;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
mod native_provider_prepare_ipc;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
mod native_provider_prepare_service;
mod native_harness_host_inputs;
#[cfg(feature = "native-harness-bootstrap")]
mod native_harness_bootstrap;
#[cfg(feature = "native-harness-bootstrap")]
mod native_runtime_jobs;
#[cfg(feature = "native-harness-bootstrap")]
mod native_worker_failure;
mod debug_approval;
mod defaultspack_authority;
mod defaultspack_manager;
mod desktop_system_info;
mod development_packvm;
mod development_host_handover;
#[cfg(all(target_os = "macos", debug_assertions))]
mod development_owner_continuation;
#[cfg(all(target_os = "macos", debug_assertions))]
mod development_owner_os;
#[cfg(all(target_os = "macos", debug_assertions))]
mod development_owner_process;
mod development_owner_startup;
mod native_pack_onboarding_review;
mod native_pack_review;
mod native_setup_commands;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
mod native_core_approval;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
mod native_shell_process;
mod native_plan_review;
mod frontend_entry;
mod health_check;
mod host_audit;
mod browser_access;
mod browser_access_lifecycle;
mod host_broker;
mod project_directory_picker;
mod project_directory_requests;
mod host_broker_types;
mod host_contract;
mod host_contract_contributions;
#[cfg(all(feature = "native-source-inspection", unix))]
mod native_declared_artifacts;
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[path = "../registry_pack_receipt.rs"]
mod registry_pack_receipt;
mod kernel_manager;
#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
mod packvm_acceptance;
#[cfg(any(test, all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact))))]
mod packvm_acceptance_path;
mod packvm_bundle;
mod preparation_budget;
mod presentation;
mod process_utils;
mod python_env;
mod runtime_resource_integrity;
mod runtime_resource_paths;
mod sealed_python;
#[allow(dead_code)]
mod sealed_python_protocol;
mod shell_handoff;
mod shell_runtime;
mod shutdown_budget;
mod task_pet_window;
mod tray;
mod updater;

use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, io};

use anyhow::{anyhow, bail, Context, Result as AnyResult};
use hmac::{Hmac, Mac};
use log::{error, info, warn};
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tauri::{AppHandle, Emitter, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use config::AppConfig;
#[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
use native_setup_review::owner::SetupReviewWindowState;
use debug_approval::{DebugApprovalManager, DebugApprovalStatus};
use defaultspack_manager::DefaultspackManager;
use host_broker::HostBrokerRuntime;
#[cfg(any(debug_assertions, test))]
use host_broker::DEFAULT_PORT as DEFAULT_HOST_BROKER_PORT;
use kernel_manager::KernelManager;

mod dock_registration;

/// Wrapper around a shared progress string, managed as Tauri State.
pub struct SetupProgress(pub Arc<Mutex<String>>);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownOutcome {
    Pending,
    Closed,
    Forced,
}
pub struct ShutdownState(
    pub Arc<AtomicBool>,
    pub Arc<(Mutex<ShutdownOutcome>, Condvar)>,
);
pub struct AllowedNavigationPorts(pub Arc<Mutex<Vec<u16>>>);

const PRIMARY_WINDOW_LABELS: [&str; 2] = ["panel", "main"];
/// A cold, verified Defaults Profile can take longer than one minute to
/// materialize its Host catalog, especially on Windows development builds.
const KERNEL_HEALTH_STARTUP_TIMEOUT_SECS: u64 = 180;
const DEFAULTSPACK_RESERVED_PORT: u16 = 8766;
const DEFAULTSPACK_MAIN_WINDOW_LABEL: &str = "defaultspack-main";
const AUTHORITY_APPROVAL_WINDOW_LABEL: &str = "authority-approval";
const AUTHORITY_APPROVAL_ARGUMENT: &str = "--tobkiri-open-authority-approval";
const AUTHORITY_APPROVAL_WINDOW_TITLE: &str = "Tobkiriの許可";
/// The dedicated approval window must run on an isolated, non-persistent
/// webview data store so its presenter-scoped `rumi_approval_session`
/// cookie can neither read nor overwrite the main window's
/// `rumi_panel_session` jar. `WebviewWindowBuilder::incognito` maps to
/// `WKWebsiteDataStore.nonPersistentDataStore` on macOS, a WebKitGTK
/// ephemeral `WebContext` on Linux, and a WebView2 InPrivate profile on
/// Windows. This must stay enabled for the approval surface.
const AUTHORITY_APPROVAL_WINDOW_ISOLATED_DATA_STORE: bool = true;
const AMBIENT_TRIGGER_WINDOW_LABEL: &str = "ambient-trigger";
const AMBIENT_TRIGGER_WINDOW_TITLE: &str = "合図待ち";
const AMBIENT_AUTHORITY_REQUEST_ID: &str = "rumi_ambient_trigger_pack";
const FINGER_RECORDING_WINDOW_LABEL: &str = "finger-recording";
const FINGER_RECORDING_WINDOW_TITLE: &str = "指で録音";
const DEFAULTS_CONSOLE_WINDOW_LABEL: &str = "defaults-console";
const DEFAULTS_CONSOLE_WINDOW_TITLE: &str = "詳細ログ";
const HOST_PERMISSIONS_WINDOW_LABEL: &str = "host-permissions";
const HOST_PERMISSIONS_WINDOW_TITLE: &str = "Tobkiri Launcher Host Permissions";
const AUTHORITY_UI_OPERATOR_TTL_SECONDS: u64 = 180;
/// Bounded wait for approval-window work dispatched to the Tauri main thread.
/// The main thread can be occupied inside WebKit IPC (for example
/// `AuxiliaryProcessProxy::connect` during WKWebView creation), so no caller
/// may wait on it without a deadline.
const MAIN_THREAD_UI_WORK_TIMEOUT: Duration = Duration::from_secs(15);
const PANEL_SESSION_CALLER_DENIED: &str =
    "panel session renewal is unavailable from this Launcher window";
#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
const PACKVM_ACCEPTANCE_ENABLE_ENV: &str = "TOBKIRI_PACKVM_ACCEPTANCE_ENABLE";
#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
const PACKVM_ACCEPTANCE_DIGEST_ENV: &str = "TOBKIRI_PACKVM_ACCEPTANCE_PACK_DIGEST";
const AUXILIARY_PRESENTATION_CALLER_DENIED: &str =
    "presentation launch is unavailable from this Launcher window";
#[cfg(any(debug_assertions, test))]
const DEBUG_INSTANCE_ID_ENV: &str = "RUMI_VIEWER_DEBUG_INSTANCE_ID";
#[cfg(any(debug_assertions, test))]
const DEBUG_USER_DATA_ROOT_ENV: &str = "RUMI_VIEWER_DEBUG_USER_DATA_ROOT";
#[cfg(any(debug_assertions, test))]
const HOST_BROKER_CONNECTION_ENV: &str = "RUMI_VIEWER_HOST_BROKER_CONNECTION";
#[cfg(any(debug_assertions, test))]
const HOST_BROKER_PORT_ENV: &str = "RUMI_VIEWER_BROKER_PORT";
#[cfg(any(debug_assertions, test))]
const HOST_BROKER_INSTANCE_NONCE_ENV: &str = "RUMI_VIEWER_BROKER_INSTANCE_NONCE";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_ISOLATION_ENV: &str = "RUMI_DEFAULTSPACK_DEBUG_ISOLATION";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_RUN_ID_ENV: &str = "RUMI_DEFAULTSPACK_RUN_ID";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_LAUNCH_NONCE_ENV: &str = "RUMI_DEFAULTSPACK_LAUNCH_NONCE";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_STATE_ROOT_ENV: &str = "RUMI_DEFAULTSPACK_DEBUG_STATE_ROOT";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_HTTP_PORT_ENV: &str = "RUMI_DEFAULTSPACK_DEBUG_HTTP_PORT";
#[cfg(any(debug_assertions, test))]
const DEFAULTSPACK_DEBUG_KERNEL_PORT_ENV: &str = "RUMI_DEFAULTSPACK_DEBUG_KERNEL_PORT";
#[cfg(any(debug_assertions, test))]
const DEBUG_CACHE_ENVIRONMENTS: [(&str, &str); 6] = [
    ("PYTHONPYCACHEPREFIX", "python_bytecode"),
    ("PYTHONUSERBASE", "python_user_base"),
    ("PIP_CACHE_DIR", "pip_cache"),
    ("XDG_CACHE_HOME", "xdg_cache"),
    ("UV_CACHE_DIR", "uv_cache"),
    ("CARGO_TARGET_DIR", "cargo_target"),
];

/// Debug-only, non-authorizing identity for an isolated Viewer run.
///
/// This is deliberately not a credential. It only allows a debug build to skip
/// Tauri's process-global single-instance plugin after every other isolation
/// precondition has been checked. Release builds always return `None`.
#[cfg(any(debug_assertions, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct DebugParallelInstancePolicy {
    supervisor_root: PathBuf,
    user_data_root: PathBuf,
    defaultspack_state_root: PathBuf,
    broker_port: u16,
    defaultspack_http_port: u16,
    kernel_port: u16,
}

#[cfg(any(debug_assertions, test))]
fn create_secure_debug_subdirectory(
    supervisor_root: &std::path::Path,
    name: &str,
) -> AnyResult<PathBuf> {
    let path = supervisor_root.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            if !secure_debug_directory(&path, Some(name))
                || !debug_directories_have_same_owner(&[supervisor_root, &path])
            {
                bail!("debug cache directory failed native ownership checks");
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;

                builder.mode(0o700);
            }
            builder
                .create(&path)
                .context("failed to create isolated debug cache directory")?;
            if !secure_debug_directory(&path, Some(name))
                || !debug_directories_have_same_owner(&[supervisor_root, &path])
            {
                bail!("created debug cache directory failed native ownership checks");
            }
        }
        Err(error) => return Err(error).context("failed to inspect debug cache directory"),
    }
    Ok(path)
}

#[cfg(any(debug_assertions, test))]
fn prepare_debug_cache_environment(
    policy: &DebugParallelInstancePolicy,
) -> AnyResult<Vec<(&'static str, PathBuf)>> {
    DEBUG_CACHE_ENVIRONMENTS
        .iter()
        .map(|(key, name)| {
            create_secure_debug_subdirectory(&policy.supervisor_root, name).map(|path| (*key, path))
        })
        .collect()
}

type HmacSha256 = Hmac<Sha256>;

fn bundled_resource_dir_fallback() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let resources = executable.parent()?.parent()?.join("Resources");
    resources.is_dir().then_some(resources)
}

#[derive(Debug, Deserialize)]
struct PanelBootstrapPayload {
    code: String,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    success: bool,
    data: Option<T>,
    error: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct NativePackAdmission {
    pack_id: String,
    artifact_digest: String,
    publisher_id: String,
    catalog_refreshed: bool,
}

#[derive(Debug, Deserialize, Serialize)]
struct NativePackAdmissionStatus {
    ready: bool,
    onboarding_supported: bool,
}

#[derive(Debug, Deserialize)]
struct TauriConfigEnv {
    build: Option<TauriBuildConfigEnv>,
}

#[derive(Debug, Deserialize)]
struct TauriBuildConfigEnv {
    #[serde(rename = "devUrl")]
    dev_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct WindowRuntimeSnapshot {
    label: String,
    visible: bool,
    minimized: bool,
    focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BackgroundControlStatus {
    enabled: bool,
    app_visible: bool,
    foreground_window: Option<String>,
    kernel_running: bool,
    shutdown_requested: bool,
    windows: Vec<WindowRuntimeSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AuthorityUiOperator {
    version: u8,
    kind: String,
    origin: String,
    window_label: String,
    request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_snapshot_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    typed_confirmation_digest: Option<String>,
    issued_at: u64,
    expires_at: u64,
    nonce: String,
    signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AuthorityApprovalContext {
    request_id: String,
    ui_operator: AuthorityUiOperator,
}

/// Returns the current setup progress message.
#[tauri::command]
fn get_setup_progress(state: tauri::State<'_, SetupProgress>) -> String {
    match state.0.lock() {
        Ok(progress) => progress.clone(),
        Err(error) => {
            error!("Setup progress lock poisoned: {error}");
            "Setup status unavailable".to_string()
        }
    }
}

#[tauri::command]
fn debug_approval_status(
    state: tauri::State<'_, Arc<DebugApprovalManager>>,
) -> DebugApprovalStatus {
    state.status()
}

fn validate_launcher_main_window(
    window: &tauri::WebviewWindow,
    operation: &str,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err(format!(
            "{operation} is only available from the Launcher main window"
        ));
    }
    let url = window
        .url()
        .map_err(|error| format!("failed to inspect Launcher URL: {error}"))?;
    let local_launcher = matches!(url.scheme(), "tauri" | "http" | "https")
        && matches!(
            url.host_str().unwrap_or(""),
            "localhost" | "127.0.0.1" | "tauri.localhost"
        );
    if !local_launcher || url.path() == "/approval" {
        return Err(format!(
            "{operation} is unavailable from this Launcher route"
        ));
    }
    Ok(())
}

fn validate_debug_approval_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    validate_launcher_main_window(window, "debug approval")
}

#[tauri::command]
async fn arm_debug_approval(
    duration: String,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<DebugApprovalManager>>,
) -> Result<DebugApprovalStatus, String> {
    validate_debug_approval_window(&window)?;
    let pending = state.status();
    if matches!(pending.state.as_str(), "armed" | "active") {
        return state.arm(&duration);
    }
    if pending.state != "pending" {
        return Err("start a CLI debug session request before enabling".into());
    }
    let duration_label = match duration.as_str() {
        "1h" => "1時間",
        "1d" => "1日",
        "1w" => "1週間",
        "1mo" => "1か月",
        "permanent" => "無期限（手動OFF・Launcher終了・guardian終了まで）",
        _ => return Err("invalid debug approval duration".into()),
    };
    let message = format!(
        "この1つのCLIデバッグセッションだけに個別承認を委任します。\n\n利用期間: {}\nWorkspace: {}\nPack / Profile: {} / {}\nRun: {}\nGuardian: Launcher-owned Tobkiri Harness child（検証済み）\n\n承認後も各操作は個別のdigestに束縛されます。",
        duration_label,
        pending.workspace.as_deref().unwrap_or("unknown"),
        pending.pack_id.as_deref().unwrap_or("unknown"),
        pending.profile_id.as_deref().unwrap_or("unknown"),
        pending.run_id.as_deref().unwrap_or("unknown"),
    );
    let confirmed = window
        .dialog()
        .message(message)
        .title("Developer Debug Approvalを有効にしますか？")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            format!("{duration_label}だけ有効化"),
            "キャンセル".into(),
        ))
        .blocking_show();
    if !confirmed {
        return Err("native confirmation was cancelled".into());
    }
    state.arm(&duration)
}

#[tauri::command]
fn revoke_debug_approval(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<DebugApprovalManager>>,
) -> Result<DebugApprovalStatus, String> {
    validate_debug_approval_window(&window)?;
    state.revoke("user_revoked")
}

/// Restart the Kernel process.
#[tauri::command]
fn restart_kernel(state: tauri::State<'_, Arc<Mutex<KernelManager>>>) -> Result<String, String> {
    let mut km = state.lock().map_err(|e| format!("lock error: {e}"))?;
    km.restart().map_err(|e| format!("restart error: {e}"))?;
    Ok("Kernel restarted".into())
}

#[tauri::command]
async fn reauthorize_panel_session(
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
    km: tauri::State<'_, Arc<Mutex<KernelManager>>>,
) -> Result<String, String> {
    validate_panel_session_caller(&window, config.inner())?;
    let config = config.inner().clone();
    let km = Arc::clone(km.inner());
    tauri::async_runtime::spawn_blocking(move || request_fresh_panel_session_code(&config, &km))
        .await
        .map_err(|error| format!("panel reauthorization task failed: {error}"))?
        .map_err(|error| format!("panel reauthorization failed: {error}"))
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("only http(s) URLs can be opened externally".into());
    }

    open::that_detached(url).map_err(|error| format!("failed to open external url: {error}"))
}

#[tauri::command]
async fn check_launcher_update(
    window: tauri::WebviewWindow,
) -> Result<updater::LauncherUpdateStatus, String> {
    validate_launcher_main_window(&window, "Launcher update check")?;
    tauri::async_runtime::spawn_blocking(updater::check_for_update_status)
        .await
        .map_err(|error| format!("Launcher update check task failed: {error}"))?
        .map_err(|error| format!("Launcher update check failed: {error:#}"))
}

#[tauri::command]
async fn open_launcher_update_release(window: tauri::WebviewWindow) -> Result<(), String> {
    validate_launcher_main_window(&window, "Launcher update release")?;
    tauri::async_runtime::spawn_blocking(|| {
        let info = updater::check_for_update()?
            .ok_or_else(|| anyhow!("Tobkiri Launcher is already up to date"))?;
        updater::open_release_page(&info)
    })
    .await
    .map_err(|error| format!("Launcher update release task failed: {error}"))?
    .map_err(|error| format!("Launcher update release failed: {error:#}"))
}

/// The renderer can request a picker but cannot provide a Pack path or trust
/// document.  Only the native Launcher sends the selected directory to the
/// local Host installation port using the private desktop bootstrap secret.
#[tauri::command]
async fn signed_pack_admission_status(
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
) -> Result<NativePackAdmissionStatus, String> {
    validate_launcher_main_window(&window, "signed Pack trust status")?;
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let bootstrap_secret = load_or_create_panel_bootstrap_secret(&config)
            .map_err(|_| "Launcher Pack trust authentication is unavailable".to_string())?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Launcher Pack trust client is unavailable".to_string())?;
        let url = format!(
            "http://127.0.0.1:{}/api/internal/native-pack/status",
            config.kernel_port
        );
        let response = client
            .get(url)
            .header("X-Rumi-Desktop-Bootstrap", bootstrap_secret)
            .send()
            .map_err(|_| "Local Host Pack trust status is unavailable".to_string())?;
        let status = response.status();
        let envelope: ApiEnvelope<NativePackAdmissionStatus> = response
            .json()
            .map_err(|_| "Local Host Pack trust status returned an invalid response".to_string())?;
        if !status.is_success() || !envelope.success {
            return Err("Local Host Pack trust status was denied".to_string());
        }
        envelope
            .data
            .ok_or_else(|| "Local Host Pack trust status returned no result".to_string())
    })
    .await
    .map_err(|_| "Launcher Pack trust status task failed".to_string())?
}

#[tauri::command]
async fn admit_signed_pack_from_folder(
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
) -> Result<Option<NativePackAdmission>, String> {
    validate_launcher_main_window(&window, "signed Pack admission")?;
    let app = window.app_handle().clone();
    let selected =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
            .await
            .map_err(|_| "Pack folder picker failed".to_string())?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let source_root = selected
        .into_path()
        .map_err(|_| "Pack folder picker returned an invalid path".to_string())?;
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let bootstrap_secret = load_or_create_panel_bootstrap_secret(&config)
            .map_err(|_| "Launcher Pack admission authentication is unavailable".to_string())?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Launcher Pack admission client is unavailable".to_string())?;
        let url = format!(
            "http://127.0.0.1:{}/api/internal/native-pack/admit",
            config.kernel_port
        );
        let response = client
            .post(url)
            .header("X-Rumi-Desktop-Bootstrap", bootstrap_secret)
            .json(&serde_json::json!({"source_root": source_root}))
            .send()
            .map_err(|_| "Local Host Pack admission is unavailable".to_string())?;
        let status = response.status();
        let envelope: ApiEnvelope<NativePackAdmission> = response
            .json()
            .map_err(|_| "Local Host Pack admission returned an invalid response".to_string())?;
        if !status.is_success() || !envelope.success {
            return Err(envelope
                .error
                .unwrap_or_else(|| "Signed Pack admission was denied".to_string()));
        }
        envelope
            .data
            .map(Some)
            .ok_or_else(|| "Local Host Pack admission returned no Pack identity".to_string())
    })
    .await
    .map_err(|_| "Launcher Pack admission task failed".to_string())?
}

/// Two native pickers and a native confirmation bind the separately selected
/// publisher key to the exact signed artifact verified by the Host.
#[tauri::command]
async fn onboard_signed_pack_from_folder(
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
) -> Result<Option<NativePackAdmission>, String> {
    validate_launcher_main_window(&window, "signed Pack onboarding")?;
    let app = window.app_handle().clone();
    let folder =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
            .await
            .map_err(|_| "Pack folder picker failed".to_string())?;
    let Some(folder) = folder else {
        return Ok(None);
    };
    let source_root = folder
        .into_path()
        .map_err(|_| "Pack folder picker returned an invalid path".to_string())?;
    let app = window.app_handle().clone();
    let key_file = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("Ed25519 public key", &["pem"])
            .blocking_pick_file()
    })
    .await
    .map_err(|_| "Publisher public key picker failed".to_string())?;
    let Some(key_file) = key_file else {
        return Ok(None);
    };
    let public_key_path = key_file
        .into_path()
        .map_err(|_| "Public key picker returned an invalid path".to_string())?;
    let config = config.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let secret = load_or_create_panel_bootstrap_secret(&config)
            .map_err(|_| "Launcher Pack onboarding authentication is unavailable".to_string())?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(180))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Launcher Pack onboarding client is unavailable".to_string())?;
        let base = format!("http://127.0.0.1:{}/api/internal/native-pack", config.kernel_port);
        let preview_response = client.post(format!("{base}/preview"))
            .header("X-Rumi-Desktop-Bootstrap", &secret)
            .json(&serde_json::json!({
                "source_root": source_root,
                "public_key_path": public_key_path,
            }))
            .send()
            .map_err(|_| "Local Host signed Pack preview is unavailable".to_string())?;
        let preview_status = preview_response.status();
        let preview_envelope: ApiEnvelope<native_pack_onboarding_review::NativePackOnboardingPreview> = preview_response.json()
            .map_err(|_| "Local Host signed Pack preview is invalid".to_string())?;
        if !preview_status.is_success() || !preview_envelope.success {
            return Err(preview_envelope.error.unwrap_or_else(|| "Signed Pack preview was denied".into()));
        }
        let preview = preview_envelope.data
            .ok_or_else(|| "Signed Pack preview returned no result".to_string())?;
        let review_message = native_pack_onboarding_review::review_message(
            &preview, native_pack_onboarding_review::unix_time_ms()?,
        )?;
        let review_window = window.clone();
        let dialog = run_ui_work_on_main_thread(
            window.app_handle(),
            "signed Pack review preparation",
            move || native_pack_review::prepare(&review_window, review_message),
        )?;
        // Wait on this worker, never on the UI thread that presents the sheet.
        let confirmed = dialog.blocking_show();
        if !confirmed { return Ok(None) }
        let commit_payload = native_pack_onboarding_review::commit_payload(
            &preview, &source_root, &public_key_path,
            native_pack_onboarding_review::unix_time_ms()?,
        )?;
        let response = client.post(format!("{base}/commit"))
            .header("X-Rumi-Desktop-Bootstrap", &secret)
            .json(&commit_payload)
            .send()
            .map_err(|_| "Local Host signed Pack commit is unavailable".to_string())?;
        let status = response.status();
        let envelope: ApiEnvelope<NativePackAdmission> = response.json()
            .map_err(|_| "Local Host signed Pack commit returned an invalid response".to_string())?;
        if !status.is_success() || !envelope.success {
            return Err(envelope.error.unwrap_or_else(|| "Signed Pack onboarding was denied".into()));
        }
        envelope.data.map(Some)
            .ok_or_else(|| "Signed Pack onboarding returned no Pack identity".to_string())
    })
    .await
    .map_err(|_| "Launcher Pack onboarding task failed".to_string())?
}

#[tauri::command]
fn close_current_window(window: tauri::WebviewWindow) -> Result<(), String> {
    if should_send_to_background_on_close(window.label()) {
        return Err("primary windows are sent to the background instead of closed".into());
    }
    window
        .close()
        .map_err(|error| format!("failed to close current window: {error}"))
}

fn valid_authority_request_id(request_id: &str) -> bool {
    let trimmed = request_id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 160
        && trimmed
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
}

fn defaultspack_http_port_for_urls(isolated_port: Option<u16>) -> u16 {
    isolated_port.unwrap_or(DEFAULTSPACK_RESERVED_PORT)
}

fn active_defaultspack_http_port() -> u16 {
    defaultspack_http_port_for_urls(
        debug_defaultspack_ports_from_env().map(|(http_port, _)| http_port),
    )
}

fn authority_approval_url(request_id: &str) -> Result<Url, String> {
    if !valid_authority_request_id(request_id) {
        return Err("invalid authority request id".into());
    }
    Url::parse_with_params(
        &format!(
            "http://127.0.0.1:{}/approval",
            active_defaultspack_http_port()
        ),
        &[("request_id", request_id.trim())],
    )
    .map_err(|error| format!("failed to build approval window URL: {error}"))
}

fn authority_approval_request_from_args(args: &[String]) -> Option<String> {
    let mut matches = args
        .windows(2)
        .filter(|pair| pair[0] == AUTHORITY_APPROVAL_ARGUMENT)
        .map(|pair| pair[1].trim());
    let request_id = matches.next()?;
    if matches.next().is_some() || !valid_authority_request_id(request_id) {
        return None;
    }
    Some(request_id.to_string())
}

fn handle_duplicate_launcher_args(app: &AppHandle, args: Vec<String>) {
    handle_duplicate_launcher_args_with(
        &args,
        |request_id| {
            // The single-instance listener starts while plugins initialize and
            // can fire before `setup` manages `AppConfig`; `state()` would
            // panic on such an early duplicate launch.
            let Some(config) = app.try_state::<AppConfig>() else {
                return Err(
                    "approval window is unavailable before Launcher startup completes".to_string(),
                );
            };
            open_authority_approval_window_for_app(app, config.inner(), request_id)
        },
        || show_primary_window(app),
    );
}

fn handle_duplicate_launcher_args_with(
    args: &[String],
    open_authority_approval: impl FnOnce(&str) -> Result<(), String>,
    show_primary: impl FnOnce() -> Result<(), String>,
) {
    if let Some(request_id) = authority_approval_request_from_args(args) {
        if let Err(error) = open_authority_approval(&request_id) {
            error!("Failed to open requested authority approval window: {error}");
        }
        return;
    }
    if let Err(error) = show_primary() {
        error!("Failed to focus existing Tobkiri window after duplicate launch: {error}");
    }
}

fn ambient_trigger_url() -> Result<Url, String> {
    Url::parse(&format!(
        "http://127.0.0.1:{}/ambient",
        active_defaultspack_http_port()
    ))
    .map_err(|error| format!("failed to build ambient trigger window URL: {error}"))
}

fn finger_recording_url() -> Result<Url, String> {
    Url::parse(&format!(
        "http://127.0.0.1:{}/finger-recording",
        active_defaultspack_http_port()
    ))
    .map_err(|error| format!("failed to build finger recording window URL: {error}"))
}

fn defaults_console_url() -> Result<Url, String> {
    Url::parse(&format!(
        "http://127.0.0.1:{}/console",
        active_defaultspack_http_port()
    ))
    .map_err(|error| format!("failed to build the Tobkiri Harness console window URL: {error}"))
}

fn host_permissions_url() -> Result<Url, String> {
    Url::parse(&format!(
        "http://127.0.0.1:{}/host-permissions",
        active_defaultspack_http_port()
    ))
    .map_err(|error| format!("failed to build host permissions window URL: {error}"))
}

fn authenticated_defaultspack_window_url(
    config: &AppConfig,
    url: Result<Url, String>,
) -> Result<Url, String> {
    let url = url?;
    dock_registration::add_defaultspack_local_auth(config, url).map_err(|error| {
        format!("failed to authenticate the Tobkiri Harness window URL: {error:#}")
    })
}

fn authority_approval_bootstrap_window_url(
    config: &AppConfig,
    request_id: &str,
) -> Result<Url, String> {
    let url = authority_approval_url(request_id)?;
    // `/approval` is an `auth_bootstrap` mount: its page is only served once a
    // verified session cookie exists, which the one-time `?code=` exchange
    // mints under the approval surface's own `rumi_approval_session` name.
    // A `rumi_local_auth` fragment never reaches the server on the initial
    // navigation, so it cannot open this surface.
    let bootstrap_secret = load_or_create_panel_bootstrap_secret(config)
        .map_err(|error| format!("failed to load panel bootstrap secret: {error:#}"))?;
    let code = request_panel_presenter_code_with_retry(
        active_defaultspack_http_port(),
        &bootstrap_secret,
        request_id,
    )
    .map_err(|error| format!("failed to issue authority approval bootstrap code: {error:#}"))?;
    dock_registration::add_defaultspack_bootstrap_code(url, &code)
        .map_err(|error| format!("failed to attach authority approval bootstrap code: {error:#}"))
}

/// Sends `work` to the main thread through `schedule` and waits for its result
/// with a bounded timeout. `WebviewWindowBuilder::build()`/focus and the wry
/// window getters abort the process or deadlock when they run off the main
/// thread, and an unbounded wait would hang the calling worker forever while
/// the main thread is stuck in WebKit IPC. The `schedule` seam keeps the
/// dispatch contract testable without an `AppHandle`.
fn dispatch_ui_work_on_main_thread<T: Send + 'static>(
    description: &str,
    timeout: Duration,
    schedule: impl FnOnce(Box<dyn FnOnce() + Send>) -> Result<(), String>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    schedule(Box::new(move || {
        let _ = result_tx.send(work());
    }))
    .map_err(|error| format!("failed to schedule {description}: {error}"))?;
    result_rx
        .recv_timeout(timeout)
        .map_err(|error| format!("{description} did not respond: {error}"))?
}

/// Runs `work` on the Tauri main thread and returns its result, failing
/// instead of blocking forever when the main thread does not answer within
/// [`MAIN_THREAD_UI_WORK_TIMEOUT`]. The wry runtime executes the scheduled
/// closure inline when this is already running on the main thread, so the
/// dispatch is also correct for main-thread callers.
fn run_ui_work_on_main_thread<T: Send + 'static>(
    app: &AppHandle,
    description: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    dispatch_ui_work_on_main_thread(
        description,
        MAIN_THREAD_UI_WORK_TIMEOUT,
        |task| {
            app.run_on_main_thread(task)
                .map_err(|error| error.to_string())
        },
        work,
    )
}

/// Schedules the approval window create/navigate/focus on the Tauri main
/// thread. `WebviewWindowBuilder::build()` aborts inside wry/WebKit when it is
/// invoked on a tokio worker, so every caller routes through this shared
/// bounded dispatch — the same one the host broker approval path uses.
pub(crate) fn open_authority_approval_window_on_main_thread(
    app: &AppHandle,
    approval_url: Url,
) -> Result<(), String> {
    let app_for_thread = app.clone();
    run_ui_work_on_main_thread(app, "approval window open", move || {
        open_authority_approval_window_at_url(&app_for_thread, approval_url)
    })
}

/// Activate the application before the approval window is ordered front.
///
/// `NSWindow.orderFront`/`makeKeyAndOrderFront:` — reached through
/// `WebviewWindowBuilder::build()` with `focused(true)` and through
/// `Window::show()`/`set_focus()` — logs "ordered front from a non-active
/// application" and can leave the approval window behind the caller while
/// the app is inactive. tao's own `set_focus` activates only after ordering
/// the window front, so the approval path must activate first.
fn activate_app_for_authority_approval() {
    #[cfg(target_os = "macos")]
    match objc2::MainThreadMarker::new() {
        Some(marker) => {
            // `NSApplication.activate` requires macOS 14 while the launcher
            // supports macOS 11, so use the long-standing AppKit entry point
            // that tao's `set_focus` path relies on.
            #[allow(deprecated)]
            objc2_app_kit::NSApplication::sharedApplication(marker).activateIgnoringOtherApps(true);
        }
        None => warn!("authority approval window activation requires the main thread"),
    }
}

fn focus_authority_approval_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    // The Shell is a separate macOS app. Re-activate the Launcher after a
    // newly built window exists, immediately before making that window key.
    activate_app_for_authority_approval();
    window
        .unminimize()
        .map_err(|error| format!("failed to unminimize approval window: {error}"))?;
    window
        .show()
        .map_err(|error| format!("failed to show approval window: {error}"))?;
    window
        .set_always_on_top(!cfg!(target_os = "macos"))
        .map_err(|error| format!("failed to bring approval window forward: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("failed to focus approval window: {error}"))
}

fn open_authority_approval_window_for_app(
    app: &AppHandle,
    config: &AppConfig,
    request_id: &str,
) -> Result<(), String> {
    let request_id = request_id.trim().to_string();
    // The bootstrap `?code=` exchange is a blocking HTTP call with retries;
    // keep it on the calling thread and hand only the window
    // create/navigate/focus work to the main thread.
    let approval_url = authority_approval_bootstrap_window_url(config, &request_id)?;
    open_authority_approval_window_on_main_thread(app, approval_url)
}

// Window create/navigate/focus only. The caller computes the bootstrap URL
// first so the blocking `?code=` exchange request stays off the UI thread.
pub(crate) fn open_authority_approval_window_at_url(
    app: &AppHandle,
    approval_url: Url,
) -> Result<(), String> {
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    if app
        .try_state::<native_core_approval::NativeCoreApprovals>()
        .and_then(|state| state.permits_navigation(AUTHORITY_APPROVAL_WINDOW_LABEL, &approval_url))
        == Some(false)
    {
        return Err("The dedicated approval window is handling another request".into());
    }
    // The window build with `focused(true)` and every order-front below must
    // follow application activation, never precede it.
    activate_app_for_authority_approval();
    if let Some(window) = app.get_webview_window(AUTHORITY_APPROVAL_WINDOW_LABEL) {
        window
            .navigate(approval_url)
            .map_err(|error| format!("failed to navigate approval window: {error}"))?;
        return focus_authority_approval_window(&window);
    }

    let window = tauri::WebviewWindowBuilder::new(
        app,
        AUTHORITY_APPROVAL_WINDOW_LABEL,
        tauri::WebviewUrl::External(approval_url),
    )
    .title(AUTHORITY_APPROVAL_WINDOW_TITLE)
    .inner_size(520.0, 620.0)
    .min_inner_size(480.0, 560.0)
    .resizable(true)
    .focused(true)
    .visible(true)
    // On macOS a floating approval window can remain visible without becoming
    // the key window, which makes the required focus check reject its click.
    .always_on_top(!cfg!(target_os = "macos"))
    // The approval window must run on an isolated, non-persistent webview
    // data store: its confined `rumi_approval_session` cookie can then
    // neither read nor overwrite the main window's `rumi_panel_session`
    // jar, and the presenter session never touches disk. Incognito maps to
    // `WKWebsiteDataStore.nonPersistentDataStore` on macOS, a WebKitGTK
    // ephemeral `WebContext` on Linux, and a WebView2 InPrivate profile on
    // Windows.
    .incognito(AUTHORITY_APPROVAL_WINDOW_ISOLATED_DATA_STORE)
    .build()
    .map_err(|error| format!("failed to open approval window: {error}"))?;
    focus_authority_approval_window(&window)
}

fn validate_authority_approval_open_caller(
    window_label: &str,
    focused: bool,
    current_url: &Url,
    expected_port: u16,
    active_profile_id: Option<&str>,
    active_application_routes: Option<&[crate::frontend_entry::VerifiedFrontendRoute]>,
) -> Result<(), String> {
    if !focused {
        return Err("opening an approval window requires the focused caller window".into());
    }
    if current_url.scheme() != "http"
        || !current_url.username().is_empty()
        || current_url.password().is_some()
        || current_url.host_str() != Some("127.0.0.1")
        || current_url.port_or_known_default() != Some(expected_port)
    {
        return Err("approval window is unavailable from this caller origin".into());
    }
    let path_allowed = match window_label {
        DEFAULTSPACK_MAIN_WINDOW_LABEL => {
            let active_profile_id = active_profile_id
                .ok_or_else(|| "approval window requires an active Profile".to_string())?;
            let active_application_routes = active_application_routes.ok_or_else(|| {
                "approval window requires active Application frontend routes".to_string()
            })?;
            let encoded_profile =
                crate::health_check::encode_profile_path_segment(active_profile_id)
                    .map_err(|_| "approval window requires a valid active Profile".to_string())?;
            let profile_prefix = format!("/p/{encoded_profile}");
            let application_route = current_url.path().strip_prefix(&profile_prefix);
            authority_application_query_is_safe(current_url)
                && current_url.fragment().is_none()
                && application_route.is_some_and(|route| {
                    active_application_routes
                        .iter()
                        .any(|declaration| declaration.matches(route))
                })
        }
        AMBIENT_TRIGGER_WINDOW_LABEL => current_url.path() == "/ambient",
        FINGER_RECORDING_WINDOW_LABEL => current_url.path() == "/finger-recording",
        _ => false,
    };
    if !path_allowed {
        return Err("approval window is unavailable from this caller route".into());
    }
    Ok(())
}

fn authority_application_query_is_safe(current_url: &Url) -> bool {
    let mut chat_seen = false;
    let mut pending_seen = false;
    current_url
        .query_pairs()
        .all(|(key, value)| match key.as_ref() {
            "chat" if !chat_seen => {
                chat_seen = true;
                (1..=128).contains(&value.len())
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }
            "pending" if !pending_seen => {
                pending_seen = true;
                value == "1"
            }
            _ => false,
        })
}

fn active_authority_binding_for_approval(
    config: &AppConfig,
) -> Result<(String, Vec<crate::frontend_entry::VerifiedFrontendRoute>), String> {
    let authority = crate::defaultspack_authority::resolve(config)
        .map_err(|_| "approval window requires an active verified Profile".to_string())?;
    let identity = authority
        .execution_identity()
        .map_err(|_| "approval window requires an active verified Profile".to_string())?;
    Ok((
        identity.profile_id,
        authority.launch.frontend_entry.application_routes.clone(),
    ))
}

fn validate_auxiliary_presentation_launch_caller(
    window_label: &str,
    focused: bool,
    current_url: &Url,
    expected_port: u16,
) -> Result<(), String> {
    if !focused {
        return Err(AUXILIARY_PRESENTATION_CALLER_DENIED.into());
    }
    if current_url.scheme() != "http"
        || !current_url.username().is_empty()
        || current_url.password().is_some()
        || current_url.host_str() != Some("127.0.0.1")
        || current_url.port_or_known_default() != Some(expected_port)
    {
        return Err(AUXILIARY_PRESENTATION_CALLER_DENIED.into());
    }
    let route_matches = match window_label {
        AMBIENT_TRIGGER_WINDOW_LABEL => current_url.path() == "/ambient",
        FINGER_RECORDING_WINDOW_LABEL => current_url.path() == "/finger-recording",
        _ => false,
    };
    if !route_matches {
        return Err(AUXILIARY_PRESENTATION_CALLER_DENIED.into());
    }
    Ok(())
}

#[tauri::command]
async fn open_authority_approval_window(
    app: AppHandle,
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
    request_id: String,
) -> Result<(), String> {
    // `is_focused`/`url` dispatch onto the main thread and would otherwise
    // block this tokio worker without a deadline; route them through the same
    // bounded dispatch the window build uses.
    let caller_window = window.clone();
    let (focused, current_url) =
        run_ui_work_on_main_thread(&app, "approval caller inspection", move || {
            let focused = caller_window
                .is_focused()
                .map_err(|error| format!("failed to inspect approval caller focus: {error}"))?;
            let current_url = caller_window
                .url()
                .map_err(|error| format!("failed to inspect approval caller URL: {error}"))?;
            Ok((focused, current_url))
        })?;
    let active_binding = if window.label() == DEFAULTSPACK_MAIN_WINDOW_LABEL {
        Some(active_authority_binding_for_approval(config.inner())?)
    } else {
        None
    };
    validate_authority_approval_open_caller(
        window.label(),
        focused,
        &current_url,
        active_defaultspack_http_port(),
        active_binding.as_ref().map(|binding| binding.0.as_str()),
        active_binding.as_ref().map(|binding| binding.1.as_slice()),
    )?;
    open_authority_approval_window_for_app(&app, config.inner(), &request_id)
}

fn focus_ambient_trigger_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    window
        .unminimize()
        .map_err(|error| format!("failed to unminimize ambient trigger window: {error}"))?;
    window
        .show()
        .map_err(|error| format!("failed to show ambient trigger window: {error}"))?;
    window
        .set_always_on_top(true)
        .map_err(|error| format!("failed to float ambient trigger window: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("failed to focus ambient trigger window: {error}"))
}

fn open_ambient_trigger_window_for_app(app: &AppHandle, config: &AppConfig) -> Result<(), String> {
    let ambient_url = authenticated_defaultspack_window_url(config, ambient_trigger_url())?;
    if let Some(window) = app.get_webview_window(AMBIENT_TRIGGER_WINDOW_LABEL) {
        window
            .navigate(ambient_url)
            .map_err(|error| format!("failed to navigate ambient trigger window: {error}"))?;
        return focus_ambient_trigger_window(&window);
    }

    let window = tauri::WebviewWindowBuilder::new(
        app,
        AMBIENT_TRIGGER_WINDOW_LABEL,
        tauri::WebviewUrl::External(ambient_url),
    )
    .title(AMBIENT_TRIGGER_WINDOW_TITLE)
    .inner_size(360.0, 240.0)
    .min_inner_size(320.0, 180.0)
    .resizable(true)
    .focused(true)
    .visible(true)
    .always_on_top(true)
    .build()
    .map_err(|error| format!("failed to open ambient trigger window: {error}"))?;
    focus_ambient_trigger_window(&window)
}

#[tauri::command]
async fn open_ambient_trigger_window(
    app: AppHandle,
    config: tauri::State<'_, AppConfig>,
) -> Result<(), String> {
    open_ambient_trigger_window_for_app(&app, config.inner())
}

fn focus_floating_window(window: &tauri::WebviewWindow, label: &str) -> Result<(), String> {
    window
        .unminimize()
        .map_err(|error| format!("failed to unminimize {label} window: {error}"))?;
    window
        .show()
        .map_err(|error| format!("failed to show {label} window: {error}"))?;
    window
        .set_always_on_top(true)
        .map_err(|error| format!("failed to float {label} window: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("failed to focus {label} window: {error}"))
}

fn open_small_defaultspack_window_for_app(
    app: &AppHandle,
    label: &'static str,
    title: &str,
    url: Url,
    width: f64,
    height: f64,
) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(label) {
        window
            .navigate(url)
            .map_err(|error| format!("failed to navigate {label} window: {error}"))?;
        return focus_floating_window(&window, label);
    }

    let window = tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::External(url))
        .title(title)
        .inner_size(width, height)
        .min_inner_size(360.0, 420.0)
        .resizable(true)
        .focused(true)
        .visible(true)
        .always_on_top(true)
        .build()
        .map_err(|error| format!("failed to open {label} window: {error}"))?;
    focus_floating_window(&window, label)
}

fn open_finger_recording_window_for_app(app: &AppHandle, config: &AppConfig) -> Result<(), String> {
    open_small_defaultspack_window_for_app(
        app,
        FINGER_RECORDING_WINDOW_LABEL,
        FINGER_RECORDING_WINDOW_TITLE,
        authenticated_defaultspack_window_url(config, finger_recording_url())?,
        380.0,
        460.0,
    )
}

#[tauri::command]
async fn open_finger_recording_window(
    app: AppHandle,
    config: tauri::State<'_, AppConfig>,
) -> Result<(), String> {
    open_finger_recording_window_for_app(&app, config.inner())
}

#[tauri::command]
async fn launch_active_presentation_from_auxiliary(
    app: AppHandle,
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
) -> Result<(), String> {
    let focused = window
        .is_focused()
        .map_err(|error| format!("failed to inspect auxiliary caller focus: {error}"))?;
    let current_url = window
        .url()
        .map_err(|error| format!("failed to inspect auxiliary caller URL: {error}"))?;
    validate_auxiliary_presentation_launch_caller(
        window.label(),
        focused,
        &current_url,
        active_defaultspack_http_port(),
    )?;
    let app_handle = app.clone();
    let app_config = config.inner().clone();
    let launch_result = tauri::async_runtime::spawn_blocking(move || {
        presentation::launch_selected_presentation_impl(&app_handle, &app_config)
    })
    .await
    .map_err(|error| {
        error!("auxiliary presentation launch task failed: {error}");
        "selected presentation could not be launched".to_string()
    })?;
    launch_result.map(|_| ()).map_err(|error| {
        error!("auxiliary presentation launch blocked: {error:#}");
        "selected presentation could not be launched".to_string()
    })
}

fn open_defaults_console_window_for_app(app: &AppHandle, config: &AppConfig) -> Result<(), String> {
    open_small_defaultspack_window_for_app(
        app,
        DEFAULTS_CONSOLE_WINDOW_LABEL,
        DEFAULTS_CONSOLE_WINDOW_TITLE,
        authenticated_defaultspack_window_url(config, defaults_console_url())?,
        760.0,
        520.0,
    )
}

#[tauri::command]
async fn open_defaults_console_window(
    app: AppHandle,
    config: tauri::State<'_, AppConfig>,
) -> Result<(), String> {
    open_defaults_console_window_for_app(&app, config.inner())
}

fn focus_host_permissions_window(window: &tauri::WebviewWindow) -> Result<(), String> {
    window
        .unminimize()
        .map_err(|error| format!("failed to unminimize host permissions window: {error}"))?;
    window
        .show()
        .map_err(|error| format!("failed to show host permissions window: {error}"))?;
    window
        .set_focus()
        .map_err(|error| format!("failed to focus host permissions window: {error}"))
}

fn open_host_permissions_window_for_app(app: &AppHandle, config: &AppConfig) -> Result<(), String> {
    let host_permissions_url =
        authenticated_defaultspack_window_url(config, host_permissions_url())?;
    if let Some(window) = app.get_webview_window(HOST_PERMISSIONS_WINDOW_LABEL) {
        window
            .navigate(host_permissions_url)
            .map_err(|error| format!("failed to navigate host permissions window: {error}"))?;
        return focus_host_permissions_window(&window);
    }

    let window = tauri::WebviewWindowBuilder::new(
        app,
        HOST_PERMISSIONS_WINDOW_LABEL,
        tauri::WebviewUrl::External(host_permissions_url),
    )
    .title(HOST_PERMISSIONS_WINDOW_TITLE)
    .inner_size(900.0, 680.0)
    .min_inner_size(620.0, 480.0)
    .resizable(true)
    .focused(true)
    .visible(true)
    .build()
    .map_err(|error| format!("failed to open host permissions window: {error}"))?;
    focus_host_permissions_window(&window)
}

#[tauri::command]
async fn open_host_permissions_window(
    app: AppHandle,
    config: tauri::State<'_, AppConfig>,
) -> Result<(), String> {
    open_host_permissions_window_for_app(&app, config.inner())
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
const DEBUG_DEFAULTSPACK_CONTRACT_PREFIX: &str = "/api/contracts/defaultspack/";

/// One authenticated, short-lived panel session used only by the development
/// or non-publishable CI/E2E native approval smoke. The cookie and CSRF token
/// stay in this thread and are never logged or exposed to the approval window.
#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
struct DebugPanelSession {
    cookie: String,
    csrf_token: String,
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn truthy_env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_contract_url(base_url: &str, method: &str, api_path: &str) -> AnyResult<String> {
    if !matches!(method, "GET" | "POST")
        || !api_path.starts_with("/api/")
        || api_path.contains(['?', '#', '\\'])
    {
        bail!("debug approval smoke contract route is invalid");
    }
    // The production web client sends an opaque `METHOD /api/...` token.  A
    // slash must be percent-encoded too: the Host rejects a token containing a
    // path separator before it decodes the exact signed route.
    let encoded_path = api_path.replace('/', "%2F");
    Ok(format!(
        "{base_url}{DEBUG_DEFAULTSPACK_CONTRACT_PREFIX}{method}%20{encoded_path}"
    ))
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_contract_request_id() -> String {
    let mut bytes = [0_u8; 16];
    rand::thread_rng().fill(&mut bytes);
    // RFC 4122 UUIDv4: PackAPI's replay guard deliberately requires this
    // format rather than accepting arbitrary client correlation IDs.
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
        bytes[15],
    )
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_panel_session(
    client: &reqwest::blocking::Client,
    base_url: &str,
    bootstrap_secret: &str,
) -> AnyResult<DebugPanelSession> {
    let bootstrap = client
        .post(format!("{base_url}/api/panel/auth/bootstrap"))
        .header("X-Rumi-Desktop-Bootstrap", bootstrap_secret)
        .send()
        .context("debug approval smoke panel bootstrap request failed")?;
    let bootstrap_status = bootstrap.status();
    let bootstrap: ApiEnvelope<PanelBootstrapPayload> = bootstrap
        .json()
        .context("debug approval smoke panel bootstrap response was invalid")?;
    if !bootstrap_status.is_success() || !bootstrap.success {
        bail!("debug approval smoke panel bootstrap was rejected");
    }
    let code = bootstrap
        .data
        .context("debug approval smoke panel bootstrap response had no code")?
        .code;
    if code.is_empty() {
        bail!("debug approval smoke panel bootstrap response had an empty code");
    }

    let exchange = client
        .post(format!("{base_url}/api/panel/auth/exchange"))
        .header(reqwest::header::ORIGIN, base_url)
        .json(&serde_json::json!({ "code": code }))
        .send()
        .context("debug approval smoke panel exchange request failed")?;
    let exchange_status = exchange.status();
    let cookie = exchange
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .filter(|value| value.starts_with("rumi_panel_session="))
        .map(str::to_owned)
        .context("debug approval smoke panel exchange had no session cookie")?;
    let exchange: ApiEnvelope<serde_json::Value> = exchange
        .json()
        .context("debug approval smoke panel exchange response was invalid")?;
    if !exchange_status.is_success() || !exchange.success {
        bail!("debug approval smoke panel exchange was rejected");
    }
    let csrf_token = exchange
        .data
        .as_ref()
        .and_then(|data| data.get("csrf_token"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .context("debug approval smoke panel exchange had no CSRF token")?;
    Ok(DebugPanelSession { cookie, csrf_token })
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_contract_request(
    client: &reqwest::blocking::Client,
    base_url: &str,
    session: &DebugPanelSession,
    method: &str,
    api_path: &str,
    payload: Option<serde_json::Value>,
) -> AnyResult<serde_json::Value> {
    let url = debug_contract_url(base_url, method, api_path)?;
    let mut request = client
        .request(
            reqwest::Method::from_bytes(method.as_bytes())
                .context("debug approval smoke contract method was invalid")?,
            url,
        )
        .header(reqwest::header::ORIGIN, base_url)
        .header(reqwest::header::COOKIE, &session.cookie)
        .header("X-Rumi-CSRF", &session.csrf_token)
        .header("X-Tobkiri-Request-ID", debug_contract_request_id());
    if let Some(payload) = payload {
        request = request.json(&payload);
    }
    let response = request
        .send()
        .context("debug approval smoke contract request failed")?;
    let status = response.status();
    let envelope: ApiEnvelope<serde_json::Value> = response
        .json()
        .context("debug approval smoke contract response was invalid")?;
    if !status.is_success() || !envelope.success {
        bail!("debug approval smoke contract operation was rejected");
    }
    envelope
        .data
        .context("debug approval smoke contract response had no result")
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_authenticated_post(
    client: &reqwest::blocking::Client,
    base_url: &str,
    session: &DebugPanelSession,
    api_path: &str,
    payload: serde_json::Value,
) -> AnyResult<serde_json::Value> {
    if !api_path.starts_with("/api/") || api_path.contains(['?', '#', '\\']) {
        bail!("debug authenticated route is invalid");
    }
    let response = client
        .post(format!("{base_url}{api_path}"))
        .header(reqwest::header::ORIGIN, base_url)
        .header(reqwest::header::COOKIE, &session.cookie)
        .header("X-Rumi-CSRF", &session.csrf_token)
        .header("X-Tobkiri-Request-ID", debug_contract_request_id())
        .json(&payload)
        .send()
        .context("debug authenticated request failed")?;
    let status = response.status();
    let envelope: ApiEnvelope<serde_json::Value> = response
        .json()
        .context("debug authenticated response was invalid")?;
    if !status.is_success() || !envelope.success {
        bail!("debug authenticated operation was rejected");
    }
    envelope
        .data
        .context("debug authenticated response had no result")
}

#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
fn packvm_host_evidence(
    request: &packvm_acceptance::AcceptanceRequest,
    receipt: &serde_json::Value,
) -> AnyResult<packvm_acceptance::HostExecutionEvidence> {
    let text = |field: &str| -> AnyResult<String> {
        receipt
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("PackVM acceptance Host receipt omitted {field}"))
    };
    let flag = |field: &str| -> AnyResult<bool> {
        receipt
            .get(field)
            .and_then(serde_json::Value::as_bool)
            .with_context(|| format!("PackVM acceptance Host receipt omitted {field}"))
    };
    let termination_name = text("termination")?;
    let authenticated_cancel_ack = flag("authenticated_cancel_ack")?;
    let termination = match termination_name.as_str() {
        "completed" => packvm_acceptance::HostTermination::Completed,
        "input_limit_rejected" => packvm_acceptance::HostTermination::InputLimitRejected,
        "output_limit_rejected" => packvm_acceptance::HostTermination::OutputLimitRejected,
        "error_limit_rejected" => packvm_acceptance::HostTermination::ErrorLimitRejected,
        "deadline_expired" => packvm_acceptance::HostTermination::DeadlineExpired,
        "cancelled" => packvm_acceptance::HostTermination::AuthenticatedCancel,
        "abnormal_exit" => {
            let exit_code = receipt
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .filter(|value| *value != 0)
                .context("PackVM acceptance Host receipt omitted the abnormal exit code")?;
            packvm_acceptance::HostTermination::AbnormalExit(exit_code)
        }
        _ => bail!("PackVM acceptance Host receipt has an invalid termination"),
    };
    if text("nonce")? != request.nonce {
        bail!("PackVM acceptance Host receipt nonce changed");
    }
    Ok(packvm_acceptance::HostExecutionEvidence {
        scenario: request.scenario.clone(),
        nonce: request.nonce.clone(),
        guest_artifact_identity: text("guest_artifact_identity")?,
        attestation_digest: text("attestation_digest")?,
        request_digest: text("request_digest")?,
        original_deadline_ns: receipt
            .get("original_deadline_ns")
            .and_then(serde_json::Value::as_u64)
            .context("PackVM acceptance Host receipt omitted the original deadline")?,
        finished_ns: receipt
            .get("finished_ns")
            .and_then(serde_json::Value::as_u64)
            .context("PackVM acceptance Host receipt omitted the finish time")?,
        termination,
        authenticated_cancel_ack,
        invocation_reaped: flag("invocation_reaped")?,
        resource_reservation_released: flag("resource_reservation_released")?,
        materialization_released: flag("materialization_released")?,
    })
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_pending_interactive_request_id(value: &serde_json::Value) -> Option<&str> {
    value
        .get("approval_request_id")
        .and_then(serde_json::Value::as_str)
        .filter(|request_id| valid_authority_request_id(request_id))
}

#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
fn acceptance_pack_matches_exact_artifact(pack: &serde_json::Value, expected_digest: &str) -> bool {
    pack.get("pack_artifact_digest")
        .and_then(serde_json::Value::as_str)
        == Some(expected_digest)
}

#[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
fn maybe_start_packvm_acceptance_adapter(
    app_identifier: &str,
    config: &AppConfig,
    bootstrap_secret: &str,
) -> AnyResult<Option<PathBuf>> {
    if !truthy_env_flag(PACKVM_ACCEPTANCE_ENABLE_ENV) {
        return Ok(None);
    }
    if app_identifier != ci_e2e_app_data::CI_E2E_BUNDLE_IDENTIFIER
        || std::env::var_os(ci_e2e_app_data::CI_E2E_APP_DATA_ROOT_ENV).is_none()
    {
        bail!("PackVM acceptance requires an isolated non-publishable CI/E2E app");
    }
    let expected_digest = std::env::var(PACKVM_ACCEPTANCE_DIGEST_ENV)
        .context("PackVM acceptance requires the exact signed QA fixture digest")?;
    if expected_digest.len() != 71
        || !expected_digest.starts_with("sha256:")
        || !expected_digest[7..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("PackVM acceptance QA fixture digest is invalid");
    }
    let base_url = format!("http://127.0.0.1:{}", active_defaultspack_http_port());
    let secret = bootstrap_secret.to_string();
    let exact_digest = expected_digest;
    let handler: Arc<packvm_acceptance::AcceptanceHandler> = Arc::new(move |request| {
        let client = reqwest::blocking::Client::builder()
            // An acceptance scenario pays one cold guest-domain boot plus the
            // operation's declared Host deadline inside a single POST.
            .timeout(Duration::from_secs(300))
            .build()
            .context("PackVM acceptance HTTP client is unavailable")?;
        let session = debug_panel_session(&client, &base_url, &secret)?;
        let catalog =
            debug_contract_request(&client, &base_url, &session, "GET", "/api/ui/catalog", None)?;
        let pack = catalog
            .get("packs")
            .and_then(serde_json::Value::as_array)
            .and_then(|packs| {
                packs.iter().find(|pack| {
                    pack.get("pack_id").and_then(serde_json::Value::as_str)
                        == Some("tobkiri_packvm_sandbox_qa_pack")
                })
            })
            .context("signed PackVM QA Pack is not admitted by the active QA Profile")?;
        if !acceptance_pack_matches_exact_artifact(pack, exact_digest.as_str()) {
            bail!("active QA Profile does not contain the exact signed fixture digest");
        }
        if pack.get("approved").and_then(serde_json::Value::as_bool) != Some(true)
            || pack.get("enabled").and_then(serde_json::Value::as_bool) != Some(true)
        {
            bail!("PackVM QA Pack is not explicitly approved and enabled");
        }
        let operation_id = format!(
            "tobkiri_packvm_sandbox_qa_pack.{}",
            match request.scenario.as_str() {
                "original_deadline" => "deadline_hold",
                "cancel" => "cancel_hold",
                "resource_cleanup" => "probe_isolation",
                scenario => scenario,
            }
        );
        let _operation = pack
            .get("operations")
            .and_then(serde_json::Value::as_array)
            .and_then(|operations| {
                operations.iter().find(|operation| {
                    operation
                        .get("operation_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(operation_id.as_str())
                        && operation
                            .get("invokable")
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                })
            })
            .context("PackVM QA operation is not a verified invokable contribution")?;
        let receipt = debug_authenticated_post(
            &client,
            &base_url,
            &session,
            "/api/internal/packvm-acceptance/run",
            serde_json::json!({
                "scenario": request.scenario.clone(),
                "nonce": request.nonce.clone(),
            }),
        )?;
        packvm_host_evidence(&request, &receipt)
    });
    packvm_acceptance::start(&config.user_data_dir, handler).map(Some)
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn debug_result_state(value: &serde_json::Value) -> Option<&str> {
    value.get("state").and_then(serde_json::Value::as_str)
}

/// Finish one development/CI native approval smoke through the same captured V4
/// client path that prepared it.
///
/// The approval window alone may settle the Host approval record but it cannot
/// dispatch the deferred command.  A real command client resumes its own
/// invocation after that decision.  This monitor mirrors that one client
/// responsibility for the `RUMI_AUTHORITY_TEST_AUTORUN` smoke only; it never
/// provides a UI operator, changes production routes, or retries a resumed
/// effect.  The Host remains the sole authority that decides whether resume
/// can execute the effect.
#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn monitor_debug_authority_smoke_settlement(
    client: &reqwest::blocking::Client,
    base_url: &str,
    session: &DebugPanelSession,
    request_id: &str,
    invocation_id: &str,
) {
    let deadline = SystemTime::now() + Duration::from_secs(120);
    while SystemTime::now() < deadline {
        let approval = match debug_contract_request(
            client,
            base_url,
            session,
            "POST",
            "/api/interactive-approval/v1/get",
            Some(serde_json::json!({ "request_id": request_id })),
        ) {
            Ok(approval) => approval,
            Err(error) => {
                warn!("debug approval smoke could not refresh its approval state: {error}");
                return;
            }
        };
        match debug_result_state(&approval) {
            Some("approval_pending" | "pending") => {
                thread::sleep(Duration::from_millis(300));
            }
            Some("approved") => {
                let resumed = match debug_contract_request(
                    client,
                    base_url,
                    session,
                    "POST",
                    "/api/command-protocol/v1/high-risk",
                    Some(serde_json::json!({
                        "phase": "resume",
                        "invocation_id": invocation_id,
                    })),
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        warn!(
                            "debug approval smoke could not resume its approved command: {error}"
                        );
                        return;
                    }
                };
                if debug_result_state(&resumed) != Some("succeeded") {
                    warn!(
                        "debug approval smoke approved command did not settle successfully: {}",
                        debug_result_state(&resumed).unwrap_or("unknown")
                    );
                    return;
                }
                let status = match debug_contract_request(
                    client,
                    base_url,
                    session,
                    "POST",
                    "/api/command-protocol/v1/high-risk",
                    Some(serde_json::json!({
                        "phase": "status",
                        "invocation_id": invocation_id,
                    })),
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        warn!("debug approval smoke could not verify its settled command: {error}");
                        return;
                    }
                };
                if debug_result_state(&status) == Some("succeeded") {
                    info!(
                        "debug approval smoke approved and resumed exactly once for request {request_id}"
                    );
                } else {
                    warn!(
                        "debug approval smoke approved command status was not succeeded: {}",
                        debug_result_state(&status).unwrap_or("unknown")
                    );
                }
                return;
            }
            Some("denied" | "expired") => {
                let cancelled = match debug_contract_request(
                    client,
                    base_url,
                    session,
                    "POST",
                    "/api/command-protocol/v1/high-risk",
                    Some(serde_json::json!({
                        "phase": "cancel",
                        "invocation_id": invocation_id,
                    })),
                ) {
                    Ok(result) => result,
                    Err(error) => {
                        warn!(
                            "debug approval smoke could not cancel its declined command: {error}"
                        );
                        return;
                    }
                };
                match debug_result_state(&cancelled) {
                    Some("cancelled" | "stale") => info!(
                        "debug approval smoke declined request settled without dispatch for request {request_id}"
                    ),
                    state => warn!(
                        "debug approval smoke declined command had an unexpected terminal state: {}",
                        state.unwrap_or("unknown")
                    ),
                }
                return;
            }
            Some(state) => {
                warn!("debug approval smoke saw an unexpected approval state: {state}");
                return;
            }
            None => {
                warn!("debug approval smoke approval state was missing");
                return;
            }
        }
    }
    warn!("debug approval smoke timed out waiting for native approval settlement");
}

#[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
fn maybe_spawn_authority_approval_smoke_window(app: AppHandle) {
    if !truthy_env_flag("RUMI_AUTHORITY_TEST_AUTORUN") {
        return;
    }
    if cfg!(tobkiri_ci_e2e_artifact)
        && (app.config().identifier != ci_e2e_app_data::CI_E2E_BUNDLE_IDENTIFIER
            || std::env::var_os(ci_e2e_app_data::CI_E2E_APP_DATA_ROOT_ENV).is_none())
    {
        warn!("CI/E2E authority smoke requires the non-publishable bundle and isolated app data");
        return;
    }

    thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                warn!("authority smoke test client unavailable: {error}");
                return;
            }
        };
        let base_url = format!("http://127.0.0.1:{}", active_defaultspack_http_port());
        let health_url = format!("{base_url}/health");
        let deadline = SystemTime::now() + Duration::from_secs(60);
        let mut health_ready = false;
        while SystemTime::now() < deadline {
            if client
                .get(&health_url)
                .send()
                .map(|response| response.status().is_success())
                .unwrap_or(false)
            {
                health_ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(300));
        }
        if !health_ready {
            warn!("debug approval smoke timed out waiting for Kernel health");
            return;
        }

        let config = app.state::<AppConfig>().inner().clone();
        let bootstrap_secret = match load_or_create_panel_bootstrap_secret(&config) {
            Ok(secret) => secret,
            Err(error) => {
                warn!("debug approval smoke could not load panel bootstrap secret: {error}");
                return;
            }
        };
        // Kernel health becomes reachable slightly before the authenticated
        // panel bootstrap is guaranteed to answer under cold-start load. Keep
        // the individual request timeout short, but retry this read-only
        // handshake within one bounded startup window.
        let session_deadline = SystemTime::now() + Duration::from_secs(30);
        let session = loop {
            match debug_panel_session(&client, &base_url, &bootstrap_secret) {
                Ok(session) => break session,
                Err(error) if SystemTime::now() < session_deadline => {
                    thread::sleep(Duration::from_millis(300));
                }
                Err(error) => {
                    warn!("debug approval smoke could not establish its panel session: {error}");
                    return;
                }
            }
        };

        // This is the real signed V4 high-risk path. `true` is a
        // Host-allowlisted no-op when the Host later resumes the effect; it
        // still exercises prepare -> pending approval -> single-use resume
        // without a test-only authority bypass or a retired endpoint.  The
        // relative cwd deliberately asks the Host to use the already selected
        // trusted workspace instead of letting this debug client choose one.
        let invocation_id = format!(
            "debug-native-{}",
            rand::thread_rng()
                .sample_iter(&Alphanumeric)
                .take(24)
                .map(char::from)
                .collect::<String>()
        );
        let (smoke_title, smoke_summary) = if cfg!(tobkiri_ci_e2e_artifact) {
            (
                "Tobkiri native approval smoke (CI/E2E)",
                "A non-publishable CI/E2E no-op command is awaiting one interactive approval.",
            )
        } else {
            (
                "Tobkiri native approval smoke (development)",
                "A development no-op command is awaiting one interactive approval.",
            )
        };
        let prepared = match debug_contract_request(
            &client,
            &base_url,
            &session,
            "POST",
            "/api/command-protocol/v1/high-risk",
            Some(serde_json::json!({
                "phase": "prepare",
                "invocation_id": invocation_id,
                "command_ref": "terminal",
                "arguments": {
                    "command": ["true"],
                    "cwd": ".",
                    "env": {},
                    "timeout": 30
                },
                "presentation": {
                    "title": smoke_title,
                    "summary": smoke_summary
                }
            })),
        ) {
            Ok(result) => result,
            Err(error) => {
                warn!("debug approval smoke high-risk prepare failed: {error}");
                return;
            }
        };
        let request_id = match debug_pending_interactive_request_id(&prepared) {
            Some(request_id) => request_id.to_string(),
            None => {
                warn!("debug approval smoke high-risk prepare did not return a pending request");
                return;
            }
        };
        if !matches!(
            prepared.get("state").and_then(serde_json::Value::as_str),
            Some("approval_pending" | "pending")
        ) {
            warn!("debug approval smoke high-risk prepare returned a non-pending state");
            return;
        }
        let fetched = match debug_contract_request(
            &client,
            &base_url,
            &session,
            "POST",
            "/api/interactive-approval/v1/get",
            Some(serde_json::json!({ "request_id": request_id })),
        ) {
            Ok(result) => result,
            Err(error) => {
                warn!("debug approval smoke could not read its pending request: {error}");
                return;
            }
        };
        let listed = match debug_contract_request(
            &client,
            &base_url,
            &session,
            "GET",
            "/api/interactive-approval/v1/list",
            None,
        ) {
            Ok(result) => result,
            Err(error) => {
                warn!("debug approval smoke could not list pending requests: {error}");
                return;
            }
        };
        let fetched_is_pending = fetched
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|candidate| candidate == request_id)
            && matches!(
                fetched.get("state").and_then(serde_json::Value::as_str),
                Some("approval_pending" | "pending")
            );
        let listed_is_pending = listed
            .get("approvals")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|approvals| {
                approvals.iter().any(|approval| {
                    approval
                        .get("request_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(request_id.as_str())
                        && matches!(
                            approval.get("state").and_then(serde_json::Value::as_str),
                            Some("approval_pending" | "pending")
                        )
                })
            });
        if !fetched_is_pending || !listed_is_pending {
            warn!("debug approval smoke pending request did not survive authoritative get/list");
            return;
        }

        thread::sleep(Duration::from_secs(2));
        let config_for_open = config;
        let request_id_for_open = request_id.clone();
        // `open_authority_approval_window_for_app` keeps the blocking bootstrap
        // exchange on this thread and dispatches the window work to the main
        // thread itself.
        match open_authority_approval_window_for_app(&app, &config_for_open, &request_id_for_open) {
            Ok(()) => {
                info!("authority smoke approval window opened for request {request_id_for_open}")
            }
            Err(error) => {
                warn!("authority smoke approval window failed: {error}");
                return;
            }
        }

        monitor_debug_authority_smoke_settlement(
            &client,
            &base_url,
            &session,
            &request_id,
            &invocation_id,
        );
    });
}

fn unix_now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_secs()
}

fn authority_operator_message(operator: &AuthorityUiOperator) -> String {
    let mut fields = vec![
        format!("v{}", operator.version),
        operator.origin.clone(),
        operator.window_label.clone(),
        operator.request_id.clone(),
    ];
    if operator.version == 3 {
        fields.extend([
            operator.decision.clone().unwrap_or_default(),
            operator.request_snapshot_digest.clone().unwrap_or_default(),
            operator
                .typed_confirmation_digest
                .clone()
                .unwrap_or_default(),
        ]);
    }
    fields.extend([
        operator.issued_at.to_string(),
        operator.expires_at.to_string(),
        operator.nonce.clone(),
    ]);
    fields.join("\n")
}

fn sign_authority_ui_operator(
    request_id: &str,
    bootstrap_secret: &str,
    now: u64,
    nonce: String,
) -> Result<AuthorityUiOperator, String> {
    if !valid_authority_request_id(request_id) {
        return Err("invalid authority request id".into());
    }
    if bootstrap_secret.trim().is_empty() {
        return Err("approval signing secret is unavailable".into());
    }
    let mut operator = AuthorityUiOperator {
        version: 1,
        kind: "ui_operator".into(),
        origin: "tauri_webview_window".into(),
        window_label: AUTHORITY_APPROVAL_WINDOW_LABEL.into(),
        request_id: request_id.trim().into(),
        decision: None,
        request_snapshot_digest: None,
        typed_confirmation_digest: None,
        issued_at: now,
        expires_at: now + AUTHORITY_UI_OPERATOR_TTL_SECONDS,
        nonce,
        signature: String::new(),
    };
    let mut mac = HmacSha256::new_from_slice(bootstrap_secret.as_bytes())
        .map_err(|error| format!("failed to prepare approval signature: {error}"))?;
    mac.update(authority_operator_message(&operator).as_bytes());
    operator.signature = hex::encode(mac.finalize().into_bytes());
    Ok(operator)
}

fn valid_authority_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn sign_interactive_authority_ui_operator(
    request_id: &str,
    decision: &str,
    request_snapshot_digest: &str,
    typed_confirmation_digest: Option<&str>,
    bootstrap_secret: &str,
    now: u64,
    nonce: String,
) -> Result<AuthorityUiOperator, String> {
    if !valid_authority_request_id(request_id) {
        return Err("invalid authority request id".into());
    }
    if !matches!(decision, "approve" | "deny")
        || !valid_authority_digest(request_snapshot_digest)
        || typed_confirmation_digest.is_some_and(|digest| !valid_authority_digest(digest))
        || decision == "deny" && typed_confirmation_digest.is_some()
    {
        return Err("interactive approval binding is invalid".into());
    }
    if bootstrap_secret.trim().is_empty() {
        return Err("approval signing secret is unavailable".into());
    }
    let mut operator = AuthorityUiOperator {
        version: 3,
        kind: "ui_operator".into(),
        origin: "tauri_webview_window".into(),
        window_label: AUTHORITY_APPROVAL_WINDOW_LABEL.into(),
        request_id: request_id.trim().into(),
        decision: Some(decision.into()),
        request_snapshot_digest: Some(request_snapshot_digest.into()),
        typed_confirmation_digest: typed_confirmation_digest.map(str::to_string),
        issued_at: now,
        expires_at: now + AUTHORITY_UI_OPERATOR_TTL_SECONDS,
        nonce,
        signature: String::new(),
    };
    let mut mac = HmacSha256::new_from_slice(bootstrap_secret.as_bytes())
        .map_err(|error| format!("failed to prepare approval signature: {error}"))?;
    mac.update(authority_operator_message(&operator).as_bytes());
    operator.signature = hex::encode(mac.finalize().into_bytes());
    Ok(operator)
}

fn validate_authority_approval_context_caller(
    window_label: &str,
    focused: bool,
    current_url: &Url,
    request_id: &str,
    expected_port: u16,
) -> Result<(), String> {
    if window_label != AUTHORITY_APPROVAL_WINDOW_LABEL {
        return Err("approval context is only available in the approval window".into());
    }
    if !focused {
        return Err("approval context requires the focused approval window".into());
    }
    if current_url.scheme() != "http"
        || current_url.host_str() != Some("127.0.0.1")
        || current_url.port_or_known_default() != Some(expected_port)
        || current_url.path() != "/approval"
    {
        return Err("approval context is only available on the local approval route".into());
    }
    if !valid_authority_request_id(request_id) {
        return Err("invalid authority request id".into());
    }
    let query_pairs = current_url.query_pairs().collect::<Vec<_>>();
    if query_pairs.len() != 1
        || query_pairs[0].0 != "request_id"
        || request_id.trim() != query_pairs[0].1
    {
        return Err("approval context request id does not match the approval window URL".into());
    }
    Ok(())
}

#[tauri::command]
fn authority_approval_context(
    window: tauri::WebviewWindow,
    config: tauri::State<'_, AppConfig>,
    request_id: String,
    decision: Option<String>,
    request_snapshot_digest: Option<String>,
    typed_confirmation_digest: Option<String>,
) -> Result<AuthorityApprovalContext, String> {
    let focused = window
        .is_focused()
        .map_err(|error| format!("failed to inspect approval window focus: {error}"))?;
    let current_url = window
        .url()
        .map_err(|error| format!("failed to inspect approval window URL: {error}"))?;
    let request_id = request_id.trim().to_string();
    validate_authority_approval_context_caller(
        window.label(),
        focused,
        &current_url,
        &request_id,
        active_defaultspack_http_port(),
    )?;
    let bootstrap_secret = load_or_create_panel_bootstrap_secret(&config)
        .map_err(|error| format!("failed to load approval signing secret: {error}"))?;
    let nonce: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();
    let operator = match (decision, request_snapshot_digest) {
        (None, None)
            if request_id == AMBIENT_AUTHORITY_REQUEST_ID
                && typed_confirmation_digest.is_none() =>
        {
            sign_authority_ui_operator(&request_id, &bootstrap_secret, unix_now_seconds(), nonce)?
        }
        (Some(decision), Some(request_snapshot_digest))
            if request_id != AMBIENT_AUTHORITY_REQUEST_ID =>
        {
            sign_interactive_authority_ui_operator(
                &request_id,
                &decision,
                &request_snapshot_digest,
                typed_confirmation_digest.as_deref(),
                &bootstrap_secret,
                unix_now_seconds(),
                nonce,
            )?
        }
        _ => return Err("interactive approval binding is incomplete".into()),
    };
    Ok(AuthorityApprovalContext {
        request_id,
        ui_operator: operator,
    })
}

#[tauri::command]
fn send_to_background(app: AppHandle) -> Result<(), String> {
    send_app_to_background(&app)
}

#[tauri::command]
fn show_app_window(app: AppHandle) -> Result<(), String> {
    // Renderer-invoked window restore must not mint or inject fresh panel auth material.
    restore_primary_window(&app, false)
}

#[tauri::command]
fn get_background_control_status(
    app: AppHandle,
    km: tauri::State<'_, Arc<Mutex<KernelManager>>>,
    shutdown: tauri::State<'_, ShutdownState>,
) -> Result<BackgroundControlStatus, String> {
    let kernel_running = {
        let mut kernel = km.lock().map_err(|error| format!("lock error: {error}"))?;
        kernel.is_running()
    };
    let shutdown_requested = shutdown.0.load(Ordering::SeqCst);
    Ok(summarize_background_control_status(
        collect_primary_window_states(&app),
        kernel_running,
        shutdown_requested,
    ))
}

fn generate_panel_bootstrap_secret() -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect()
}

fn load_or_create_panel_bootstrap_secret(config: &AppConfig) -> AnyResult<String> {
    let path = config.panel_bootstrap_secret_path();
    match fs::read_to_string(&path) {
        Ok(existing) => {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                restrict_panel_bootstrap_secret_permissions(&path)?;
                return Ok(trimmed.to_string());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            warn!(
                "Failed to read persisted panel bootstrap secret from {}: {error}",
                path.display()
            );
        }
    }

    let secret = generate_panel_bootstrap_secret();
    write_panel_bootstrap_secret(&path, &secret)?;
    Ok(secret)
}

#[cfg(unix)]
fn restrict_panel_bootstrap_secret_permissions(path: &std::path::Path) -> AnyResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "failed to inspect persisted panel bootstrap secret at {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        bail!(
            "refusing to use symlinked panel bootstrap secret at {}",
            path.display()
        );
    }

    let mode = metadata.permissions().mode();
    if mode & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(|| {
            format!(
                "failed to restrict panel bootstrap secret permissions at {}",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(windows)]
fn restrict_panel_bootstrap_secret_permissions(path: &std::path::Path) -> AnyResult<()> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "failed to inspect persisted panel bootstrap secret at {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !metadata.is_file()
    {
        bail!(
            "refusing to use redirected panel bootstrap secret at {}",
            path.display()
        );
    }
    crate::shell_handoff::apply_windows_private_dacl(path).with_context(|| {
        format!(
            "failed to restrict panel bootstrap secret permissions at {}",
            path.display()
        )
    })?;
    crate::shell_handoff::validate_windows_private_dacl(path).with_context(|| {
        format!(
            "panel bootstrap secret permissions remain unsafe at {}",
            path.display()
        )
    })
}

#[cfg(not(any(unix, windows)))]
fn restrict_panel_bootstrap_secret_permissions(_path: &std::path::Path) -> AnyResult<()> {
    Ok(())
}

fn write_panel_bootstrap_secret(path: &std::path::Path, secret: &str) -> AnyResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create parent directory for bootstrap secret at {}",
                path.display()
            )
        })?;
    }

    let mut file = secure_panel_bootstrap_secret_file(path)?;
    file.write_all(secret.as_bytes()).with_context(|| {
        format!(
            "failed to persist panel bootstrap secret at {}",
            path.display()
        )
    })?;
    restrict_panel_bootstrap_secret_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn secure_panel_bootstrap_secret_file(path: &std::path::Path) -> AnyResult<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "refusing to overwrite symlinked panel bootstrap secret at {}",
                path.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect panel bootstrap secret before writing at {}",
                    path.display()
                )
            });
        }
    }

    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open panel bootstrap secret for secure write at {}",
                path.display()
            )
        })
}

#[cfg(windows)]
fn secure_panel_bootstrap_secret_file(path: &std::path::Path) -> AnyResult<fs::File> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_symlink()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || !metadata.is_file() =>
        {
            bail!(
                "refusing to overwrite redirected panel bootstrap secret at {}",
                path.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect panel bootstrap secret before writing at {}",
                    path.display()
                )
            });
        }
    }

    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open panel bootstrap secret for write at {}",
                path.display()
            )
        })
}

#[cfg(not(any(unix, windows)))]
fn secure_panel_bootstrap_secret_file(path: &std::path::Path) -> AnyResult<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .with_context(|| {
            format!(
                "failed to open panel bootstrap secret for write at {}",
                path.display()
            )
        })
}

fn request_panel_bootstrap_code(port: u16, bootstrap_secret: &str) -> AnyResult<String> {
    request_panel_bootstrap_code_with_timeout(port, bootstrap_secret, None, Duration::from_secs(10))
}

fn request_panel_bootstrap_code_with_timeout(
    port: u16,
    bootstrap_secret: &str,
    presenter_request_id: Option<&str>,
    timeout: Duration,
) -> AnyResult<String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build bootstrap HTTP client")?;
    let url = format!("http://127.0.0.1:{port}/api/panel/auth/bootstrap");
    let request = client
        .post(url)
        .header("X-Rumi-Desktop-Bootstrap", bootstrap_secret);
    // The dedicated approval window names the request its code is for so the
    // Host can bind that one code to the pending presenter grant.  Naming a
    // request never creates a grant; it only selects a live one.
    let request = match presenter_request_id {
        Some(request_id) => request.json(&serde_json::json!({ "request_id": request_id })),
        None => request,
    };
    let response = request.send().context("panel bootstrap request failed")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();
        bail!("panel bootstrap returned {status}: {body}");
    }

    let envelope: ApiEnvelope<PanelBootstrapPayload> = response
        .json()
        .context("failed to decode panel bootstrap response")?;
    if !envelope.success {
        bail!(envelope
            .error
            .unwrap_or_else(|| "panel bootstrap failed".into()));
    }

    let payload = envelope
        .data
        .context("panel bootstrap response missing payload")?;
    if payload.code.is_empty() {
        bail!("panel bootstrap response missing code");
    }
    Ok(payload.code)
}

fn request_panel_bootstrap_code_with_retry(port: u16, bootstrap_secret: &str) -> AnyResult<String> {
    request_panel_bootstrap_code_with_retry_for(port, bootstrap_secret, None)
}

fn request_panel_presenter_code_with_retry(
    port: u16,
    bootstrap_secret: &str,
    request_id: &str,
) -> AnyResult<String> {
    request_panel_bootstrap_code_with_retry_for(port, bootstrap_secret, Some(request_id))
}

fn request_panel_bootstrap_code_with_retry_for(
    port: u16,
    bootstrap_secret: &str,
    presenter_request_id: Option<&str>,
) -> AnyResult<String> {
    request_panel_bootstrap_code_with_retry_for_until(
        port,
        bootstrap_secret,
        presenter_request_id,
        std::time::Instant::now() + Duration::from_secs(300),
    )
}

pub(crate) fn request_panel_bootstrap_code_with_retry_until(
    port: u16,
    bootstrap_secret: &str,
    deadline: std::time::Instant,
) -> AnyResult<String> {
    request_panel_bootstrap_code_with_retry_for_until(
        port,
        bootstrap_secret,
        None,
        deadline.min(std::time::Instant::now() + Duration::from_secs(300)),
    )
}

fn request_panel_bootstrap_code_with_retry_for_until(
    port: u16,
    bootstrap_secret: &str,
    presenter_request_id: Option<&str>,
    deadline: std::time::Instant,
) -> AnyResult<String> {
    // A committed activation can replace the Kernel between health and this
    // request. Fast connection refusals must not exhaust the recovery budget
    // before the replacement finishes its verified cold capture.
    let retry_delay = Duration::from_millis(500);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            bail!("panel bootstrap recovery timed out");
        }
        match request_panel_bootstrap_code_with_timeout(
            port,
            bootstrap_secret,
            presenter_request_id,
            remaining.min(Duration::from_secs(10)),
        ) {
            Ok(code) => {
                crate::preparation_budget::check(deadline)?;
                return Ok(code);
            }
            Err(error) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(error);
                }
                thread::sleep(retry_delay.min(remaining));
            }
        }
    }
}

fn is_loopback_port_available(port: u16) -> bool {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            drop(listener);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => false,
        Err(error) => {
            warn!("Could not probe loopback port {port}: {error}");
            false
        }
    }
}

fn existing_kernel_accepts_bootstrap(port: u16, bootstrap_secret: &str) -> bool {
    health_check::check_authenticated_health(port, bootstrap_secret).unwrap_or(false)
        && request_panel_bootstrap_code(port, bootstrap_secret).is_ok()
}

fn resolve_available_kernel_port_with_checks<
    PortAvailable,
    ExistingKernelReusable,
    ReclaimPreferred,
>(
    preferred_port: u16,
    mut port_available: PortAvailable,
    mut existing_kernel_reusable: ExistingKernelReusable,
    mut reclaim_preferred: ReclaimPreferred,
) -> u16
where
    PortAvailable: FnMut(u16) -> bool,
    ExistingKernelReusable: FnMut(u16) -> bool,
    ReclaimPreferred: FnMut(u16) -> bool,
{
    if port_available(preferred_port) || existing_kernel_reusable(preferred_port) {
        return preferred_port;
    }

    // The preferred port is occupied by something that is not a healthy
    // reusable Kernel. Before shifting this session onto another port, try
    // to reclaim it from a stale Launcher-owned listener so the new Kernel
    // and its state directories keep the expected port.
    if reclaim_preferred(preferred_port) {
        return preferred_port;
    }

    let last_candidate = preferred_port.saturating_add(128);
    for port in preferred_port.saturating_add(1)..=last_candidate {
        if port == DEFAULTSPACK_RESERVED_PORT {
            continue;
        }
        if port_available(port) {
            return port;
        }
    }

    preferred_port
}

fn resolve_available_kernel_port(config: &AppConfig, bootstrap_secret: &str) -> u16 {
    let preferred_port = config.kernel_port;
    let port = resolve_available_kernel_port_with_checks(
        preferred_port,
        is_loopback_port_available,
        |candidate| existing_kernel_accepts_bootstrap(candidate, bootstrap_secret),
        |candidate| match crate::kernel_manager::reclaim_stale_kernel_port(config, candidate) {
            Ok(true) => true,
            Ok(false) => {
                warn!(
                    "Kernel port {candidate} is held by a process that is not provably Launcher-owned; leaving it alone and scanning alternate ports"
                );
                false
            }
            Err(error) => {
                warn!("Failed to recover stale Kernel listener on port {candidate}: {error:#}");
                false
            }
        },
    );

    if port != preferred_port {
        warn!(
            "Kernel port {preferred_port} is already occupied by another local process; using {port} for this Viewer session"
        );
    }

    port
}

fn set_allowed_navigation_ports(state: &Arc<Mutex<Vec<u16>>>, ports: Vec<u16>) {
    let mut deduped = ports;
    deduped.sort_unstable();
    deduped.dedup();
    match state.lock() {
        Ok(mut allowed_ports) => {
            *allowed_ports = deduped;
        }
        Err(error) => {
            error!("Allowed navigation port lock poisoned: {error}");
        }
    }
}

fn dev_server_port_from_tauri_config(raw_config: &str) -> Option<u16> {
    serde_json::from_str::<TauriConfigEnv>(raw_config)
        .ok()
        .and_then(|config| config.build)
        .and_then(|build| build.dev_url)
        .and_then(|dev_url| Url::parse(&dev_url).ok())
        .filter(|url| url.scheme() == "http")
        .filter(|url| matches!(url.host_str(), Some("localhost") | Some("127.0.0.1")))
        .and_then(|url| url.port_or_known_default())
}

#[cfg(debug_assertions)]
fn tauri_dev_server_port() -> Option<u16> {
    option_env!("TAURI_CONFIG").and_then(dev_server_port_from_tauri_config)
}

#[cfg(not(debug_assertions))]
fn tauri_dev_server_port() -> Option<u16> {
    None
}

fn navigation_ports_with_tauri_dev_server(mut ports: Vec<u16>) -> Vec<u16> {
    if let Some(port) = tauri_dev_server_port() {
        ports.push(port);
    }
    ports
}

fn navigation_is_allowed(
    scheme: &str,
    host: &str,
    port: Option<u16>,
    allowed_ports: &[u16],
) -> bool {
    if scheme == "tauri" {
        return true;
    }
    if scheme == "http" && host == "tauri.localhost" && port == Some(80) {
        return true;
    }
    scheme == "http"
        && (host == "localhost" || host == "127.0.0.1")
        && port.is_some_and(|candidate| allowed_ports.contains(&candidate))
}

/// The session-renewal IPC endpoint returns a bootstrap credential.  Tauri's
/// capability is the first gate, while this live caller check prevents another
/// allowed loopback document or a misconfigured capability from minting one.
fn validate_panel_session_caller_context(
    window_label: &str,
    url: &Url,
    configured_port: u16,
) -> Result<(), &'static str> {
    if window_label != "main"
        || configured_port == 0
        || url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
        || url.port_or_known_default() != Some(configured_port)
        || (url.path() != "/panel" && !url.path().starts_with("/panel/"))
    {
        return Err(PANEL_SESSION_CALLER_DENIED);
    }
    Ok(())
}

fn validate_panel_session_caller(
    window: &tauri::WebviewWindow,
    config: &AppConfig,
) -> Result<(), String> {
    let url = window.url().map_err(|error| {
        // Never include the URL in diagnostics: it can carry a short-lived
        // bootstrap code while the panel is exchanging its session.
        warn!("panel session renewal caller inspection failed: {error}");
        PANEL_SESSION_CALLER_DENIED.to_string()
    })?;
    validate_panel_session_caller_context(window.label(), &url, config.kernel_port).map_err(
        |message| {
            warn!(
                "panel session renewal denied: caller_class={}",
                if window.label() == "main" {
                    "main"
                } else {
                    "non_main"
                }
            );
            message.to_string()
        },
    )
}

fn panel_session_url_for_current(
    current: Option<&Url>,
    port: u16,
    panel_code: &str,
) -> Result<Url, tauri::Error> {
    if let Some(current_url) = current {
        let is_current_panel = current_url.scheme() == "http"
            && matches!(
                current_url.host_str(),
                Some("localhost") | Some("127.0.0.1")
            )
            && current_url.port_or_known_default() == Some(port)
            && current_url.path().starts_with("/panel");

        if is_current_panel {
            let mut next = current_url.clone();
            let mut query_pairs = next
                .query_pairs()
                .filter(|(key, _)| key != "code")
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>();
            query_pairs.push(("code".to_string(), panel_code.to_string()));

            next.set_query(None);
            next.query_pairs_mut().extend_pairs(query_pairs);
            return Ok(next);
        }
    }

    Url::parse_with_params(
        &format!("http://127.0.0.1:{port}/panel/"),
        [("code", panel_code)],
    )
    .map_err(tauri::Error::InvalidUrl)
}

fn ensure_kernel_ready_for_panel_auth(
    config: &AppConfig,
    km: &Arc<Mutex<KernelManager>>,
) -> AnyResult<()> {
    let mut kernel = km
        .lock()
        .map_err(|error| anyhow!("kernel manager lock poisoned: {error}"))?;
    // start() preserves a live child, including one just replaced by the exit
    // monitor. Session renewal must not restart that child while it warms up.
    kernel.start()?;
    drop(kernel);

    health_check::wait_for_healthy(config.kernel_port, 300)?;
    Ok(())
}

fn request_fresh_panel_session_code(
    config: &AppConfig,
    km: &Arc<Mutex<KernelManager>>,
) -> AnyResult<String> {
    ensure_kernel_ready_for_panel_auth(config, km)?;
    let bootstrap_secret = load_or_create_panel_bootstrap_secret(config)
        .context("failed to load persisted panel bootstrap secret")?;
    kernel_manager::write_kernel_host_contract(config, &bootstrap_secret)
        .context("failed to publish verified panel Host contract")?;
    request_managed_panel_code(km, config.kernel_port, &bootstrap_secret)
}

fn request_managed_panel_code(
    km: &Arc<Mutex<KernelManager>>,
    port: u16,
    bootstrap_secret: &str,
) -> AnyResult<String> {
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    {
        let peer = {
            let mut manager = km.lock().map_err(|_| anyhow!("Kernel manager lock failed"))?;
            if manager.requires_native_setup() {
                let launch = manager.native_setup_launch().context("Kernel Setup launch retired")?;
                let pid = manager.current_pid().context("Kernel Setup child unavailable")?;
                Some((launch, pid))
            } else {
                None
            }
        };
        if let Some((launch, pid)) = peer {
            kernel_manager::verify_native_setup_listener(&launch, pid, port)?;
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "native-first-setup")))]
    let _ = km;
    request_panel_bootstrap_code_with_retry(port, bootstrap_secret)
}

fn navigate_window_to_panel_session(
    window: &tauri::WebviewWindow,
    port: u16,
    panel_code: &str,
) -> Result<(), tauri::Error> {
    #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
    if window.label() == "main" {
        schedule_setup_review_retirement(window.app_handle());
    }
    // On macOS a WebView can exist before WKWebView has a URL. Calling
    // `window.url()` during that short window panics in Wry, so always use the
    // stable panel entry point for a fresh authenticated session.
    // `/panel/` is the canonical authenticated entry point. The frontend
    // selects setup or the active panel from the authenticated lifecycle
    // state after exchanging this bootstrap code.
    let panel_url = panel_session_url_for_current(None, port, panel_code)?;
    // `WebviewWindow::navigate` can return success on macOS while a WebView
    // booted from the bundled splash page remains on `tauri://`. Changing the
    // active document location reliably completes the same guarded local
    // navigation and avoids leaving the user on a permanent “Ready”.
    let script = format!("window.location.replace({:?});", panel_url.as_str());
    window.eval(&script)
}

fn show_and_focus_window(window: &tauri::WebviewWindow) -> Result<(), tauri::Error> {
    window.unminimize()?;
    window.show()?;
    window.set_focus()
}

fn navigate_and_show_window_to_panel_session(
    window: &tauri::WebviewWindow,
    port: u16,
    panel_code: &str,
) -> Result<(), tauri::Error> {
    navigate_window_to_panel_session(window, port, panel_code)?;
    show_and_focus_window(window)
}

pub(crate) fn refresh_panel_session_for_window(app: &AppHandle, window_label: &str) {
    let config = app.state::<AppConfig>().inner().clone();
    let km = Arc::clone(app.state::<Arc<Mutex<KernelManager>>>().inner());
    let handle = app.clone();
    let label = window_label.to_string();

    std::thread::spawn(
        move || match request_fresh_panel_session_code(&config, &km) {
            Ok(panel_code) => {
                if let Some(win) = handle.get_webview_window(&label) {
                    if let Err(error) =
                        navigate_window_to_panel_session(&win, config.kernel_port, &panel_code)
                    {
                        error!("Failed to refresh panel session for {label}: {error}");
                    }
                }
            }
            Err(error) => {
                warn!("Failed to refresh panel session for {label}: {error}");
            }
        },
    );
}

pub(crate) fn primary_window_label(has_panel: bool, has_main: bool) -> Option<&'static str> {
    if has_panel {
        Some("panel")
    } else if has_main {
        Some("main")
    } else {
        None
    }
}

fn should_send_to_background_on_close(label: &str) -> bool {
    PRIMARY_WINDOW_LABELS.contains(&label)
}

fn restore_primary_window(app: &AppHandle, refresh_panel_session: bool) -> Result<(), String> {
    let target = primary_window_label(
        app.get_webview_window("panel").is_some(),
        app.get_webview_window("main").is_some(),
    );

    let Some(label) = target else {
        return Err("no Rumi window is available".into());
    };

    if refresh_panel_session {
        refresh_panel_session_for_window(app, label);
    }
    if let Some(window) = app.get_webview_window(label) {
        window
            .unminimize()
            .map_err(|error| format!("failed to unminimize window: {error}"))?;
        window
            .show()
            .map_err(|error| format!("failed to show window: {error}"))?;
        window
            .set_focus()
            .map_err(|error| format!("failed to focus window: {error}"))?;
    }

    Ok(())
}

pub(crate) fn show_primary_window(app: &AppHandle) -> Result<(), String> {
    restore_primary_window(app, true)
}

pub(crate) fn send_app_to_background(app: &AppHandle) -> Result<(), String> {
    #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
    schedule_setup_review_retirement(app);
    let mut found_window = false;
    for label in PRIMARY_WINDOW_LABELS {
        if let Some(window) = app.get_webview_window(label) {
            found_window = true;
            window
                .hide()
                .map_err(|error| format!("failed to hide {label} window: {error}"))?;
        }
    }

    if !found_window {
        warn!("Background request ignored because no Rumi window is available");
    }

    Ok(())
}

#[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
fn schedule_setup_review_retirement(app: &AppHandle) {
    if let Some(state) = app.try_state::<SetupReviewWindowState>() {
        let state = state.inner().clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                state.retire(mtm);
            }
        });
    }
}

fn collect_primary_window_states(app: &AppHandle) -> Vec<WindowRuntimeSnapshot> {
    PRIMARY_WINDOW_LABELS
        .iter()
        .filter_map(|label| {
            app.get_webview_window(label)
                .map(|window| WindowRuntimeSnapshot {
                    label: (*label).to_string(),
                    visible: window.is_visible().unwrap_or(false),
                    minimized: window.is_minimized().unwrap_or(false),
                    focused: window.is_focused().unwrap_or(false),
                })
        })
        .collect()
}

fn summarize_background_control_status(
    windows: Vec<WindowRuntimeSnapshot>,
    kernel_running: bool,
    shutdown_requested: bool,
) -> BackgroundControlStatus {
    let app_visible = windows
        .iter()
        .any(|window| window.visible && !window.minimized);
    let foreground_window = windows
        .iter()
        .find(|window| window.visible && window.focused)
        .or_else(|| {
            windows
                .iter()
                .find(|window| window.visible && !window.minimized)
        })
        .map(|window| window.label.clone());

    BackgroundControlStatus {
        enabled: !shutdown_requested,
        app_visible,
        foreground_window,
        kernel_running,
        shutdown_requested,
        windows,
    }
}

#[cfg(unix)]
fn block_process_shutdown_signals() -> Option<libc::sigset_t> {
    // Block TERM/INT/HUP on the calling thread before Tauri spawns its own
    // threads so the mask is inherited process-wide. The signals stay pending
    // until the dedicated watcher below collects them with `sigwait`.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return None;
        }
        Some(set)
    }
}

#[cfg(unix)]
fn spawn_signal_shutdown_watcher(app: &AppHandle, set: libc::sigset_t) {
    // Default signal disposition kills the process without ever emitting a
    // Tauri `RunEvent`, so neither `request_app_exit` nor `Drop` would reap
    // the managed children. Collect the pending signal here and run the
    // same bounded runtime stop before exiting without the event loop.
    let handle = app.clone();
    let _ = std::thread::Builder::new()
        .name("tobkiri-signal-shutdown".into())
        .spawn(move || {
            let mut caught: libc::c_int = 0;
            unsafe {
                if libc::sigwait(&set, &mut caught) != 0 {
                    return;
                }
            }
            let Some(shutdown_state) = handle.try_state::<ShutdownState>() else {
                // A signal landing before setup registers managed state
                // means no runtimes can exist yet — exiting immediately is
                // the complete cleanup, and keeps the watcher alive for
                // signals that arrive after setup.
                std::process::exit(0);
            };
            let shutdown_flag = Arc::clone(&shutdown_state.inner().0);
            let completion = Arc::clone(&shutdown_state.inner().1);
            if claim_shutdown(&shutdown_flag) {
                for label in ["panel", "main"] {
                    if let Some(window) = handle.get_webview_window(label) {
                        let _ = window.hide();
                    }
                }
                // Managers are registered one by one during setup; a signal
                // in that window must stop whichever already exist rather
                // than panic mid-claim and leave the flag claimed forever.
                let defaultspack = handle.try_state::<Arc<DefaultspackManager>>();
                let kernel_manager = handle.try_state::<Arc<Mutex<KernelManager>>>();
                // A wedged runtime stop (for example a kernel-manager mutex
                // held by a deadlocked thread) must not turn the signal
                // handler into the next hang: bound the cleanup, then exit
                // regardless so the signal always terminates the launcher.
                let closed = stop_managed_runtimes_bounded(
                    defaultspack.map(|state| Arc::clone(state.inner())),
                    kernel_manager.map(|state| Arc::clone(state.inner())),
                    native_runtime_for_shutdown(&handle),
                );
                finish_shutdown(&completion, closed);
            }
            // One wait also covers another exit path's in-flight cleanup.
            let outcome = wait_for_shutdown_completion(&completion);
            std::process::exit(if outcome == ShutdownOutcome::Closed {
                0
            } else {
                1
            });
        });
}

pub(crate) fn request_app_exit(app: &AppHandle) {
    let shutdown_flag = Arc::clone(&app.state::<ShutdownState>().inner().0);
    if !claim_shutdown(&shutdown_flag) {
        return;
    }

    for label in ["panel", "main"] {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.hide();
        }
    }

    let km = Arc::clone(app.state::<Arc<Mutex<KernelManager>>>().inner());
    let defaultspack = Arc::clone(app.state::<Arc<DefaultspackManager>>().inner());
    let completion = Arc::clone(&app.state::<ShutdownState>().inner().1);
    let native = native_runtime_for_shutdown(app);
    let handle = app.clone();

    let worker_completion = completion.clone();
    let worker_handle = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("tobkiri-exit-cleanup".into())
        .spawn(move || {
            // The same bound as the signal path: a wedged runtime stop must not
            // leave the launcher hidden-but-alive with windows already closed.
            let closed = stop_managed_runtimes_bounded(Some(defaultspack), Some(km), native);
            finish_shutdown(&worker_completion, closed);
            worker_handle.exit(if closed { 0 } else { 1 });
        });
    if spawned.is_err() {
        finish_shutdown(&completion, false);
        handle.exit(1);
    }
}

fn claim_shutdown(shutdown_flag: &AtomicBool) -> bool {
    !shutdown_flag.swap(true, Ordering::SeqCst)
}

type ShutdownCompletion = Arc<(Mutex<ShutdownOutcome>, Condvar)>;

fn finish_shutdown(completion: &ShutdownCompletion, closed: bool) {
    let (lock, notified) = &**completion;
    if let Ok(mut done) = lock.lock() {
        // A late successful observer cannot turn an already forced exit into
        // normal completion. A later observed failure remains conservative.
        if !closed {
            *done = ShutdownOutcome::Forced;
        } else if *done == ShutdownOutcome::Pending {
            *done = ShutdownOutcome::Closed;
        }
    }
    notified.notify_all();
}

fn wait_for_shutdown_completion(completion: &ShutdownCompletion) -> ShutdownOutcome {
    // Outlast the cleanup watchdog so an in-progress bounded stop can
    // finish before a concurrent exit path ends the process beneath it.
    let (lock, notified) = &**completion;
    let deadline = Instant::now() + shutdown_budget::CONCURRENT_EXIT_WAIT;
    if let Ok(mut done) = lock.lock() {
        while *done == ShutdownOutcome::Pending {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return ShutdownOutcome::Forced;
            }
            match notified.wait_timeout(done, remaining) {
                Ok((guard, _)) => done = guard,
                Err(_) => return ShutdownOutcome::Forced,
            }
        }
        return *done;
    }
    ShutdownOutcome::Forced
}

#[cfg(feature = "native-harness-bootstrap")]
type NativeRuntimeShutdown = native_harness_bootstrap::NativeRuntimeState;
#[cfg(not(feature = "native-harness-bootstrap"))]
type NativeRuntimeShutdown = ();

fn native_runtime_for_shutdown(app: &AppHandle) -> Option<NativeRuntimeShutdown> {
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    if let Some(approvals) = app.try_state::<native_core_approval::NativeCoreApprovals>() {
        approvals.shutdown(app);
    }
    #[cfg(feature = "native-harness-bootstrap")]
    {
        app.try_state::<NativeRuntimeShutdown>()
            .map(|state| state.inner().clone())
    }
    #[cfg(not(feature = "native-harness-bootstrap"))]
    {
        let _ = app;
        None
    }
}

fn stop_managed_runtimes(
    defaultspack: Option<&DefaultspackManager>,
    kernel_manager: Option<&Mutex<KernelManager>>,
    native: Option<&NativeRuntimeShutdown>,
    deadline: Instant,
) -> bool {
    // Both runtimes own independent process groups and each preserves its own
    // bounded graceful-stop window. Stop them concurrently so application
    // shutdown waits for the slower runtime once instead of adding both
    // deadlines together.
    thread::scope(|scope| {
        let defaultspack_stop = defaultspack.map(|defaultspack| {
            scope.spawn(move || {
                if let Err(error) = defaultspack.stop_for_shutdown() {
                    error!("Failed to stop Defaultspack during shutdown: {error:#}");
                    false
                } else {
                    true
                }
            })
        });
        let kernel_stop = kernel_manager.map(|kernel_manager| {
            scope.spawn(move || match kernel_manager.lock() {
                Ok(mut kernel) => {
                    if let Err(error) = kernel.stop() {
                        error!("Failed to stop kernel during shutdown: {error}");
                        false
                    } else {
                        true
                    }
                }
                Err(error) => {
                    error!("Failed to lock kernel manager during shutdown: {error}");
                    false
                }
            })
        });
        #[cfg(feature = "native-harness-bootstrap")]
        let native_closed = {
            let stop = native.map(|native| {
                scope.spawn(move || match native.stop_until(deadline) {
                    Ok(()) => true,
                    Err(error) => {
                        error!("Native runtime remains Stopping: {error:#}");
                        false
                    }
                })
            });
            stop.map(|task| task.join().unwrap_or(false))
                .unwrap_or(true)
        };
        #[cfg(not(feature = "native-harness-bootstrap"))]
        let native_closed = {
            let _ = (native, deadline);
            true
        };
        let defaultspack_closed = defaultspack_stop
            .map(|task| task.join().unwrap_or(false))
            .unwrap_or(true);
        let kernel_closed = kernel_stop
            .map(|task| task.join().unwrap_or(false))
            .unwrap_or(true);
        native_closed && defaultspack_closed && kernel_closed
    })
}

fn stop_managed_runtimes_bounded(
    defaultspack: Option<Arc<DefaultspackManager>>,
    kernel_manager: Option<Arc<Mutex<KernelManager>>>,
    native: Option<NativeRuntimeShutdown>,
) -> bool {
    // Every shutdown path bounds the graceful stop behind one watchdog so a
    // wedged manager lock can never outlast the launcher itself.
    let deadline = Instant::now() + shutdown_budget::RUNTIME_WATCHDOG;
    // The already-claimed original ShutdownFlag rejects native admissions.
    // Sealing/cancellation and Joins run inside the watched cleanup worker too.
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let _ = std::thread::Builder::new()
        .name("tobkiri-runtime-cleanup".into())
        .spawn(move || {
            let closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                stop_managed_runtimes(
                    defaultspack.as_deref(),
                    kernel_manager.as_deref(),
                    native.as_ref(),
                    deadline,
                )
            }))
            .unwrap_or(false);
            let _ = done_tx.send(closed);
        });
    match done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(closed) => closed,
        Err(_) => {
            error!("Managed runtime cleanup did not finish; forcing nonzero exit without a completion receipt");
            false
        }
    }
}

fn spawn_kernel_exit_monitor(
    app: AppHandle,
    config: AppConfig,
    km: Arc<Mutex<KernelManager>>,
    shutdown_flag: Arc<AtomicBool>,
    panel_bootstrap_secret: String,
) {
    thread::spawn(move || {
        // A transient `start()` failure must not consume restart eligibility:
        // `wait_and_handle_restart` leaves the debt on the manager, and this
        // loop retries with a bounded backoff before declaring the handoff
        // failed.
        let mut next_restart_attempt_at: Option<Instant> = None;
        loop {
            if shutdown_flag.load(Ordering::SeqCst) {
                break;
            }

            let mut restarted = false;
            // Phase 1 (locked): inspect liveness and decide whether a
            // restart is due. The lock is released before the slow work.
            let mut restart_attempt = false;
            match km.lock() {
                Ok(mut kernel) => {
                    if kernel.is_running() {
                        next_restart_attempt_at = None;
                    } else {
                        if let Err(error) = kernel.wait_and_handle_restart() {
                            warn!("Failed to inspect Kernel exit status: {error}");
                        }
                        let restart_due = next_restart_attempt_at
                            .map_or(true, |attempt_at| attempt_at <= Instant::now());
                        restart_attempt = kernel.restart_owed() && restart_due;
                    }
                }
                Err(error) => {
                    error!("Failed to lock kernel manager for exit monitor: {error}");
                }
            }

            // Phase 2 (unlocked): reclaim a stale preferred-port listener.
            // The detect -> signal -> clear sequence is bounded but can
            // take seconds; holding the manager lock across it would stall
            // shutdown and panel session renewal behind the monitor.
            if restart_attempt {
                if let Err(error) =
                    kernel_manager::reclaim_stale_kernel_port(&config, config.kernel_port)
                {
                    warn!(
                        "Supervised Kernel restart could not reclaim the preferred port: {error:#}"
                    );
                }
            }

            // Phase 3 (locked): spawn. `start()` re-checks the port
            // conflict internally, which is now a fast no-op because the
            // stale listener was already reclaimed above.
            if restart_attempt {
                match km.lock() {
                    Ok(mut kernel) => {
                        if kernel.restart_owed() {
                            match kernel.start() {
                                Ok(()) => {
                                    restarted = true;
                                    next_restart_attempt_at = None;
                                    info!("Kernel restart handoff completed");
                                }
                                Err(error) => {
                                    let failures = kernel.record_restart_start_failure();
                                    if failures >= kernel_manager::MAX_KERNEL_RESTART_START_ATTEMPTS
                                    {
                                        error!(
                                            "Failed to restart Kernel after {failures} start attempts; abandoning the supervised restart: {error:#}"
                                        );
                                        kernel.abandon_restart_owed();
                                        next_restart_attempt_at = None;
                                    } else {
                                        let delay =
                                            kernel_manager::kernel_restart_start_backoff(failures);
                                        next_restart_attempt_at = Some(Instant::now() + delay);
                                        warn!(
                                            "Failed to restart Kernel after handoff (attempt {failures}/{}); retrying in {} ms: {error:#}",
                                            kernel_manager::MAX_KERNEL_RESTART_START_ATTEMPTS,
                                            delay.as_millis()
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        error!("Failed to lock kernel manager for restart: {error}");
                    }
                }
            }

            if restarted {
                match health_check::wait_for_healthy(
                    config.kernel_port,
                    KERNEL_HEALTH_STARTUP_TIMEOUT_SECS,
                )
                .and_then(|_| {
                    request_managed_panel_code(
                        &km,
                        config.kernel_port,
                        &panel_bootstrap_secret,
                    )
                }) {
                    Ok(panel_code) => {
                        if let Some(win) = app.get_webview_window("main") {
                            if let Err(error) = navigate_window_to_panel_session(
                                &win,
                                config.kernel_port,
                                &panel_code,
                            ) {
                                error!("Failed to refresh panel after Kernel restart: {error}");
                            }
                        }
                        // Exit 42 is a contract-transition handoff.  The new
                        // Kernel has been given a freshly projected authority and
                        // the old WebView cookie is intentionally not reused.
                        // Restart guardian preparation only after the new panel
                        // code was minted from that fresh authenticated process.
                        prepare_defaultspack_guardian_in_background(
                            app.clone(),
                            config.clone(),
                            panel_bootstrap_secret.clone(),
                        );
                    }
                    Err(error) => {
                        warn!("Kernel restarted, but panel session refresh failed: {error}");
                    }
                }
            }

            thread::sleep(Duration::from_millis(500));
        }
    });
}

fn update_setup_progress(app_handle: Option<&AppHandle>, progress: &Arc<Mutex<String>>, msg: &str) {
    match progress.lock() {
        Ok(mut state) => {
            *state = msg.to_string();
        }
        Err(error) => {
            error!("Failed to update setup progress: {error}");
        }
    }
    if let Some(handle) = app_handle {
        let _ = handle.emit("setup-progress", msg);
    }
    info!("{msg}");
}

fn run_delayed_update_check() {
    thread::sleep(Duration::from_secs(5));
    match updater::check_for_update() {
        Ok(Some(info)) => {
            info!(
                "Update available: {} -> {}",
                info.current_version, info.latest_version
            );
        }
        Ok(None) => {
            info!("Rumi AI is up to date.");
        }
        Err(e) => {
            error!("Startup update check failed (non-fatal): {e}");
        }
    }
}

fn startup_failure_message(stage: &str, error: &anyhow::Error, config: &AppConfig) -> String {
    let log_path = config.log_dir.join("kernel.log");
    format!(
        "Error: {stage} failed — {error:#}. See {}",
        log_path.display()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupRecoveryStage {
    HealthCheck,
    Bootstrap,
}

fn capture_guardian_kernel_generation(app: &AppHandle) -> Option<u64> {
    let manager = Arc::clone(app.state::<Arc<Mutex<KernelManager>>>().inner());
    let generation = match manager.lock() {
        Ok(kernel) => Some(kernel.launch_generation()),
        Err(error) => {
            error!("Failed to capture Kernel generation for Defaultspack guardian: {error}");
            None
        }
    };
    generation
}

fn guardian_kernel_generation_is_current(app: &AppHandle, generation: u64) -> bool {
    let manager = Arc::clone(app.state::<Arc<Mutex<KernelManager>>>().inner());
    let is_current = match manager.lock() {
        Ok(mut kernel) => kernel.is_current_launch_generation(generation),
        Err(error) => {
            error!("Failed to validate Kernel generation for Defaultspack guardian: {error}");
            false
        }
    };
    is_current
}

/// A cold Kernel can take minutes to finish runtime activation after the
/// panel session is minted. The guardian preparation polls the authenticated
/// readiness probe inside this budget instead of returning permanently on
/// the first `runtime_ready:false`.
const GUARDIAN_RUNTIME_READY_TIMEOUT: Duration = Duration::from_secs(300);
const GUARDIAN_RUNTIME_READY_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Poll the authenticated runtime-readiness probe until the Kernel reports
/// `runtime_ready`, the deadline elapses, or `still_current` rejects the
/// captured launch context. Returns `true` only on a positive probe.
fn wait_for_authenticated_runtime_ready(
    port: u16,
    bootstrap_secret: &str,
    timeout: Duration,
    poll_interval: Duration,
    mut still_current: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match health_check::check_authenticated_runtime_ready(port, bootstrap_secret) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => {
                warn!(
                    "Runtime readiness probe failed while preparing Defaultspack guardian: {error:#}"
                );
            }
        }
        if Instant::now() >= deadline || !still_current() {
            return false;
        }
        thread::sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn prepare_defaultspack_guardian_in_background(
    app: AppHandle,
    config: AppConfig,
    panel_bootstrap_secret: String,
) {
    let Some(expected_generation) = capture_guardian_kernel_generation(&app) else {
        return;
    };
    let shutdown_flag = Arc::clone(&app.state::<ShutdownState>().inner().0);
    thread::spawn(move || {
        let still_current = |app: &AppHandle| {
            !shutdown_flag.load(Ordering::SeqCst)
                && guardian_kernel_generation_is_current(app, expected_generation)
        };
        if !still_current(&app) {
            info!(
                "Skipping stale Defaultspack guardian task for Kernel generation {expected_generation}"
            );
            return;
        }
        let runtime_ready = wait_for_authenticated_runtime_ready(
            config.kernel_port,
            &panel_bootstrap_secret,
            GUARDIAN_RUNTIME_READY_TIMEOUT,
            GUARDIAN_RUNTIME_READY_POLL_INTERVAL,
            || still_current(&app),
        );
        if !runtime_ready {
            if still_current(&app) {
                error!(
                    "Kernel did not report runtime readiness within {} s; Launcher-owned Defaultspack guardian was not prepared",
                    GUARDIAN_RUNTIME_READY_TIMEOUT.as_secs()
                );
            } else {
                info!(
                    "Skipping stale Defaultspack guardian task for Kernel generation {expected_generation}"
                );
            }
            return;
        }
        if let Err(error) = dock_registration::prepare_defaultspack_guardian_impl(&app, &config) {
            error!("Failed to prepare Launcher-owned Defaultspack guardian: {error:#}");
        }
    });
}

fn run_startup_sequence<StartKernel, WaitForHealthy, AuthorizePanel, RecoverConflict>(
    app_handle: Option<&AppHandle>,
    progress: &Arc<Mutex<String>>,
    mut start_kernel: StartKernel,
    mut wait_for_healthy: WaitForHealthy,
    mut authorize_panel: AuthorizePanel,
    mut recover_conflict: RecoverConflict,
) -> AnyResult<String>
where
    StartKernel: FnMut() -> AnyResult<()>,
    WaitForHealthy: FnMut() -> AnyResult<()>,
    AuthorizePanel: FnMut() -> AnyResult<String>,
    RecoverConflict: FnMut(StartupRecoveryStage) -> AnyResult<Option<String>>,
{
    let mut recovered_conflict = false;

    loop {
        update_setup_progress(
            app_handle,
            progress,
            if recovered_conflict {
                "Retrying Kernel startup after recovering a stale listener..."
            } else {
                "Starting Kernel..."
            },
        );

        start_kernel()?;

        update_setup_progress(app_handle, progress, "Waiting for Kernel...");
        if let Err(error) = wait_for_healthy() {
            if recovered_conflict {
                return Err(error);
            }

            if let Some(message) = recover_conflict(StartupRecoveryStage::HealthCheck)? {
                warn!("{message}");
                recovered_conflict = true;
                continue;
            }

            return Err(error);
        }

        update_setup_progress(app_handle, progress, "Authorizing panel session...");
        match authorize_panel() {
            Ok(code) => return Ok(code),
            Err(error) => {
                if recovered_conflict {
                    return Err(error);
                }

                if let Some(message) = recover_conflict(StartupRecoveryStage::Bootstrap)? {
                    warn!("{message}");
                    recovered_conflict = true;
                    continue;
                }

                return Err(error);
            }
        }
    }
}

fn start_kernel_and_bootstrap(
    app_handle: &AppHandle,
    km: &Arc<Mutex<KernelManager>>,
    port: u16,
    bootstrap_secret: &str,
    progress: &Arc<Mutex<String>>,
) -> AnyResult<String> {
    run_startup_sequence(
        Some(app_handle),
        progress,
        || {
            let mut kernel = km
                .lock()
                .map_err(|error| anyhow!("kernel manager lock poisoned: {error}"))?;
            kernel.start()?;
            Ok(())
        },
        || {
            health_check::wait_for_healthy(port, KERNEL_HEALTH_STARTUP_TIMEOUT_SECS)?;
            Ok(())
        },
        || request_managed_panel_code(km, port, bootstrap_secret),
        |_| {
            let mut kernel = km
                .lock()
                .map_err(|lock_error| anyhow!("kernel manager lock poisoned: {lock_error}"))?;
            kernel.recover_port_conflict()
        },
    )
}

fn startup_stage_name(stage: &Arc<Mutex<&'static str>>) -> &'static str {
    stage
        .lock()
        .map(|current| *current)
        .unwrap_or("unavailable")
}

fn record_startup_stage(stage: &Arc<Mutex<&'static str>>, next: &'static str) {
    if let Ok(mut current) = stage.lock() {
        *current = next;
    }
    // Keep this intentionally structural: startup logs must never include
    // broker tokens, approval tokens, connection payloads, or environment
    // values.
    info!("Viewer startup stage={next}");
}

#[cfg(any(debug_assertions, test))]
fn ascii_decimal_port(value: &str) -> Option<u16> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().filter(|port| *port != 0)
}

#[cfg(any(debug_assertions, test))]
fn is_clean_absolute_path(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path.components().all(|component| {
            matches!(
                component,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            ) || cfg!(windows) && matches!(component, std::path::Component::Prefix(_))
        })
}

#[cfg(any(debug_assertions, test))]
fn secure_debug_directory(path: &std::path::Path, expected_name: Option<&str>) -> bool {
    if !is_clean_absolute_path(path)
        || expected_name
            .is_some_and(|name| path.file_name().and_then(|part| part.to_str()) != Some(name))
    {
        return false;
    }
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    if path.canonicalize().ok().as_deref() != Some(path) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o777 != 0o700 {
            return false;
        }
    }
    true
}

#[cfg(all(any(debug_assertions, test), unix))]
fn debug_directories_have_same_owner(paths: &[&std::path::Path]) -> bool {
    use std::os::unix::fs::MetadataExt;

    unsafe extern "C" {
        fn geteuid() -> u32;
    }

    let mut owners = paths
        .iter()
        .filter_map(|path| fs::metadata(path).ok().map(|item| item.uid()));
    let Some(owner) = owners.next() else {
        return false;
    };
    // POSIX geteuid has no preconditions and does not dereference memory.
    let effective_user = unsafe { geteuid() };
    owner == effective_user && owners.all(|candidate| candidate == owner)
}

#[cfg(all(any(debug_assertions, test), not(unix)))]
fn debug_directories_have_same_owner(_paths: &[&std::path::Path]) -> bool {
    true
}

#[cfg(any(debug_assertions, test))]
fn valid_debug_instance_id(value: &str) -> bool {
    let Some(suffix) = value.strip_prefix("debug-") else {
        return false;
    };
    (3..=58).contains(&suffix.len())
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(any(debug_assertions, test))]
fn valid_launch_nonce(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(any(debug_assertions, test))]
struct DebugParallelInstanceEnvironment<'a> {
    debug_build: bool,
    instance_id: Option<&'a str>,
    user_data_root: Option<&'a str>,
    connection_path: Option<&'a str>,
    broker_port: Option<&'a str>,
    nonce: Option<&'a str>,
    defaultspack_isolation: Option<&'a str>,
    defaultspack_run_id: Option<&'a str>,
    defaultspack_nonce: Option<&'a str>,
    defaultspack_state_root: Option<&'a str>,
    defaultspack_http_port: Option<&'a str>,
    defaultspack_kernel_port: Option<&'a str>,
}

#[cfg(any(debug_assertions, test))]
fn debug_parallel_instance_policy_from_values(
    environment: DebugParallelInstanceEnvironment<'_>,
) -> Option<DebugParallelInstancePolicy> {
    if !environment.debug_build {
        return None;
    }

    let instance_id = environment.instance_id?;
    if !valid_debug_instance_id(instance_id) {
        return None;
    }

    let user_data_root = PathBuf::from(environment.user_data_root?);
    if !is_clean_absolute_path(&user_data_root)
        || user_data_root.file_name()?.to_str()? != "viewer_user_data"
    {
        return None;
    }

    let connection_path = PathBuf::from(environment.connection_path?);
    let expected_connection_path = user_data_root.join("host_broker").join("connection.json");
    if !is_clean_absolute_path(&connection_path) || connection_path != expected_connection_path {
        return None;
    }

    let broker_port = ascii_decimal_port(environment.broker_port?)?;
    if broker_port == DEFAULT_HOST_BROKER_PORT {
        return None;
    }

    let nonce = environment.nonce?;
    if !valid_launch_nonce(nonce) {
        return None;
    }

    if environment.defaultspack_isolation? != "1"
        || environment.defaultspack_run_id? != instance_id
        || environment.defaultspack_nonce? != nonce
    {
        return None;
    }
    let supervisor_root = user_data_root.parent()?.to_path_buf();
    let defaultspack_state_root = PathBuf::from(environment.defaultspack_state_root?);
    let expected_state_root = supervisor_root.join("defaultspack_state");
    if !is_clean_absolute_path(&defaultspack_state_root)
        || defaultspack_state_root != expected_state_root
        || !secure_debug_directory(&supervisor_root, None)
        || !secure_debug_directory(&user_data_root, Some("viewer_user_data"))
        || !secure_debug_directory(&defaultspack_state_root, Some("defaultspack_state"))
        || !debug_directories_have_same_owner(&[
            &supervisor_root,
            &user_data_root,
            &defaultspack_state_root,
        ])
    {
        return None;
    }
    let defaultspack_http_port = ascii_decimal_port(environment.defaultspack_http_port?)?;
    let kernel_port = ascii_decimal_port(environment.defaultspack_kernel_port?)?;
    if defaultspack_http_port == DEFAULTSPACK_RESERVED_PORT
        || kernel_port == 8765
        || defaultspack_http_port == kernel_port
        || defaultspack_http_port == broker_port
        || kernel_port == broker_port
    {
        return None;
    }

    Some(DebugParallelInstancePolicy {
        supervisor_root,
        user_data_root,
        defaultspack_state_root,
        broker_port,
        defaultspack_http_port,
        kernel_port,
    })
}

#[cfg(debug_assertions)]
fn debug_parallel_instance_policy_from_env() -> Option<DebugParallelInstancePolicy> {
    debug_parallel_instance_policy_from_values(DebugParallelInstanceEnvironment {
        debug_build: true,
        instance_id: std::env::var(DEBUG_INSTANCE_ID_ENV).ok().as_deref(),
        user_data_root: std::env::var(DEBUG_USER_DATA_ROOT_ENV).ok().as_deref(),
        connection_path: std::env::var(HOST_BROKER_CONNECTION_ENV).ok().as_deref(),
        broker_port: std::env::var(HOST_BROKER_PORT_ENV).ok().as_deref(),
        nonce: std::env::var(HOST_BROKER_INSTANCE_NONCE_ENV)
            .ok()
            .as_deref(),
        defaultspack_isolation: std::env::var(DEFAULTSPACK_DEBUG_ISOLATION_ENV)
            .ok()
            .as_deref(),
        defaultspack_run_id: std::env::var(DEFAULTSPACK_DEBUG_RUN_ID_ENV).ok().as_deref(),
        defaultspack_nonce: std::env::var(DEFAULTSPACK_DEBUG_LAUNCH_NONCE_ENV)
            .ok()
            .as_deref(),
        defaultspack_state_root: std::env::var(DEFAULTSPACK_DEBUG_STATE_ROOT_ENV)
            .ok()
            .as_deref(),
        defaultspack_http_port: std::env::var(DEFAULTSPACK_DEBUG_HTTP_PORT_ENV)
            .ok()
            .as_deref(),
        defaultspack_kernel_port: std::env::var(DEFAULTSPACK_DEBUG_KERNEL_PORT_ENV)
            .ok()
            .as_deref(),
    })
}

#[cfg(debug_assertions)]
pub(crate) fn debug_defaultspack_ports_from_env() -> Option<(u16, u16)> {
    debug_parallel_instance_policy_from_env()
        .map(|policy| (policy.defaultspack_http_port, policy.kernel_port))
}

#[cfg(debug_assertions)]
pub(crate) fn debug_defaultspack_approval_secret_path_from_env() -> Option<PathBuf> {
    debug_parallel_instance_policy_from_env().map(|policy| {
        policy
            .defaultspack_state_root
            .join("approval")
            .join("approval_runtime_secret")
    })
}

#[cfg(not(debug_assertions))]
pub(crate) fn debug_defaultspack_approval_secret_path_from_env() -> Option<PathBuf> {
    None
}

#[cfg(not(debug_assertions))]
pub(crate) fn debug_defaultspack_ports_from_env() -> Option<(u16, u16)> {
    None
}

pub fn run() {
    #[cfg(feature = "core-host")]
    core_host::run();
    #[cfg(not(feature = "core-host"))]
    {
        let context = tauri::generate_context!();
        if context.config().identifier == shell_handoff::SHELL_BUNDLE_IDENTIFIER {
            shell_runtime::run(context);
            return;
        }
        run_launcher(context);
    }
}

fn run_launcher(context: tauri::Context<tauri::Wry>) {
    #[cfg(unix)]
    let shutdown_signals = block_process_shutdown_signals();
    env_logger::init();
    let app_identifier = context.config().identifier.clone();

    #[cfg(debug_assertions)]
    let continuation_parallel = debug_parallel_instance_policy_from_env().is_some();
    #[cfg(not(debug_assertions))]
    let continuation_parallel = false;
    if let Err(error) = development_owner_startup::preflight_requested_mode(
        &app_identifier, continuation_parallel,
    ) {
        eprintln!("Tobkiri Launcher could not continue the existing Host: {error:#}");
        std::process::exit(1);
    }

    #[cfg(debug_assertions)]
    let debug_parallel_instance = debug_parallel_instance_policy_from_env().and_then(|policy| {
        match prepare_debug_cache_environment(&policy) {
            Ok(environment) => {
                for (key, path) in environment {
                    std::env::set_var(key, path);
                }
                Some(policy)
            }
            Err(error) => {
                error!("Viewer debug parallel-instance cache isolation was rejected: {error:#}");
                None
            }
        }
    });
    #[cfg(debug_assertions)]
    let debug_writable_roots = debug_parallel_instance.as_ref().map(|policy| {
        (
            policy.supervisor_root.clone(),
            policy.user_data_root.clone(),
        )
    });
    #[cfg(not(debug_assertions))]
    let debug_writable_roots: Option<(PathBuf, PathBuf)> = None;
    let startup_stage = Arc::new(Mutex::new("builder"));

    let allowed_navigation_ports =
        Arc::new(Mutex::new(navigation_ports_with_tauri_dev_server(vec![
            8765,
        ])));
    let allowed_navigation_ports_for_plugin = Arc::clone(&allowed_navigation_ports);

    #[cfg(debug_assertions)]
    let builder = if let Some(policy) = debug_parallel_instance.as_ref() {
        // The policy is validated above, is debug-only, and carries no
        // authorization. Production/release continues to register the plugin
        // unconditionally.
        info!(
            "Viewer debug parallel-instance mode enabled for isolated ports broker={}, defaultspack={}, kernel={}",
            policy.broker_port, policy.defaultspack_http_port, policy.kernel_port
        );
        tauri::Builder::default()
    } else {
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            handle_duplicate_launcher_args(app, args);
        }))
    };
    #[cfg(not(debug_assertions))]
    let builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            handle_duplicate_launcher_args(app, args);
        }));

    record_startup_stage(&startup_stage, "builder_configured");
    let build_startup_stage = Arc::clone(&startup_stage);
    let setup_context = LauncherSetupContext {
        app_identifier,
        startup_stage: Arc::clone(&startup_stage),
        allowed_navigation_ports: Arc::clone(&allowed_navigation_ports),
        debug_writable_roots,
        #[cfg(debug_assertions)]
        debug_parallel_instance,
    };

    let app = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("nav-guard")
                .on_navigation(move |webview, url| {
                    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
                    if let Some(allowed) = webview
                        .app_handle()
                        .try_state::<native_core_approval::NativeCoreApprovals>()
                        .and_then(|state| state.permits_navigation(webview.label(), url))
                    {
                        return allowed;
                    }
                    let scheme = url.scheme();
                    let host = url.host_str().unwrap_or("");
                    let port = url.port_or_known_default();
                    let allowed_ports = allowed_navigation_ports_for_plugin
                        .lock()
                        .map(|ports| ports.clone())
                        .unwrap_or_default();
                    let allowed = navigation_is_allowed(scheme, host, port, &allowed_ports);

                    if !allowed {
                        log::warn!("Blocked navigation to: {url}");
                    }
                    #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
                    if allowed && webview.label() == "main" {
                        schedule_setup_review_retirement(webview.app_handle());
                    }
                    #[cfg(not(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review")))]
                    let _ = webview;
                    allowed
                })
                .build(),
        )
        .setup(move |app| {
            // Tauri runs this hook inside the event loop's `Ready` callback
            // and turns a returned `Err` into `panic!("Failed to setup app")`.
            // That callback cannot unwind across the macOS runtime FFI
            // boundary, so a setup `Err` aborts the process (SIGABRT) before
            // the `.build()` error handling below ever runs. Keep the hook
            // infallible: surface recoverable init failures and exit cleanly
            // instead of returning `Err`.
            if let Err(error) = launcher_setup(app, &setup_context) {
                exit_after_setup_failure(app, &setup_context, &error);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
            if window.label() == "main" {
                if let (Some(mtm), Some(state)) = (
                    objc2::MainThreadMarker::new(),
                    window.app_handle().try_state::<SetupReviewWindowState>(),
                ) {
                    match event {
                        tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                            state.retire(mtm);
                        }
                        tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(_) => state.refresh(mtm),
                        _ => {}
                    }
                }
            }
            if browser_access_lifecycle::controlled_label(window.label())
                && matches!(
                    event,
                    tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed
                )
            {
                if let Some(config) = window.app_handle().try_state::<AppConfig>() {
                    browser_access::close_window(window.app_handle(), config.inner(), window.label());
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if should_send_to_background_on_close(window.label()) {
                    api.prevent_close();
                    if let Err(error) = send_app_to_background(window.app_handle()) {
                        error!("Failed to send app to background: {error}");
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            browser_access::browser_access_context,
            browser_access::browser_access_decide,
            get_setup_progress,
            debug_approval_status,
            arm_debug_approval,
            revoke_debug_approval,
            restart_kernel,
            reauthorize_panel_session,
            native_setup_commands::native_setup_route,
            native_setup_commands::native_setup_listing,
            native_setup_commands::native_setup_runtime_ready,
            native_setup_commands::start_native_setup_review,
            open_external_url,
            check_launcher_update,
            open_launcher_update_release,
            signed_pack_admission_status,
            admit_signed_pack_from_folder,
            onboard_signed_pack_from_folder,
            development_host_handover::handover_previous_development_host,
            development_host_handover::recover_development_host_handover,
            close_current_window,
            open_authority_approval_window,
            open_ambient_trigger_window,
            open_finger_recording_window,
            launch_active_presentation_from_auxiliary,
            open_defaults_console_window,
            open_host_permissions_window,
            authority_approval_context,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            native_core_approval::core_approval_read,
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            native_core_approval::core_approval_answer,
            send_to_background,
            show_app_window,
            get_background_control_status,
            desktop_system_info::get_desktop_system_info,
            desktop_system_info::get_host_permission_status,
            desktop_system_info::open_host_permission_settings,
            dock_registration::register_defaultspack_dock,
            dock_registration::launch_defaultspack_desktop,
            presentation::get_presentation_catalog,
            presentation::select_presentation,
            presentation::launch_selected_presentation
        ])
        .build(context);

    let app = match app {
        Ok(app) => app,
        Err(_) => {
            // Do not convert a setup/build failure into a duplicate-instance
            // success. The single-instance plugin itself retains its documented
            // exit(0) behavior for normal duplicate launches.
            error!(
                "Viewer startup failed at stage={}; exiting nonzero",
                startup_stage_name(&build_startup_stage)
            );
            std::process::exit(1);
        }
    };

    #[cfg(unix)]
    if let Some(set) = shutdown_signals {
        spawn_signal_shutdown_watcher(app.handle(), set);
    }

    record_startup_stage(&startup_stage, "running");
    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = &event {
            #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
            schedule_setup_review_retirement(app_handle);
            let shutdown_requested = app_handle
                .state::<ShutdownState>()
                .inner()
                .0
                .load(Ordering::SeqCst);
            if !shutdown_requested {
                api.prevent_exit();
                request_app_exit(app_handle);
            } else {
                let shutdown = app_handle.state::<ShutdownState>();
                let (outcome, _) = &*shutdown.inner().1;
                if outcome
                    .lock()
                    .map(|value| *value == ShutdownOutcome::Pending)
                    .unwrap_or(false)
                {
                    // An already claimed normal exit still waits for cleanup.
                    api.prevent_exit();
                }
            }
        }

        if matches!(&event, tauri::RunEvent::Exit) {
            // `request_app_exit` performs the bounded runtime stop before it
            // asks Tauri to exit.  Do not run the same stop again from the
            // resulting `Exit` event: a second stop can contend on the
            // Kernel lock and extend the measured process lifetime.  The
            // event still owns the fallback path for exits that arrive
            // without an earlier `ExitRequested` callback.
            let shutdown_state = app_handle.state::<ShutdownState>();
            let shutdown_flag = &shutdown_state.inner().0;
            if claim_shutdown(shutdown_flag) {
                let defaultspack = app_handle.state::<Arc<DefaultspackManager>>();
                let kernel_manager = app_handle.state::<Arc<Mutex<KernelManager>>>();
                let closed = stop_managed_runtimes_bounded(
                    Some(Arc::clone(defaultspack.inner())),
                    Some(Arc::clone(kernel_manager.inner())),
                    native_runtime_for_shutdown(app_handle),
                );
                finish_shutdown(&shutdown_state.inner().1, closed);
                if !closed {
                    std::process::exit(1);
                }
            } else {
                // An earlier exit path claimed shutdown but its bounded
                // cleanup may still be running; let it finish before the
                // process ends beneath the in-flight stop.
                if wait_for_shutdown_completion(&shutdown_state.inner().1)
                    != ShutdownOutcome::Closed
                {
                    std::process::exit(1);
                }
            }
        }

        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } = &event
        {
            if let Err(error) = show_primary_window(app_handle) {
                warn!("Failed to reopen primary window: {error}");
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app_handle, event);
        }
    });
}

/// Inputs captured by the launcher `setup` hook.
///
/// The fallible setup body lives in [`launcher_setup`] so recoverable init
/// failures can be surfaced and turned into a clean nonzero exit; the Tauri
/// hook itself must never return `Err` (see [`exit_after_setup_failure`]).
struct LauncherSetupContext {
    app_identifier: String,
    startup_stage: Arc<Mutex<&'static str>>,
    allowed_navigation_ports: Arc<Mutex<Vec<u16>>>,
    debug_writable_roots: Option<(PathBuf, PathBuf)>,
    #[cfg(debug_assertions)]
    debug_parallel_instance: Option<DebugParallelInstancePolicy>,
}

/// Surfaces a [`launcher_setup`] failure and exits the process nonzero.
///
/// `std::process::exit` performs no unwinding, so calling it inside the
/// event-loop `Ready` callback is safe — unlike returning `Err`, which Tauri
/// turns into a panic that aborts across the macOS FFI boundary.
fn exit_after_setup_failure(
    app: &mut tauri::App,
    ctx: &LauncherSetupContext,
    error: &anyhow::Error,
) -> ! {
    error!(
        "Viewer startup failed at stage={}: {error:#}; exiting nonzero",
        startup_stage_name(&ctx.startup_stage)
    );
    eprintln!("Tobkiri Launcher could not start: {error:#}");
    // The background bootstrap thread may already have spawned managed
    // children before the late setup step failed; stop whichever runtime
    // state was registered so they cannot outlive the process.
    let defaultspack = app.try_state::<Arc<DefaultspackManager>>();
    let kernel_manager = app.try_state::<Arc<Mutex<KernelManager>>>();
    let native = native_runtime_for_shutdown(app.handle());
    let shutdown = app.try_state::<ShutdownState>();
    if let Some(shutdown) = &shutdown {
        let _ = claim_shutdown(&shutdown.inner().0);
    }
    if defaultspack.is_some() || kernel_manager.is_some() || native.is_some() {
        let closed = stop_managed_runtimes_bounded(
            defaultspack.map(|state| Arc::clone(state.inner())),
            kernel_manager.map(|state| Arc::clone(state.inner())),
            native,
        );
        if let Some(shutdown) = shutdown {
            finish_shutdown(&shutdown.inner().1, closed);
        }
    }
    std::process::exit(1);
}

/// Runs the fallible portion of the launcher `setup` hook.
///
/// Every `Err` is recoverable startup failure (paths, config, host broker
/// bind, tray); the caller surfaces it and exits cleanly instead of letting
/// it unwind through Tauri's event-loop callback.
fn launcher_setup(app: &mut tauri::App, ctx: &LauncherSetupContext) -> AnyResult<()> {
    record_startup_stage(&ctx.startup_stage, "setup_entered");
    std::env::set_var("TOBKIRI_LAUNCHER_APP_IDENTIFIER", &ctx.app_identifier);
    record_startup_stage(&ctx.startup_stage, "resolving_app_paths");
    let resource_dir = match app.path().resource_dir() {
        Ok(resource_dir) => resource_dir,
        Err(error) => bundled_resource_dir_fallback()
            .ok_or_else(|| anyhow!("failed to resolve resource_dir: {error}"))?,
    };
    let app_data_dir = app
        .path()
        .app_data_dir()
        .context("failed to resolve app_data_dir")?;
    let app_data_dir =
        ci_e2e_app_data::resolve_app_data_dir_from_env(&ctx.app_identifier, &app_data_dir)?;
    record_startup_stage(&ctx.startup_stage, "building_config");
    let mut config = AppConfig::detect_for_tauri(resource_dir, app_data_dir)
        .context("failed to build AppConfig")?;
    if let Some((supervisor_root, user_data_root)) = ctx.debug_writable_roots.as_ref() {
        config.isolate_writable_state(supervisor_root, user_data_root.clone());
    }

    record_startup_stage(&ctx.startup_stage, "reviewing_existing_development_owner");
    if let Some(lease) = development_owner_startup::resolve_before_state_writes(
        &mut config, &ctx.app_identifier, ctx.debug_writable_roots.is_some(),
    )? {
        // Retain the Native-selected URLs, path handles and ownership guard
        // until this Launcher and its managed children have shut down.
        app.manage(lease);
    }

    record_startup_stage(&ctx.startup_stage, "creating_state_directories");
    std::fs::create_dir_all(&config.log_dir).ok();
    std::fs::create_dir_all(&config.user_data_dir).ok();
    std::fs::create_dir_all(config.host_broker_dir()).ok();
    sealed_python::sweep_stale_macos_snapshots();

    let progress = SetupProgress(Arc::new(Mutex::new("Initializing...".to_string())));
    let progress_arc = progress.0.clone();
    app.manage(browser_access::Coordinator::default());
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    app.manage(native_core_approval::NativeCoreApprovals::default());
    app.manage(progress);
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    app.manage(ShutdownState(
        Arc::clone(&shutdown_flag),
        Arc::new((Mutex::new(ShutdownOutcome::Pending), Condvar::new())),
    ));

    record_startup_stage(&ctx.startup_stage, "loading_panel_bootstrap_secret");
    let panel_bootstrap_secret = load_or_create_panel_bootstrap_secret(&config)
        .context("failed to load persisted panel bootstrap secret")?;
    let debug_approval = Arc::new(DebugApprovalManager::new(
        config.log_dir.join("debug-approval-audit.jsonl"),
    ));
    record_startup_stage(&ctx.startup_stage, "starting_host_broker");
    let host_broker =
        HostBrokerRuntime::start(&config, Arc::clone(&debug_approval), app.handle().clone())
            .context("failed to start Viewer host broker")?;
    config.host_broker_contract = host_broker.host_contract_values()?;
    let broker_attestation = host_broker.attestation_identity();
    record_startup_stage(&ctx.startup_stage, "host_broker_running");
    app.manage(host_broker.clone());
    app.manage(broker_attestation.clone());
    app.manage(Arc::clone(&debug_approval));
    #[cfg(debug_assertions)]
    if let Some(policy) = ctx.debug_parallel_instance.as_ref() {
        // A complete debug policy binds every run to an exact reserved
        // kernel port.  Do not scan/reuse another Viewer's kernel.
        config.kernel_port = policy.kernel_port;
    } else {
        config.kernel_port = resolve_available_kernel_port(&config, &panel_bootstrap_secret);
    }
    #[cfg(not(debug_assertions))]
    {
        config.kernel_port = resolve_available_kernel_port(&config, &panel_bootstrap_secret);
    }
    set_allowed_navigation_ports(
        &ctx.allowed_navigation_ports,
        navigation_ports_with_tauri_dev_server(vec![
            config.kernel_port,
            #[cfg(debug_assertions)]
            ctx.debug_parallel_instance
                .as_ref()
                .map(|policy| policy.defaultspack_http_port)
                .unwrap_or(DEFAULTSPACK_RESERVED_PORT),
            #[cfg(not(debug_assertions))]
            DEFAULTSPACK_RESERVED_PORT,
        ]),
    );
    app.manage(AllowedNavigationPorts(Arc::clone(
        &ctx.allowed_navigation_ports,
    )));
    #[cfg(feature = "native-harness-bootstrap")]
    let native_runtime =
        native_harness_bootstrap::NativeRuntimeState::new(Arc::clone(&shutdown_flag));
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    let native_runtime = {
        let mut runtime = native_runtime;
        if kernel_manager::native_first_setup_enabled(&config)
            && native_harness_bootstrap::registry_pack_receipt_bound()
        {
            match native_provider_prepare_service::ProviderPrepareService::start(app.handle().clone())
            {
                Ok((service, endpoint)) => {
                    runtime.attach_provider_socket(service)?;
                    config.native_provider_prepare_endpoint = Some(endpoint);
                }
                Err(_) => log::warn!("native Provider preparation socket is unavailable"),
            }
        }
        runtime
    };
    let km = Arc::new(Mutex::new(KernelManager::new(
        &config,
        panel_bootstrap_secret.clone(),
    )));
    let km_for_thread = km.clone();
    let km_for_monitor = km.clone();
    app.manage(km);

    let defaultspack_manager = Arc::new(DefaultspackManager::new(
        config.clone(),
        Arc::clone(&shutdown_flag),
        broker_attestation,
        Arc::clone(&debug_approval),
    ));
    let defaultspack_manager_for_monitor = Arc::clone(&defaultspack_manager);
    app.manage(defaultspack_manager);

    #[cfg(all(unix, any(debug_assertions, tobkiri_ci_e2e_artifact)))]
    if let Some(socket_path) = maybe_start_packvm_acceptance_adapter(
        &ctx.app_identifier,
        &config,
        &panel_bootstrap_secret,
    )? {
        info!(
            "PackVM acceptance adapter is waiting for an explicit QA request at {}",
            socket_path.display()
        );
    }
    app.manage(config.clone());
    #[cfg(feature = "native-harness-bootstrap")]
    app.manage(native_runtime);
    #[cfg(all(target_os = "macos", feature = "native-harness-bootstrap", feature = "native-setup-review"))]
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        app.manage(SetupReviewWindowState::new(mtm));
    }

    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
    }

    let handle = app.handle().clone();
    let monitor_handle = app.handle().clone();
    let port = config.kernel_port;

    #[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
    maybe_spawn_authority_approval_smoke_window(app.handle().clone());

    spawn_kernel_exit_monitor(
        monitor_handle,
        config.clone(),
        km_for_monitor,
        Arc::clone(&app.state::<ShutdownState>().inner().0),
        panel_bootstrap_secret.clone(),
    );
    DefaultspackManager::spawn_exit_monitor(
        defaultspack_manager_for_monitor,
        app.handle().clone(),
    );

    std::thread::spawn(move || {
        // --- Fast path: existing authenticated kernel ---
        update_setup_progress(
            Some(&handle),
            &progress_arc,
            "Checking for existing session...",
        );
        if let Ok(true) = health_check::check_authenticated_health(port, &panel_bootstrap_secret) {
            #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
            if kernel_manager::native_first_setup_enabled(&config) {
                match defaultspack_authority::has_verified_active_profile(&config) {
                    Ok(true) => {}
                    Ok(false) => {
                        update_setup_progress(Some(&handle), &progress_arc,
                            "Close the existing Tobkiri Launcher session before starting Setup.");
                        return;
                    }
                    Err(error) => {
                        let msg = startup_failure_message("Setup authority check", &error, &config);
                        error!("{msg}");
                        update_setup_progress(Some(&handle), &progress_arc, &msg);
                        return;
                    }
                }
            }
            info!("Existing authenticated kernel detected on port {port}, attempting fast-path bootstrap...");
            match request_panel_bootstrap_code_with_retry(port, &panel_bootstrap_secret) {
                Ok(panel_code) => {
                    update_setup_progress(Some(&handle), &progress_arc, "Ready");
                    if let Some(win) = handle.get_webview_window("main") {
                        if let Err(e) =
                            navigate_and_show_window_to_panel_session(&win, port, &panel_code)
                        {
                            error!("Failed to navigate to panel: {e}");
                        }
                    }
                    prepare_defaultspack_guardian_in_background(
                        handle.clone(),
                        config.clone(),
                        panel_bootstrap_secret.clone(),
                    );
                    // Delayed background update check.
                    run_delayed_update_check();
                    return;
                }
                Err(e) => {
                    info!("Fast-path bootstrap failed: {e}, falling back to normal startup");
                }
            }
        }

        // --- Normal startup sequence ---
        update_setup_progress(
            Some(&handle),
            &progress_arc,
            "Checking Python environment...",
        );
        if let Err(e) = python_env::ensure_python_env_with_progress(&config, |message| {
            update_setup_progress(Some(&handle), &progress_arc, message);
        }) {
            let msg = startup_failure_message("Python setup", &e, &config);
            error!("{msg}");
            update_setup_progress(Some(&handle), &progress_arc, &msg);
            return;
        }

        let panel_code = match start_kernel_and_bootstrap(
            &handle,
            &km_for_thread,
            port,
            &panel_bootstrap_secret,
            &progress_arc,
        ) {
            Ok(code) => code,
            Err(e) => {
                let msg = startup_failure_message("Tobkiri Launcher startup", &e, &config);
                error!("{msg}");
                update_setup_progress(Some(&handle), &progress_arc, &msg);
                return;
            }
        };

        update_setup_progress(Some(&handle), &progress_arc, "Ready");

        if let Some(win) = handle.get_webview_window("main") {
            if let Err(e) = navigate_and_show_window_to_panel_session(&win, port, &panel_code) {
                error!("Failed to navigate to panel: {e}");
            }
        }

        prepare_defaultspack_guardian_in_background(
            handle.clone(),
            config.clone(),
            panel_bootstrap_secret.clone(),
        );

        // Delayed background update check.
        run_delayed_update_check();
    });

    record_startup_stage(&ctx.startup_stage, "setting_up_tray");
    tray::setup_tray(app).map_err(|error| anyhow!("failed to set up system tray: {error}"))?;
    record_startup_stage(&ctx.startup_stage, "setup_complete");

    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn packvm_acceptance_uses_the_executable_pack_artifact_identity() {
        let expected = format!("sha256:{}", "a".repeat(64));
        let pack = serde_json::json!({
            "artifact_digest": format!("sha256:{}", "b".repeat(64)),
            "pack_artifact_digest": expected,
        });

        assert!(super::acceptance_pack_matches_exact_artifact(
            &pack,
            pack["pack_artifact_digest"].as_str().unwrap(),
        ));
        assert!(!super::acceptance_pack_matches_exact_artifact(
            &pack,
            pack["artifact_digest"].as_str().unwrap(),
        ));
    }

    #[test]
    fn shutdown_claim_is_single_use() {
        let shutdown_flag = std::sync::atomic::AtomicBool::new(false);

        assert!(super::claim_shutdown(&shutdown_flag));
        assert!(!super::claim_shutdown(&shutdown_flag));
    }

    #[test]
    fn forced_shutdown_is_distinct_and_cannot_be_promoted_by_a_late_success() {
        let completion = Arc::new((Mutex::new(ShutdownOutcome::Pending), Condvar::new()));
        finish_shutdown(&completion, false);
        assert_eq!(
            wait_for_shutdown_completion(&completion),
            ShutdownOutcome::Forced
        );
        finish_shutdown(&completion, true);
        assert_eq!(
            wait_for_shutdown_completion(&completion),
            ShutdownOutcome::Forced
        );
    }

    #[test]
    fn actual_managed_kernel_lock_failure_is_not_closed_success() {
        let kernel = Arc::new(Mutex::new(KernelManager::new(
            &test_config(),
            "shutdown-test".into(),
        )));
        let worker = kernel.clone();
        assert!(std::thread::spawn(move || {
            let _guard = worker.lock().unwrap();
            panic!("supplied managed kernel lock failure");
        })
        .join()
        .is_err());
        assert!(!stop_managed_runtimes(
            None,
            Some(kernel.as_ref()),
            None,
            Instant::now() + Duration::from_secs(1)
        ));
    }

    #[cfg(feature = "native-harness-bootstrap")]
    #[test]
    fn actual_shutdown_coordinator_closes_cold_native_state_idempotently() {
        let native =
            native_harness_bootstrap::NativeRuntimeState::new(Arc::new(AtomicBool::new(true)));
        assert!(stop_managed_runtimes_bounded(
            None,
            None,
            Some(native.clone())
        ));
        native.stop_until(Instant::now()).unwrap();
        let completion = Arc::new((Mutex::new(ShutdownOutcome::Pending), Condvar::new()));
        finish_shutdown(&completion, true);
        assert_eq!(
            wait_for_shutdown_completion(&completion),
            ShutdownOutcome::Closed
        );
    }

    #[test]
    fn panel_bootstrap_waits_through_kernel_replacement() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for attempt in 0..=10 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                assert!(request.starts_with("post /api/panel/auth/bootstrap "));
                assert!(request.contains("x-rumi-desktop-bootstrap: test-bootstrap-secret"));
                let (status, body) = if attempt < 10 {
                    ("503 Service Unavailable", "{}")
                } else {
                    (
                        "200 OK",
                        r#"{"success":true,"data":{"code":"replacement-code"}}"#,
                    )
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        assert_eq!(
            super::request_panel_bootstrap_code_with_retry(port, "test-bootstrap-secret").unwrap(),
            "replacement-code"
        );
        server.join().unwrap();
    }

    #[test]
    fn expired_shared_bootstrap_budget_sends_no_request() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(super::request_panel_bootstrap_code_with_retry_until(
            port,
            "test-bootstrap-secret",
            std::time::Instant::now(),
        )
        .is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_config() -> AppConfig {
        AppConfig::detect_for_tauri(
            PathBuf::from("/tmp/test_resource"),
            PathBuf::from("/tmp/test_appdata"),
        )
        .unwrap()
    }

    struct DebugPolicyFixture {
        supervisor: PathBuf,
        user_data: PathBuf,
        connection: PathBuf,
        defaultspack_state: PathBuf,
    }

    impl DebugPolicyFixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let supervisor = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "rumi-viewer-policy-{}-{unique}",
                std::process::id()
            ));
            let user_data = supervisor.join("viewer_user_data");
            let connection = user_data.join("host_broker").join("connection.json");
            let defaultspack_state = supervisor.join("defaultspack_state");
            fs::create_dir(&supervisor).unwrap();
            fs::create_dir(&user_data).unwrap();
            fs::create_dir(&defaultspack_state).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                for path in [&supervisor, &user_data, &defaultspack_state] {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
                }
            }
            Self {
                supervisor,
                user_data,
                connection,
                defaultspack_state,
            }
        }

        fn path_text(path: &std::path::Path) -> &str {
            path.to_str().unwrap()
        }

        fn viewer_values(&self) -> (&'static str, &str, &str, &'static str, &'static str) {
            (
                "debug-viewer-smoke-12345",
                Self::path_text(&self.user_data),
                Self::path_text(&self.connection),
                "18770",
                "debug_nonce_0123456789",
            )
        }

        fn defaultspack_values(
            &self,
        ) -> (
            &'static str,
            &'static str,
            &'static str,
            &str,
            &'static str,
            &'static str,
        ) {
            (
                "1",
                "debug-viewer-smoke-12345",
                "debug_nonce_0123456789",
                Self::path_text(&self.defaultspack_state),
                "18771",
                "18772",
            )
        }
    }

    impl Drop for DebugPolicyFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.supervisor);
        }
    }

    fn valid_debug_parallel_policy_values(
        fixture: &DebugPolicyFixture,
    ) -> (&'static str, &str, &str, &'static str, &'static str) {
        fixture.viewer_values()
    }

    fn valid_debug_defaultspack_policy_values(
        fixture: &DebugPolicyFixture,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        &str,
        &'static str,
        &'static str,
    ) {
        fixture.defaultspack_values()
    }

    macro_rules! debug_policy {
        (
            $debug_build:expr, $instance_id:expr, $user_data_root:expr,
            $connection_path:expr, $broker_port:expr, $nonce:expr,
            $defaultspack_isolation:expr, $defaultspack_run_id:expr,
            $defaultspack_nonce:expr, $defaultspack_state_root:expr,
            $defaultspack_http_port:expr, $defaultspack_kernel_port:expr $(,)?
        ) => {
            debug_parallel_instance_policy_from_values(DebugParallelInstanceEnvironment {
                debug_build: $debug_build,
                instance_id: $instance_id,
                user_data_root: $user_data_root,
                connection_path: $connection_path,
                broker_port: $broker_port,
                nonce: $nonce,
                defaultspack_isolation: $defaultspack_isolation,
                defaultspack_run_id: $defaultspack_run_id,
                defaultspack_nonce: $defaultspack_nonce,
                defaultspack_state_root: $defaultspack_state_root,
                defaultspack_http_port: $defaultspack_http_port,
                defaultspack_kernel_port: $defaultspack_kernel_port,
            })
        };
    }

    #[test]
    fn debug_parallel_instance_requires_every_isolation_precondition() {
        let fixture = DebugPolicyFixture::new();
        let (id, root, connection, port, nonce) = valid_debug_parallel_policy_values(&fixture);
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            valid_debug_defaultspack_policy_values(&fixture);
        let policy = debug_policy!(
            true,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .expect("fully isolated debug launch should be eligible");
        assert_eq!(policy.supervisor_root, fixture.supervisor);
        assert_eq!(policy.user_data_root, PathBuf::from(root));
        assert_eq!(policy.broker_port, 18770);
        assert_eq!(policy.defaultspack_http_port, 18771);
        assert_eq!(policy.kernel_port, 18772);

        for missing in 0..11 {
            let mut values = [
                Some(id),
                Some(root),
                Some(connection),
                Some(port),
                Some(nonce),
                Some(isolation),
                Some(run_id),
                Some(defaultspack_nonce),
                Some(state_root),
                Some(http_port),
                Some(kernel_port),
            ];
            values[missing] = None;
            assert!(
                debug_policy!(
                    true, values[0], values[1], values[2], values[3], values[4], values[5],
                    values[6], values[7], values[8], values[9], values[10]
                )
                .is_none(),
                "missing precondition {missing} must retain single-instance"
            );
        }
    }

    #[test]
    fn debug_parallel_instance_rejects_malformed_or_shared_inputs() {
        let fixture = DebugPolicyFixture::new();
        let (id, root, connection, _port, nonce) = valid_debug_parallel_policy_values(&fixture);
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            valid_debug_defaultspack_policy_values(&fixture);
        for bad_id in ["viewer-smoke", "debug-x", "debug-has space"] {
            assert!(debug_policy!(
                true,
                Some(bad_id),
                Some(root),
                Some(connection),
                Some("18770"),
                Some(nonce),
                Some(isolation),
                Some(run_id),
                Some(defaultspack_nonce),
                Some(state_root),
                Some(http_port),
                Some(kernel_port),
            )
            .is_none());
        }
        for bad_port in ["8770", "0", " 18770", "18770 ", "65536"] {
            assert!(
                debug_policy!(
                    true,
                    Some(id),
                    Some(root),
                    Some(connection),
                    Some(bad_port),
                    Some(nonce),
                    Some(isolation),
                    Some(run_id),
                    Some(defaultspack_nonce),
                    Some(state_root),
                    Some(http_port),
                    Some(kernel_port),
                )
                .is_none(),
                "{bad_port:?} must retain single-instance"
            );
        }
        assert!(debug_policy!(
            true,
            Some(id),
            Some(root),
            Some("/tmp/not-the-run/host_broker/connection.json"),
            Some("18770"),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .is_none());
        assert!(debug_policy!(
            true,
            Some(id),
            Some("relative-root"),
            Some(connection),
            Some("18770"),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn debug_parallel_instance_rejects_symlinked_or_permissive_supervisor() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let fixture = DebugPolicyFixture::new();
        let alias = fixture.supervisor.with_file_name(format!(
            "{}-alias",
            fixture.supervisor.file_name().unwrap().to_string_lossy()
        ));
        symlink(&fixture.supervisor, &alias).unwrap();
        let alias_user_data = alias.join("viewer_user_data");
        let alias_connection = alias_user_data.join("host_broker").join("connection.json");
        let alias_state = alias.join("defaultspack_state");
        assert!(debug_policy!(
            true,
            Some("debug-viewer-smoke-12345"),
            alias_user_data.to_str(),
            alias_connection.to_str(),
            Some("18770"),
            Some("debug_nonce_0123456789"),
            Some("1"),
            Some("debug-viewer-smoke-12345"),
            Some("debug_nonce_0123456789"),
            alias_state.to_str(),
            Some("18771"),
            Some("18772"),
        )
        .is_none());
        fs::remove_file(&alias).unwrap();

        fs::set_permissions(&fixture.supervisor, fs::Permissions::from_mode(0o755)).unwrap();
        let (id, root, connection, port, nonce) = fixture.viewer_values();
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            fixture.defaultspack_values();
        assert!(debug_policy!(
            true,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .is_none());
    }

    #[test]
    fn debug_parallel_instance_rejects_unexpected_state_basenames() {
        let fixture = DebugPolicyFixture::new();
        let wrong_user_data = fixture.supervisor.join("user_data");
        let wrong_connection = wrong_user_data.join("host_broker").join("connection.json");
        assert!(debug_policy!(
            true,
            Some("debug-viewer-smoke-12345"),
            wrong_user_data.to_str(),
            wrong_connection.to_str(),
            Some("18770"),
            Some("debug_nonce_0123456789"),
            Some("1"),
            Some("debug-viewer-smoke-12345"),
            Some("debug_nonce_0123456789"),
            fixture.defaultspack_state.to_str(),
            Some("18771"),
            Some("18772"),
        )
        .is_none());

        let wrong_state = fixture.supervisor.join("state");
        let (id, root, connection, port, nonce) = fixture.viewer_values();
        assert!(debug_policy!(
            true,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some("1"),
            Some(id),
            Some(nonce),
            wrong_state.to_str(),
            Some("18771"),
            Some("18772"),
        )
        .is_none());
    }

    #[test]
    fn debug_cache_environment_stays_under_supervisor_without_recreating_state() {
        let fixture = DebugPolicyFixture::new();
        let (id, root, connection, port, nonce) = fixture.viewer_values();
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            fixture.defaultspack_values();
        let policy = debug_policy!(
            true,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .unwrap();
        let sentinel = fixture.supervisor.join("do-not-delete.txt");
        fs::write(&sentinel, b"preserve").unwrap();

        let environment = prepare_debug_cache_environment(&policy).unwrap();
        let second = prepare_debug_cache_environment(&policy).unwrap();

        assert_eq!(environment, second);
        assert_eq!(fs::read(&sentinel).unwrap(), b"preserve");
        for (_, path) in environment {
            assert!(path.starts_with(&fixture.supervisor));
            assert!(secure_debug_directory(
                &path,
                path.file_name().and_then(|v| v.to_str())
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn debug_cache_environment_rejects_preplanted_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let fixture = DebugPolicyFixture::new();
        let (id, root, connection, port, nonce) = fixture.viewer_values();
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            fixture.defaultspack_values();
        let policy = debug_policy!(
            true,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .unwrap();
        let external = fixture.supervisor.with_file_name(format!(
            "{}-external-cache",
            fixture.supervisor.file_name().unwrap().to_string_lossy()
        ));
        fs::create_dir(&external).unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&external, fixture.supervisor.join("cargo_target")).unwrap();

        assert!(prepare_debug_cache_environment(&policy).is_err());
        assert!(external.read_dir().unwrap().next().is_none());

        fs::remove_dir(&external).unwrap();
    }

    #[test]
    fn release_policy_never_bypasses_single_instance() {
        let fixture = DebugPolicyFixture::new();
        let (id, root, connection, port, nonce) = valid_debug_parallel_policy_values(&fixture);
        let (isolation, run_id, defaultspack_nonce, state_root, http_port, kernel_port) =
            valid_debug_defaultspack_policy_values(&fixture);
        assert!(debug_policy!(
            false,
            Some(id),
            Some(root),
            Some(connection),
            Some(port),
            Some(nonce),
            Some(isolation),
            Some(run_id),
            Some(defaultspack_nonce),
            Some(state_root),
            Some(http_port),
            Some(kernel_port),
        )
        .is_none());
    }

    #[test]
    fn defaultspack_auxiliary_urls_keep_production_default_and_accept_isolated_port() {
        assert_eq!(
            defaultspack_http_port_for_urls(None),
            DEFAULTSPACK_RESERVED_PORT
        );
        assert_eq!(defaultspack_http_port_for_urls(Some(18771)), 18771);
    }

    #[test]
    fn prefers_panel_window_when_available() {
        assert_eq!(primary_window_label(true, true), Some("panel"));
    }

    #[test]
    fn falls_back_to_main_window_before_panel_exists() {
        assert_eq!(primary_window_label(false, true), Some("main"));
    }

    #[test]
    fn returns_none_when_no_window_exists() {
        assert_eq!(primary_window_label(false, false), None);
    }

    #[test]
    fn authority_approval_url_targets_defaultspack_window_route() {
        let url = authority_approval_url("auth_123").unwrap();

        assert_eq!(AUTHORITY_APPROVAL_WINDOW_TITLE, "Tobkiriの許可");
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8766/approval?request_id=auth_123"
        );
    }

    #[test]
    fn authority_approval_window_isolates_its_webview_data_store() {
        // The approval window's confined `rumi_approval_session` cookie must
        // live in its own non-persistent webview data store so it can never
        // overwrite — or read — the main window's `rumi_panel_session` jar.
        // This flag feeds `WebviewWindowBuilder::incognito`; removing it
        // silently re-shares one cookie jar across both surfaces.
        assert!(AUTHORITY_APPROVAL_WINDOW_ISOLATED_DATA_STORE);
    }

    #[test]
    fn authority_approval_activation_is_a_safe_noop_off_the_main_thread() {
        // A test worker holds no MainThreadMarker, so the AppKit activation
        // must degrade to a logged skip instead of panicking or touching the
        // application object off the main thread.
        activate_app_for_authority_approval();
    }

    #[test]
    fn authority_approval_open_requires_focused_exact_launcher_route() {
        let active_profile_id = "profile-a";
        let application_routes = [
            crate::frontend_entry::VerifiedFrontendRoute {
                route: "/chat".into(),
                route_match: "exact".into(),
            },
            crate::frontend_entry::VerifiedFrontendRoute {
                route: "/coding".into(),
                route_match: "exact".into(),
            },
        ];
        for (label, route) in [
            (AMBIENT_TRIGGER_WINDOW_LABEL, "/ambient"),
            (FINGER_RECORDING_WINDOW_LABEL, "/finger-recording"),
        ] {
            validate_authority_approval_open_caller(
                label,
                true,
                &Url::parse(&format!("http://127.0.0.1:18771{route}")).unwrap(),
                18771,
                None,
                None,
            )
            .unwrap();
        }

        // A bootstrap-complete Shell is the only Defaultspack caller that can
        // open this high-risk window. Its path must be declared by the active
        // verified Application map; a route declaration remains presentation,
        // not an execution grant. The pending request is independently looked
        // up and settled by the Host authority.
        validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &Url::parse("http://127.0.0.1:18771/p/profile-a/chat").unwrap(),
            18771,
            Some(active_profile_id),
            Some(&application_routes),
        )
        .unwrap();

        validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &Url::parse(
                "http://127.0.0.1:18771/p/profile-a/coding?chat=550e8400-e29b-41d4-a716-446655440000&pending=1",
            )
            .unwrap(),
            18771,
            Some(active_profile_id),
            Some(&application_routes),
        )
        .unwrap();

        validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &Url::parse("http://127.0.0.1:18771/p/profile-a/coding").unwrap(),
            18771,
            Some(active_profile_id),
            Some(&application_routes),
        )
        .unwrap();

        assert!(validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            false,
            &Url::parse("http://127.0.0.1:18771/p/profile-a/chat").unwrap(),
            18771,
            Some(active_profile_id),
            Some(&application_routes),
        )
        .is_err());

        let main_url = Url::parse("http://127.0.0.1:18771/ambient").unwrap();
        assert!(validate_authority_approval_open_caller(
            AMBIENT_TRIGGER_WINDOW_LABEL,
            false,
            &main_url,
            18771,
            None,
            None,
        )
        .is_err());
        for (label, rejected) in [
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:8766/p/profile-a/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "https://127.0.0.1:18771/p/profile-a/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://example.invalid:18771/p/profile-a/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://localhost:18771/p/profile-a/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://user@127.0.0.1:18771/p/profile-a/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/approval",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/other-profile/chat",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/profile-a/chat?code=one-time",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/profile-a/chat?chat=one&chat=two",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/profile-a/chat?pending=0",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/profile-a/chat?unknown=1",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                "http://127.0.0.1:18771/p/profile-a/chat#rumi_local_auth=token",
            ),
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                "http://127.0.0.1:18771/finger-recording",
            ),
            (
                FINGER_RECORDING_WINDOW_LABEL,
                "http://127.0.0.1:18771/ambient",
            ),
            ("main", "http://127.0.0.1:18771/chat"),
        ] {
            assert!(validate_authority_approval_open_caller(
                label,
                true,
                &Url::parse(rejected).unwrap(),
                18771,
                Some(active_profile_id),
                Some(&application_routes),
            )
            .is_err());
        }

        for invalid_chat in [String::new(), "a".repeat(129)] {
            let url = Url::parse(&format!(
                "http://127.0.0.1:18771/p/profile-a/chat?chat={invalid_chat}"
            ))
            .unwrap();
            assert!(validate_authority_approval_open_caller(
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                true,
                &url,
                18771,
                Some(active_profile_id),
                Some(&application_routes),
            )
            .is_err());
        }

        assert!(validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &Url::parse("http://127.0.0.1:18771/p/profile-a/chat").unwrap(),
            18771,
            None,
            Some(&application_routes),
        )
        .is_err());

        assert!(validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &Url::parse("http://127.0.0.1:18771/p/profile-a/chat").unwrap(),
            18771,
            Some(active_profile_id),
            None,
        )
        .is_err());

        let unicode_profile_id = "利用者";
        let encoded_unicode_profile =
            crate::health_check::encode_profile_path_segment(unicode_profile_id).unwrap();
        let canonical_unicode_url = Url::parse(&format!(
            "http://127.0.0.1:18771/p/{encoded_unicode_profile}/chat"
        ))
        .unwrap();
        validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &canonical_unicode_url,
            18771,
            Some(unicode_profile_id),
            Some(&application_routes),
        )
        .unwrap();

        let noncanonical_unicode_url = Url::parse(&format!(
            "http://127.0.0.1:18771/p/{}/chat",
            encoded_unicode_profile.to_ascii_lowercase()
        ))
        .unwrap();
        assert!(validate_authority_approval_open_caller(
            DEFAULTSPACK_MAIN_WINDOW_LABEL,
            true,
            &noncanonical_unicode_url,
            18771,
            Some(unicode_profile_id),
            Some(&application_routes),
        )
        .is_err());
    }

    #[test]
    fn auxiliary_presentation_launch_requires_focused_exact_auxiliary_route() {
        for (label, route) in [
            (AMBIENT_TRIGGER_WINDOW_LABEL, "/ambient"),
            (FINGER_RECORDING_WINDOW_LABEL, "/finger-recording"),
        ] {
            validate_auxiliary_presentation_launch_caller(
                label,
                true,
                &Url::parse(&format!("http://127.0.0.1:18771{route}")).unwrap(),
                18771,
            )
            .unwrap();
        }

        for (label, focused, rejected) in [
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                false,
                "http://127.0.0.1:18771/ambient",
            ),
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                true,
                "http://127.0.0.1:18771/finger-recording",
            ),
            (
                FINGER_RECORDING_WINDOW_LABEL,
                true,
                "http://127.0.0.1:18771/ambient",
            ),
            (
                DEFAULTSPACK_MAIN_WINDOW_LABEL,
                true,
                "http://127.0.0.1:18771/chat",
            ),
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                true,
                "http://localhost:18771/ambient",
            ),
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                true,
                "https://127.0.0.1:18771/ambient",
            ),
            (
                AMBIENT_TRIGGER_WINDOW_LABEL,
                true,
                "http://127.0.0.1:8766/ambient",
            ),
        ] {
            assert_eq!(
                validate_auxiliary_presentation_launch_caller(
                    label,
                    focused,
                    &Url::parse(rejected).unwrap(),
                    18771,
                )
                .unwrap_err(),
                AUXILIARY_PRESENTATION_CALLER_DENIED,
            );
        }
    }

    #[test]
    fn authority_approval_context_requires_focused_exact_local_route() {
        let url = Url::parse("http://127.0.0.1:18771/approval?request_id=auth_123").unwrap();
        validate_authority_approval_context_caller(
            AUTHORITY_APPROVAL_WINDOW_LABEL,
            true,
            &url,
            "auth_123",
            18771,
        )
        .unwrap();

        assert!(validate_authority_approval_context_caller(
            AUTHORITY_APPROVAL_WINDOW_LABEL,
            false,
            &url,
            "auth_123",
            18771,
        )
        .is_err());
        for rejected in [
            "http://127.0.0.1:8766/approval?request_id=auth_123",
            "https://127.0.0.1:18771/approval?request_id=auth_123",
            "http://example.invalid:18771/approval?request_id=auth_123",
            "http://localhost:18771/approval?request_id=auth_123",
            "http://127.0.0.1:18771/ambient?request_id=auth_123",
            "http://127.0.0.1:18771/approval?request_id=other",
            "http://127.0.0.1:18771/approval?request_id=auth_123&extra=1",
            "http://127.0.0.1:18771/approval?request_id=auth_123&request_id=auth_123",
        ] {
            assert!(validate_authority_approval_context_caller(
                AUTHORITY_APPROVAL_WINDOW_LABEL,
                true,
                &Url::parse(rejected).unwrap(),
                "auth_123",
                18771,
            )
            .is_err());
        }
    }

    #[test]
    fn authority_approval_acl_supports_isolated_local_ports_with_narrow_windows() {
        let open: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/authority-approval-open.json"))
                .unwrap();
        assert_eq!(
            open["windows"],
            serde_json::json!(["defaultspack-main", "ambient-trigger", "finger-recording"])
        );
        assert_eq!(
            open["remote"]["urls"],
            serde_json::json!(["http://127.0.0.1:*/*"])
        );
        assert_eq!(
            open["permissions"],
            serde_json::json!(["allow-open-authority-approval-window"])
        );

        let launch: serde_json::Value = serde_json::from_str(include_str!(
            "../capabilities/auxiliary-presentation-open.json"
        ))
        .unwrap();
        assert_eq!(
            launch["windows"],
            serde_json::json!(["ambient-trigger", "finger-recording"])
        );
        assert_eq!(
            launch["remote"]["urls"],
            serde_json::json!(["http://127.0.0.1:*/*"])
        );
        assert_eq!(
            launch["permissions"],
            serde_json::json!(["allow-launch-active-presentation-from-auxiliary"])
        );

        let context: serde_json::Value = serde_json::from_str(include_str!(
            "../capabilities/authority-approval-context.json"
        ))
        .unwrap();
        assert_eq!(
            context["windows"],
            serde_json::json!(["authority-approval"])
        );
        assert_eq!(
            context["remote"]["urls"],
            serde_json::json!(["http://127.0.0.1:*/*"])
        );
        assert_eq!(
            context["permissions"],
            serde_json::json!([
                "allow-authority-approval-context",
                "allow-close-current-window"
            ])
        );
    }

    #[test]
    fn duplicate_launcher_arguments_accept_one_valid_approval_request() {
        assert_eq!(
            authority_approval_request_from_args(&[
                "tobkiri-launcher".into(),
                AUTHORITY_APPROVAL_ARGUMENT.into(),
                "interactive-effect-123".into(),
            ]),
            Some("interactive-effect-123".into())
        );
        assert!(authority_approval_request_from_args(&[
            "tobkiri-launcher".into(),
            AUTHORITY_APPROVAL_ARGUMENT.into(),
            "../invalid".into(),
        ])
        .is_none());
        assert!(authority_approval_request_from_args(&[
            "tobkiri-launcher".into(),
            AUTHORITY_APPROVAL_ARGUMENT.into(),
            "first".into(),
            AUTHORITY_APPROVAL_ARGUMENT.into(),
            "second".into(),
        ])
        .is_none());
    }

    #[test]
    fn duplicate_launcher_approval_args_reach_the_approval_window_opener() {
        let opened = Arc::new(Mutex::new(Vec::<String>::new()));
        let primary_shown = Arc::new(AtomicBool::new(false));
        let opened_for_callback = Arc::clone(&opened);
        let primary_for_callback = Arc::clone(&primary_shown);
        handle_duplicate_launcher_args_with(
            &[
                "tobkiri-launcher".into(),
                AUTHORITY_APPROVAL_ARGUMENT.into(),
                "interactive-effect-123".into(),
            ],
            move |request_id| {
                opened_for_callback
                    .lock()
                    .unwrap()
                    .push(request_id.to_string());
                Ok(())
            },
            move || {
                primary_for_callback.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert_eq!(
            opened.lock().unwrap().as_slice(),
            &["interactive-effect-123".to_string()]
        );
        assert!(!primary_shown.load(Ordering::SeqCst));
    }

    #[test]
    fn duplicate_launcher_approval_failure_does_not_refocus_the_primary_window() {
        // An approval open that fails (for example because `AppConfig` is not
        // managed yet during early startup) must be reported as an approval
        // failure rather than silently refocusing the primary window.
        let primary_shown = Arc::new(AtomicBool::new(false));
        let primary_for_callback = Arc::clone(&primary_shown);
        handle_duplicate_launcher_args_with(
            &[
                "tobkiri-launcher".into(),
                AUTHORITY_APPROVAL_ARGUMENT.into(),
                "interactive-effect-123".into(),
            ],
            |_| Err("configuration not managed yet".to_string()),
            move || {
                primary_for_callback.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(!primary_shown.load(Ordering::SeqCst));
    }

    #[test]
    fn duplicate_launcher_plain_args_focus_the_primary_window() {
        let approval_attempted = Arc::new(AtomicBool::new(false));
        let primary_shown = Arc::new(AtomicBool::new(false));
        let approval_for_callback = Arc::clone(&approval_attempted);
        let primary_for_callback = Arc::clone(&primary_shown);
        handle_duplicate_launcher_args_with(
            &["tobkiri-launcher".into()],
            move |_| {
                approval_for_callback.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || {
                primary_for_callback.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(!approval_attempted.load(Ordering::SeqCst));
        assert!(primary_shown.load(Ordering::SeqCst));
    }

    #[test]
    fn main_thread_dispatch_runs_ui_work_only_inside_the_scheduled_task() {
        // The window build must never run inline on the calling worker: it
        // executes only when the scheduler (the wry main thread) runs the
        // queued task.
        let work_ran = Arc::new(AtomicBool::new(false));
        let work_for_closure = Arc::clone(&work_ran);
        let result = dispatch_ui_work_on_main_thread(
            "approval window open",
            Duration::from_secs(1),
            |task| {
                task();
                Ok(())
            },
            move || {
                work_for_closure.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert!(work_ran.load(Ordering::SeqCst));
    }

    #[test]
    fn main_thread_dispatch_reports_schedule_failures_without_running_work() {
        let work_ran = Arc::new(AtomicBool::new(false));
        let work_for_closure = Arc::clone(&work_ran);
        let error = dispatch_ui_work_on_main_thread(
            "approval window open",
            Duration::from_secs(1),
            |_| Err("event loop closed".to_string()),
            move || {
                work_for_closure.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(
            error,
            "failed to schedule approval window open: event loop closed"
        );
        assert!(!work_ran.load(Ordering::SeqCst));
    }

    #[test]
    fn main_thread_dispatch_propagates_the_work_result() {
        let error = dispatch_ui_work_on_main_thread::<()>(
            "approval window open",
            Duration::from_secs(1),
            |task| {
                task();
                Ok(())
            },
            || Err("build rejected".to_string()),
        )
        .unwrap_err();
        assert_eq!(error, "build rejected");

        let value = dispatch_ui_work_on_main_thread(
            "approval caller inspection",
            Duration::from_secs(1),
            |task| {
                task();
                Ok(())
            },
            || Ok(42_u8),
        )
        .unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn main_thread_dispatch_is_bounded_when_the_task_never_runs() {
        let error = dispatch_ui_work_on_main_thread(
            "approval window open",
            Duration::from_millis(20),
            |task| {
                std::mem::forget(task);
                Ok(())
            },
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.contains("approval window open did not respond"));
    }

    #[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
    #[test]
    fn debug_authority_smoke_uses_an_opaque_signed_contract_route() {
        assert_eq!(
            debug_contract_url(
                "http://127.0.0.1:18771",
                "POST",
                "/api/command-protocol/v1/high-risk",
            )
            .unwrap(),
            "http://127.0.0.1:18771/api/contracts/defaultspack/POST%20%2Fapi%2Fcommand-protocol%2Fv1%2Fhigh-risk",
        );
        assert!(debug_contract_url(
            "http://127.0.0.1:18771",
            "PUT",
            "/api/command-protocol/v1/high-risk",
        )
        .is_err());
        assert!(debug_contract_url(
            "http://127.0.0.1:18771",
            "POST",
            "/api/command-protocol/v1/high-risk?unsafe=true",
        )
        .is_err());
    }

    #[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
    #[test]
    fn debug_authority_smoke_request_ids_are_uuid_v4() {
        let request_id = debug_contract_request_id();
        let bytes = request_id.as_bytes();

        assert_eq!(request_id.len(), 36);
        assert_eq!(bytes[8], b'-');
        assert_eq!(bytes[13], b'-');
        assert_eq!(bytes[14], b'4');
        assert_eq!(bytes[18], b'-');
        assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
        assert_eq!(bytes[23], b'-');
    }

    #[cfg(any(debug_assertions, tobkiri_ci_e2e_artifact))]
    #[test]
    fn debug_authority_smoke_reads_only_the_authoritative_state_field() {
        assert_eq!(
            debug_result_state(&serde_json::json!({ "state": "approved" })),
            Some("approved")
        );
        assert_eq!(debug_result_state(&serde_json::json!({ "state": 1 })), None);
        assert_eq!(debug_result_state(&serde_json::json!({})), None);
    }

    #[test]
    fn ambient_trigger_url_targets_defaultspack_window_route() {
        let url = ambient_trigger_url().unwrap();

        assert_eq!(url.as_str(), "http://127.0.0.1:8766/ambient");
    }

    #[test]
    fn finger_recording_url_targets_dedicated_defaultspack_window_route() {
        let url = finger_recording_url().unwrap();

        assert_eq!(url.as_str(), "http://127.0.0.1:8766/finger-recording");
    }

    #[test]
    fn defaults_console_url_targets_defaultspack_console_surface() {
        let url = defaults_console_url().unwrap();

        assert_eq!(url.as_str(), "http://127.0.0.1:8766/console");
    }

    #[test]
    fn authority_ui_operator_signature_is_bound_to_request_and_window() {
        let operator = sign_authority_ui_operator(
            "auth_123",
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .unwrap();

        assert_eq!(operator.window_label, AUTHORITY_APPROVAL_WINDOW_LABEL);
        assert_eq!(operator.request_id, "auth_123");
        assert_eq!(operator.decision, None);
        assert_eq!(operator.request_snapshot_digest, None);
        assert_eq!(operator.typed_confirmation_digest, None);
        assert_eq!(
            authority_operator_message(&operator),
            "v1\ntauri_webview_window\nauthority-approval\nauth_123\n1700000000\n1700000180\nnonce-1"
        );
        assert!(!operator.signature.is_empty());
    }

    #[test]
    fn interactive_authority_ui_operator_binds_decision_snapshot_and_confirmation() {
        let snapshot = "a".repeat(64);
        let confirmation = "b".repeat(64);
        let approve = sign_interactive_authority_ui_operator(
            "auth_123",
            "approve",
            &snapshot,
            Some(&confirmation),
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .unwrap();
        assert_eq!(approve.version, 3);
        assert_eq!(approve.decision.as_deref(), Some("approve"));
        assert_eq!(
            authority_operator_message(&approve),
            format!(
                "v3\ntauri_webview_window\nauthority-approval\nauth_123\napprove\n{snapshot}\n{confirmation}\n1700000000\n1700000180\nnonce-1"
            )
        );

        let deny = sign_interactive_authority_ui_operator(
            "auth_123",
            "deny",
            &snapshot,
            None,
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .unwrap();
        let changed_snapshot = sign_interactive_authority_ui_operator(
            "auth_123",
            "approve",
            &"c".repeat(64),
            Some(&confirmation),
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .unwrap();
        let changed_confirmation = sign_interactive_authority_ui_operator(
            "auth_123",
            "approve",
            &snapshot,
            Some(&"d".repeat(64)),
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .unwrap();
        assert_ne!(approve.signature, deny.signature);
        assert_ne!(approve.signature, changed_snapshot.signature);
        assert_ne!(approve.signature, changed_confirmation.signature);
        assert!(sign_interactive_authority_ui_operator(
            "auth_123",
            "deny",
            &snapshot,
            Some(&confirmation),
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .is_err());
        assert!(sign_interactive_authority_ui_operator(
            "auth_123",
            "approve",
            &"A".repeat(64),
            None,
            "test-bootstrap-secret",
            1_700_000_000,
            "nonce-1".into(),
        )
        .is_err());
    }

    #[test]
    fn close_policy_keeps_primary_windows_but_allows_approval_close() {
        assert!(should_send_to_background_on_close("main"));
        assert!(should_send_to_background_on_close("panel"));
        assert!(!should_send_to_background_on_close(
            AUTHORITY_APPROVAL_WINDOW_LABEL
        ));
    }

    #[test]
    fn macos_main_window_reserves_a_titlebar_without_showing_a_title() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let main_window = &config["app"]["windows"][0];

        assert_eq!(main_window["hiddenTitle"], true);
        assert_eq!(main_window["titleBarStyle"], "Transparent");
    }

    #[test]
    fn macos_development_config_disables_all_packaged_runtime_resources() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.macos.dev.conf.json")).unwrap();

        assert_eq!(
            config["identifier"], "dev.tobkiri.local-launcher",
            "the unbundled mode must be independently identifiable"
        );
        assert!(
            config["bundle"]["resources"].is_null(),
            "a per-entry null does not override Tauri's base resource map; dev must disable the map itself"
        );
    }

    #[test]
    fn background_status_reports_visible_foreground_window() {
        let status = summarize_background_control_status(
            vec![
                WindowRuntimeSnapshot {
                    label: "panel".into(),
                    visible: false,
                    minimized: false,
                    focused: false,
                },
                WindowRuntimeSnapshot {
                    label: "main".into(),
                    visible: true,
                    minimized: false,
                    focused: true,
                },
            ],
            true,
            false,
        );

        assert!(status.enabled);
        assert!(status.app_visible);
        assert!(status.kernel_running);
        assert_eq!(status.foreground_window.as_deref(), Some("main"));
    }

    #[test]
    fn background_status_stays_enabled_when_all_windows_are_hidden() {
        let status = summarize_background_control_status(
            vec![WindowRuntimeSnapshot {
                label: "main".into(),
                visible: false,
                minimized: false,
                focused: false,
            }],
            true,
            false,
        );

        assert!(status.enabled);
        assert!(!status.app_visible);
        assert_eq!(status.foreground_window, None);
        assert!(status.kernel_running);
    }

    #[test]
    fn background_status_disables_during_shutdown() {
        let status = summarize_background_control_status(Vec::new(), false, true);

        assert!(!status.enabled);
        assert!(status.shutdown_requested);
        assert!(!status.kernel_running);
    }

    #[test]
    fn resolve_kernel_port_keeps_available_preferred_port() {
        let port = resolve_available_kernel_port_with_checks(
            8765,
            |candidate| candidate == 8765,
            |_| false,
            |_| false,
        );

        assert_eq!(port, 8765);
    }

    #[test]
    fn resolve_kernel_port_reuses_existing_kernel_when_bootstrap_matches() {
        let port = resolve_available_kernel_port_with_checks(
            8765,
            |_| false,
            |candidate| candidate == 8765,
            |_| false,
        );

        assert_eq!(port, 8765);
    }

    #[test]
    fn resolve_kernel_port_reclaims_stale_owned_listener_before_falling_back() {
        let port = resolve_available_kernel_port_with_checks(
            8765,
            |_| false,
            |_| false,
            |candidate| candidate == 8765,
        );

        assert_eq!(port, 8765);
    }

    #[test]
    fn resolve_kernel_port_skips_defaultspack_port_when_falling_back() {
        let port = resolve_available_kernel_port_with_checks(
            8765,
            |candidate| candidate == 8767,
            |_| false,
            |_| false,
        );

        assert_eq!(port, 8767);
    }

    #[test]
    fn navigation_guard_allows_only_resolved_loopback_ports() {
        let allowed_ports = vec![8767, DEFAULTSPACK_RESERVED_PORT];

        assert!(navigation_is_allowed(
            "http",
            "localhost",
            Some(8767),
            &allowed_ports
        ));
        assert!(navigation_is_allowed(
            "http",
            "127.0.0.1",
            Some(8766),
            &allowed_ports
        ));
        assert!(navigation_is_allowed("tauri", "", None, &allowed_ports));
        assert!(navigation_is_allowed(
            "http",
            "tauri.localhost",
            Some(80),
            &allowed_ports
        ));
        assert!(!navigation_is_allowed(
            "http",
            "tauri.localhost",
            Some(8767),
            &allowed_ports
        ));
        assert!(!navigation_is_allowed(
            "http",
            "localhost",
            Some(8765),
            &allowed_ports
        ));
        assert!(!navigation_is_allowed(
            "http",
            "127.0.0.1",
            Some(9999),
            &allowed_ports
        ));
        assert!(!navigation_is_allowed(
            "https",
            "localhost",
            Some(8767),
            &allowed_ports
        ));
    }

    #[test]
    fn detects_tauri_dev_server_port_from_cli_config() {
        assert_eq!(
            dev_server_port_from_tauri_config(r#"{"build":{"devUrl":"http://127.0.0.1:1430"}}"#),
            Some(1430)
        );
        assert_eq!(
            dev_server_port_from_tauri_config(r#"{"build":{"devUrl":"https://127.0.0.1:1430"}}"#),
            None
        );
        assert_eq!(
            dev_server_port_from_tauri_config(r#"{"build":{"devUrl":"http://example.com:1430"}}"#),
            None
        );
    }

    #[test]
    fn panel_navigation_url_starts_at_panel_entrypoint() {
        let url = panel_session_url_for_current(None, 8765, "code with space").unwrap();

        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert_eq!(url.port_or_known_default(), Some(8765));
        assert_eq!(url.path(), "/panel/");
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "code")
                .map(|(_, value)| value.into_owned()),
            Some("code with space".into())
        );
    }

    #[test]
    fn panel_navigation_script_replaces_the_splash_location() {
        let url = panel_session_url_for_current(None, 8765, "fresh-code").unwrap();
        let script = format!("window.location.replace({:?});", url.as_str());

        assert_eq!(
            script,
            "window.location.replace(\"http://127.0.0.1:8765/panel/?code=fresh-code\");"
        );
    }

    #[test]
    fn panel_navigation_url_preserves_existing_panel_route() {
        let current =
            Url::parse("http://localhost:8765/panel/packs?foo=bar&code=old#section").unwrap();
        let url = panel_session_url_for_current(Some(&current), 8765, "new").unwrap();

        assert_eq!(
            url.as_str(),
            "http://localhost:8765/panel/packs?foo=bar&code=new#section"
        );
    }

    #[test]
    fn panel_navigation_url_escapes_blank_or_dev_page() {
        let current = Url::parse("http://127.0.0.1:1430/").unwrap();
        let url = panel_session_url_for_current(Some(&current), 8765, "fresh").unwrap();

        assert_eq!(url.as_str(), "http://127.0.0.1:8765/panel/?code=fresh");
    }

    #[test]
    fn panel_session_renewal_accepts_only_the_live_launcher_panel() {
        for url in [
            "http://127.0.0.1:8765/panel",
            "http://localhost:8765/panel/",
            "http://127.0.0.1:8765/panel/packs/defaults?code=secret",
        ] {
            validate_panel_session_caller_context("main", &Url::parse(url).unwrap(), 8765).unwrap();
        }
    }

    #[test]
    fn panel_session_renewal_rejects_wrong_window_origin_port_and_route() {
        for (label, url, port) in [
            ("defaultspack-main", "http://127.0.0.1:8765/panel/", 8765),
            ("main", "tauri://localhost/panel/", 8765),
            ("main", "http://example.invalid:8765/panel/", 8765),
            ("main", "http://127.0.0.1:8766/panel/", 8765),
            ("main", "http://127.0.0.1:8765/approval", 8765),
            ("main", "http://127.0.0.1:8765/panel/", 0),
        ] {
            assert_eq!(
                validate_panel_session_caller_context(label, &Url::parse(url).unwrap(), port),
                Err(PANEL_SESSION_CALLER_DENIED)
            );
        }
    }

    fn isolated_app_config(prefix: &str) -> (PathBuf, AppConfig) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("{prefix}_{unique}"));
        let config =
            AppConfig::detect_for_tauri(root.join("resource"), root.join("appdata")).unwrap();
        (root, config)
    }

    #[test]
    fn reuses_persisted_panel_bootstrap_secret() {
        let (root, config) = isolated_app_config("tobkiri_launcher_secret");

        let first = load_or_create_panel_bootstrap_secret(&config).unwrap();
        let second = load_or_create_panel_bootstrap_secret(&config).unwrap();

        assert_eq!(first, second);
        assert_eq!(
            fs::read_to_string(config.panel_bootstrap_secret_path())
                .unwrap()
                .trim(),
            first
        );

        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn creates_panel_bootstrap_secret_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (root, config) = isolated_app_config("tobkiri_launcher_secret_mode");

        load_or_create_panel_bootstrap_secret(&config).unwrap();

        let mode = fs::metadata(config.panel_bootstrap_secret_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(root).ok();
    }

    #[cfg(windows)]
    #[test]
    fn creates_panel_bootstrap_secret_with_private_windows_acl() {
        let (root, config) = isolated_app_config("tobkiri_launcher_secret_acl");

        load_or_create_panel_bootstrap_secret(&config).unwrap();

        crate::shell_handoff::validate_windows_private_dacl(&config.panel_bootstrap_secret_path())
            .unwrap();
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn restricts_existing_panel_bootstrap_secret_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (root, config) = isolated_app_config("tobkiri_launcher_secret_restrict");
        let path = config.panel_bootstrap_secret_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "existing-secret").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let loaded = load_or_create_panel_bootstrap_secret(&config).unwrap();

        assert_eq!(loaded, "existing-secret");
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(root).ok();
    }

    #[cfg(windows)]
    #[test]
    fn restricts_existing_panel_bootstrap_secret_windows_acl() {
        let (root, config) = isolated_app_config("tobkiri_launcher_secret_acl_restrict");
        let path = config.panel_bootstrap_secret_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "existing-secret").unwrap();

        let loaded = load_or_create_panel_bootstrap_secret(&config).unwrap();

        assert_eq!(loaded, "existing-secret");
        crate::shell_handoff::validate_windows_private_dacl(&path).unwrap();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn is_running_default_false() {
        let config = test_config();
        let mut km = KernelManager::new(&config, "test-bootstrap".into());
        assert!(!km.is_running());
    }

    #[test]
    fn stop_without_start_is_ok() {
        let config = test_config();
        let mut km = KernelManager::new(&config, "test-bootstrap".into());
        assert!(km.stop().is_ok());
    }

    #[test]
    fn wait_and_handle_restart_no_child() {
        let config = test_config();
        let mut km = KernelManager::new(&config, "test-bootstrap".into());
        let result = km.wait_and_handle_restart().unwrap();
        assert!(!result);
    }

    #[test]
    fn retries_startup_after_recovering_stale_listener_during_health_check() {
        let progress = Arc::new(Mutex::new(String::new()));
        let mut start_calls = 0;
        let mut health_calls = 0;
        let mut recover_stages = Vec::new();

        let panel_code = run_startup_sequence(
            None,
            &progress,
            || {
                start_calls += 1;
                Ok(())
            },
            || {
                health_calls += 1;
                if health_calls == 1 {
                    Err(anyhow!("health failed"))
                } else {
                    Ok(())
                }
            },
            || Ok("panel-code".into()),
            |stage| {
                recover_stages.push(stage);
                Ok(Some("Recovered stale listener".into()))
            },
        )
        .unwrap();

        assert_eq!(panel_code, "panel-code");
        assert_eq!(start_calls, 2);
        assert_eq!(health_calls, 2);
        assert_eq!(recover_stages, vec![StartupRecoveryStage::HealthCheck]);
        assert_eq!(
            progress.lock().unwrap().as_str(),
            "Authorizing panel session..."
        );
    }

    #[test]
    fn retries_startup_after_recovering_stale_listener_during_bootstrap() {
        let progress = Arc::new(Mutex::new(String::new()));
        let mut start_calls = 0;
        let mut bootstrap_calls = 0;
        let mut recover_stages = Vec::new();

        let panel_code = run_startup_sequence(
            None,
            &progress,
            || {
                start_calls += 1;
                Ok(())
            },
            || Ok(()),
            || {
                bootstrap_calls += 1;
                if bootstrap_calls == 1 {
                    Err(anyhow!("bootstrap failed"))
                } else {
                    Ok("panel-code".into())
                }
            },
            |stage| {
                recover_stages.push(stage);
                Ok(Some("Recovered stale listener".into()))
            },
        )
        .unwrap();

        assert_eq!(panel_code, "panel-code");
        assert_eq!(start_calls, 2);
        assert_eq!(bootstrap_calls, 2);
        assert_eq!(recover_stages, vec![StartupRecoveryStage::Bootstrap]);
    }

    #[test]
    fn does_not_retry_when_conflict_recovery_rejects_foreign_listener() {
        let progress = Arc::new(Mutex::new(String::new()));
        let mut start_calls = 0;
        let mut recover_calls = 0;

        let error = run_startup_sequence(
            None,
            &progress,
            || {
                start_calls += 1;
                Ok(())
            },
            || Err(anyhow!("health failed")),
            || Ok("panel-code".into()),
            |stage| {
                recover_calls += 1;
                assert_eq!(stage, StartupRecoveryStage::HealthCheck);
                Err(anyhow!(
                    "port 8765 is already in use by pid 999 (foreign process)"
                ))
            },
        )
        .unwrap_err();

        assert_eq!(start_calls, 1);
        assert_eq!(recover_calls, 1);
        assert!(error
            .to_string()
            .contains("port 8765 is already in use by pid 999"));
    }

    /// Serve authenticated `/health` responses whose `runtime_ready` flag
    /// turns true after `ready_after` requests (`None` keeps it false).
    fn spawn_authenticated_health_fixture(
        secret: &'static str,
        ready_after: Option<u32>,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let mut served: u32 = 0;
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(1)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut byte = [0u8; 1];
                        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                            if stream.read_exact(&mut byte).is_err() {
                                break;
                            }
                            request.push(byte[0]);
                        }
                        if !request.ends_with(b"\r\n\r\n") {
                            continue;
                        }
                        let request = String::from_utf8_lossy(&request);
                        let Some(challenge) = request.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("X-Rumi-Desktop-Health-Challenge")
                                .then(|| value.trim().to_owned())
                        }) else {
                            continue;
                        };
                        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
                        mac.update(challenge.as_bytes());
                        let challenge_response = mac
                            .finalize()
                            .into_bytes()
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>();
                        served += 1;
                        let runtime_ready = ready_after.is_some_and(|after| served >= after);
                        let body = format!(
                            r#"{{"success":true,"data":{{"panel_ready":true,"runtime_ready":{runtime_ready},"desktop_challenge_response":"{challenge_response}"}}}}"#
                        );
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, server)
    }

    #[test]
    fn guardian_runtime_ready_polls_until_the_kernel_reports_ready() {
        let (port, stop, server) =
            spawn_authenticated_health_fixture("test-bootstrap-secret", Some(3));

        let ready = super::wait_for_authenticated_runtime_ready(
            port,
            "test-bootstrap-secret",
            Duration::from_secs(10),
            Duration::from_millis(20),
            || true,
        );

        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        assert!(ready);
    }

    #[test]
    fn guardian_runtime_ready_is_bounded_by_timeout_and_stale_context() {
        let (port, stop, server) =
            spawn_authenticated_health_fixture("test-bootstrap-secret", None);

        let timed_out = super::wait_for_authenticated_runtime_ready(
            port,
            "test-bootstrap-secret",
            Duration::from_millis(150),
            Duration::from_millis(20),
            || true,
        );
        assert!(!timed_out);

        let calls = std::sync::atomic::AtomicU32::new(0);
        let stale = super::wait_for_authenticated_runtime_ready(
            port,
            "test-bootstrap-secret",
            Duration::from_secs(10),
            Duration::from_millis(20),
            || calls.fetch_add(1, Ordering::SeqCst) < 2,
        );
        assert!(!stale);

        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
    }
}

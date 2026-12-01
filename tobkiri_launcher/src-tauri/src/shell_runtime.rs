//! Presentation-only runtime for a verified Profile-selected Shell artifact.
//!
//! This process deliberately does not start the Launcher Host Broker, Kernel,
//! Application guardian, tray, or any Host command surface. It only consumes a
//! one-shot authenticated runtime-profile handoff and presents that loopback
//! origin in its WebView.

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use log::{error, warn};
use tauri::{webview::PageLoadEvent, AppHandle, Manager};

use crate::navigation_is_allowed;
use crate::shell_handoff::{
    consume_shell_handoff, handoff_path_from_os_args, handoff_path_from_strings,
    write_shell_handoff_receipt, LauncherProcessIdentity, ShellHandoffReceiptIdentity,
    ShellHandoffReceiptStatus, DOCUMENT_QUERY_KEY,
};

const SHELL_ADMISSION_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellRuntimeBinding {
    launcher_process: LauncherProcessIdentity,
    runtime_port: u16,
    identity: crate::host_contract::ExecutionProfileIdentity,
    catalog_revision: String,
    artifact: crate::shell_handoff::ShellArtifactIdentity,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ShellNavigationState {
    binding: Option<ShellRuntimeBinding>,
    allowed_runtime_ports: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellHandoffAdmission {
    Initial,
    Exact,
    RotationRequired,
}

impl ShellNavigationState {
    fn admission(
        &self,
        handoff: &crate::shell_handoff::ValidatedShellHandoff,
    ) -> ShellHandoffAdmission {
        let proposed = ShellRuntimeBinding {
            launcher_process: handoff.launcher_process,
            runtime_port: handoff.runtime_port,
            identity: handoff.identity.clone(),
            catalog_revision: handoff.catalog_revision.clone(),
            artifact: handoff.artifact.clone(),
        };
        if let Some(current) = self.binding.as_ref() {
            if current != &proposed {
                return ShellHandoffAdmission::RotationRequired;
            }
            return ShellHandoffAdmission::Exact;
        }

        ShellHandoffAdmission::Initial
    }

    fn stage_initial(&mut self, handoff: &crate::shell_handoff::ValidatedShellHandoff) {
        self.allowed_runtime_ports = vec![handoff.runtime_port];
        self.binding = Some(ShellRuntimeBinding {
            launcher_process: handoff.launcher_process,
            runtime_port: handoff.runtime_port,
            identity: handoff.identity.clone(),
            catalog_revision: handoff.catalog_revision.clone(),
            artifact: handoff.artifact.clone(),
        });
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum ShellHandoffLifecycle {
    #[default]
    Idle,
    Admitting(PendingHandoff),
    RotationPending(ShellHandoffReceiptIdentity),
    Exiting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingHandoff {
    receipt: ShellHandoffReceiptIdentity,
    document: Option<DocumentLoad>,
    shown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentLoad {
    url: tauri::Url,
    phase: DocumentPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentPhase {
    Pending,
    Committed,
    Finished,
}

enum BeginHandoff {
    Apply(ShellHandoffReceiptIdentity),
    Rotate,
}

fn begin_validated_handoff(
    handoff: crate::shell_handoff::ValidatedShellHandoff,
    navigation_state: &Arc<Mutex<ShellNavigationState>>,
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
) -> Result<(BeginHandoff, tauri::Url)> {
    let mut lifecycle = lifecycle
        .lock()
        .map_err(|error| anyhow!("Shell handoff lifecycle lock is poisoned: {error}"))?;
    if *lifecycle != ShellHandoffLifecycle::Idle {
        return Err(anyhow!("Shell handoff transaction is already active"));
    }
    let mut navigation = navigation_state
        .lock()
        .map_err(|error| anyhow!("Shell navigation state lock is poisoned: {error}"))?;
    let admission = navigation.admission(&handoff);
    if admission == ShellHandoffAdmission::RotationRequired {
        *lifecycle = ShellHandoffLifecycle::RotationPending(handoff.receipt);
        return Ok((BeginHandoff::Rotate, handoff.runtime_url));
    }

    if admission == ShellHandoffAdmission::Initial {
        // The navigation guard must know the admitted port before Tauri
        // evaluates navigation. Failure after this irreversible process-local
        // commit exits the Shell instead of weakening or rebinding it.
        navigation.stage_initial(&handoff);
    }
    let receipt = handoff.receipt;
    let runtime_url = handoff.runtime_url;
    *lifecycle = ShellHandoffLifecycle::Admitting(PendingHandoff {
        receipt: receipt.clone(),
        document: handoff.main_document.map(|url| DocumentLoad {
            url,
            phase: DocumentPhase::Pending,
        }),
        shown: false,
    });
    Ok((BeginHandoff::Apply(receipt), runtime_url))
}

fn publish_completed_handoff(
    lifecycle: &mut ShellHandoffLifecycle,
    write_receipt: impl FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
) -> Result<()> {
    let ShellHandoffLifecycle::Admitting(active) = lifecycle else {
        return Ok(());
    };
    if !active.shown {
        return Ok(());
    }
    let status = match &active.document {
        Some(document) if document.phase == DocumentPhase::Finished => {
            ShellHandoffReceiptStatus::MainDocumentLoaded
        }
        Some(_) => return Ok(()),
        None => ShellHandoffReceiptStatus::BindingAdmitted,
    };
    let result = write_receipt(&active.receipt, status);
    *lifecycle = if result.is_ok() {
        ShellHandoffLifecycle::Idle
    } else {
        ShellHandoffLifecycle::Exiting
    };
    result
}

fn mark_handoff_window_shown(
    lifecycle: &Mutex<ShellHandoffLifecycle>,
    receipt: &ShellHandoffReceiptIdentity,
    write_receipt: impl FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
) -> Result<()> {
    let mut lifecycle = lifecycle
        .lock()
        .map_err(|_| anyhow!("Shell handoff lifecycle lock is poisoned"))?;
    match &mut *lifecycle {
        ShellHandoffLifecycle::Admitting(active) if active.receipt == *receipt => {
            active.shown = true;
        }
        _ => return Err(anyhow!("Shell handoff admission is no longer active")),
    }
    publish_completed_handoff(&mut lifecycle, write_receipt)
}

fn observe_main_document(
    lifecycle: &Mutex<ShellHandoffLifecycle>,
    event: PageLoadEvent,
    url: &tauri::Url,
    write_receipt: impl FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
) -> Result<bool> {
    let mut lifecycle = lifecycle
        .lock()
        .map_err(|_| anyhow!("Shell handoff lifecycle lock is poisoned"))?;
    let ShellHandoffLifecycle::Admitting(active) = &mut *lifecycle else {
        return Ok(false);
    };
    let Some(document) = active.document.as_mut() else {
        return Ok(false);
    };
    match event {
        PageLoadEvent::Started => {
            // On macOS Wry maps this to WebKit's main navigation commit.
            document.phase = if &document.url == url {
                DocumentPhase::Committed
            } else {
                DocumentPhase::Pending
            };
            Ok(false)
        }
        PageLoadEvent::Finished
            if document.phase == DocumentPhase::Committed && &document.url == url =>
        {
            document.phase = DocumentPhase::Finished;
            publish_completed_handoff(&mut lifecycle, write_receipt)?;
            Ok(true)
        }
        PageLoadEvent::Finished => Ok(false),
    }
}

fn expire_pending_admission(
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
    receipt: &ShellHandoffReceiptIdentity,
) -> Result<bool> {
    let mut lifecycle = lifecycle
        .lock()
        .map_err(|error| anyhow!("Shell handoff lifecycle lock is poisoned: {error}"))?;
    match &*lifecycle {
        ShellHandoffLifecycle::Admitting(active) if active.receipt == *receipt => {
            *lifecycle = ShellHandoffLifecycle::Exiting;
            Ok(true)
        }
        _ => return Ok(false),
    }
}

fn pending_admission_is_active(
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
    receipt: &ShellHandoffReceiptIdentity,
) -> Result<bool> {
    let lifecycle = lifecycle
        .lock()
        .map_err(|error| anyhow!("Shell handoff lifecycle lock is poisoned: {error}"))?;
    Ok(matches!(
        &*lifecycle,
        ShellHandoffLifecycle::Admitting(active) if active.receipt == *receipt
    ))
}

fn apply_validated_handoff<U, E, T, W>(
    handoff: crate::shell_handoff::ValidatedShellHandoff,
    navigation_state: &Arc<Mutex<ShellNavigationState>>,
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
    apply_ui: U,
    request_exit: E,
    schedule_timeout: T,
    write_receipt: W,
) -> Result<()>
where
    U: FnOnce(&tauri::Url) -> Result<()>,
    E: Fn(),
    T: FnOnce(ShellHandoffReceiptIdentity),
    W: FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
{
    let (begin, runtime_url) = begin_validated_handoff(handoff, navigation_state, lifecycle)?;
    let BeginHandoff::Apply(receipt) = begin else {
        request_exit();
        return Ok(());
    };
    schedule_timeout(receipt.clone());
    if !pending_admission_is_active(lifecycle, &receipt)? {
        request_exit();
        return Err(anyhow!("Shell handoff admission timed out"));
    }
    if let Err(error) = apply_ui(&runtime_url) {
        let _ = expire_pending_admission(lifecycle, &receipt)?;
        request_exit();
        return Err(error);
    }
    if let Err(error) = mark_handoff_window_shown(lifecycle, &receipt, write_receipt) {
        let _ = expire_pending_admission(lifecycle, &receipt)?;
        request_exit();
        return Err(error);
    }
    Ok(())
}

fn apply_handoff(
    app: &AppHandle,
    path: &Path,
    navigation_state: &Arc<Mutex<ShellNavigationState>>,
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
) -> Result<()> {
    let lifecycle_for_timeout = Arc::clone(lifecycle);
    let app_for_timeout = app.clone();
    let handoff = consume_shell_handoff(path)?;
    let initial_binding = navigation_state
        .lock()
        .map_err(|error| anyhow!("Shell navigation state lock is poisoned: {error}"))?
        .binding
        .is_none();
    if initial_binding {
        spawn_launcher_exit_monitor(app.clone(), handoff.launcher_process)?;
    }
    apply_validated_handoff(
        handoff,
        navigation_state,
        lifecycle,
        |runtime_url| {
            let window = app
                .get_webview_window("main")
                .context("Tobkiri Shell main window is unavailable")?;
            crate::task_pet_window::bind(
                app.state::<crate::task_pet_window::SharedPetState>()
                    .inner(),
                runtime_url
                    .port()
                    .context("Shell runtime port is unavailable")?,
                &navigation_state
                    .lock()
                    .map_err(|error| anyhow!(error.to_string()))?
                    .binding
                    .as_ref()
                    .context("Shell binding is unavailable")?
                    .identity
                    .profile_id,
            )
            .map_err(anyhow::Error::msg)?;
            window
                .navigate(runtime_url.clone())
                .context("Tobkiri Shell failed to schedule the verified runtime navigation")?;
            window
                .unminimize()
                .context("Tobkiri Shell failed to unminimize its main window")?;
            window
                .show()
                .context("Tobkiri Shell failed to show its main window")?;
            window
                .set_focus()
                .context("Tobkiri Shell failed to focus its main window")
        },
        || app.exit(0),
        move |receipt| {
            let _ = std::thread::spawn(move || {
                std::thread::sleep(SHELL_ADMISSION_TIMEOUT);
                match expire_pending_admission(&lifecycle_for_timeout, &receipt) {
                    Ok(true) => app_for_timeout.exit(1),
                    Ok(false) => {}
                    Err(error) => {
                        warn!("Tobkiri Shell admission timeout failed closed: {error:#}");
                        app_for_timeout.exit(1);
                    }
                }
            });
        },
        write_shell_handoff_receipt,
    )
}

fn clean_document_url(webview: &tauri::Webview, observed: &tauri::Url) {
    let mut clean = observed.clone();
    clean.set_query(None);
    let (Ok(observed), Ok(clean), Ok(marker_key)) = (
        serde_json::to_string(observed.as_str()),
        serde_json::to_string(clean.as_str()),
        serde_json::to_string(DOCUMENT_QUERY_KEY),
    ) else {
        return;
    };
    // Use replaceState on the exact loaded document. Delayed cleanup of a
    // previous handoff must not alter a subsequent navigation.
    let _ = webview.eval(format!(
        "(() => {{
            const url = new URL(location.href);
            if (url.href === {observed} && url.searchParams.has({marker_key})) {{
                history.replaceState(history.state, '', {clean});
            }}
        }})();"
    ));
}

#[cfg(target_os = "macos")]
struct LauncherExitWatcher {
    queue: std::os::fd::RawFd,
    launcher_process: LauncherProcessIdentity,
}

#[cfg(target_os = "macos")]
impl LauncherExitWatcher {
    fn register(launcher_process: LauncherProcessIdentity) -> Result<Self> {
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to create Launcher lifetime watcher");
        }
        let watcher = Self {
            queue,
            launcher_process,
        };
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = launcher_process.pid as _;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT;
        change.fflags = libc::NOTE_EXIT;
        let registered = unsafe {
            libc::kevent(
                watcher.queue,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if registered != 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to bind Shell to the Launcher lifetime");
        }
        // Register first so kqueue binds the kernel process object, then
        // compare its non-reusable start time. This closes both sides of the
        // exit/PID-reuse race around registration.
        if crate::shell_handoff::process_identity(launcher_process.pid)? != launcher_process {
            return Err(anyhow!("Shell handoff Launcher process identity changed"));
        }
        Ok(watcher)
    }

    fn wait(self) -> Result<()> {
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let observed = unsafe {
            libc::kevent(
                self.queue,
                std::ptr::null(),
                0,
                &mut event,
                1,
                std::ptr::null(),
            )
        };
        if observed != 1 {
            return Err(std::io::Error::last_os_error())
                .context("Launcher lifetime watcher stopped unexpectedly");
        }
        if event.flags & libc::EV_ERROR != 0 {
            return Err(std::io::Error::from_raw_os_error(event.data as i32))
                .context("Launcher lifetime watcher reported an error");
        }
        if event.ident != self.launcher_process.pid as usize
            || event.filter != libc::EVFILT_PROC
            || event.fflags & libc::NOTE_EXIT == 0
        {
            return Err(anyhow!(
                "Launcher lifetime watcher returned an invalid event"
            ));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drop for LauncherExitWatcher {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.queue);
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_launcher_exit_monitor(
    app: AppHandle,
    launcher_process: LauncherProcessIdentity,
) -> Result<()> {
    let watcher = LauncherExitWatcher::register(launcher_process)?;
    std::thread::Builder::new()
        .name("tobkiri-shell-launcher-lifetime".to_string())
        .spawn(move || match watcher.wait() {
            Ok(()) => app.exit(0),
            Err(error) => {
                error!("Tobkiri Shell Launcher lifetime watcher failed closed: {error:#}");
                app.exit(1);
            }
        })
        .context("failed to start Launcher lifetime watcher")?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn spawn_launcher_exit_monitor(
    _app: AppHandle,
    _launcher_process: LauncherProcessIdentity,
) -> Result<()> {
    Ok(())
}

fn consume_and_apply_handoff<C, U, E, T, W>(
    path: &Path,
    navigation_state: &Arc<Mutex<ShellNavigationState>>,
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
    consume: C,
    apply_ui: U,
    request_exit: E,
    schedule_timeout: T,
    write_receipt: W,
) -> Result<()>
where
    C: FnOnce(&Path) -> Result<crate::shell_handoff::ValidatedShellHandoff>,
    U: FnOnce(&tauri::Url) -> Result<()>,
    E: Fn(),
    T: FnOnce(ShellHandoffReceiptIdentity),
    W: FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
{
    let handoff = consume(path)?;
    apply_validated_handoff(
        handoff,
        navigation_state,
        lifecycle,
        apply_ui,
        request_exit,
        schedule_timeout,
        write_receipt,
    )
}

fn reject_initial_handoff<E>(error: &anyhow::Error, request_exit: E)
where
    E: FnOnce(i32),
{
    // Do not propagate a setup-hook error. Tauri 2.10.x executes setup during
    // applicationDidFinishLaunching on macOS; unwinding through that Objective-C
    // callback aborts the process instead of producing a controlled failure.
    // The error is structural only; the authenticated URL is never logged.
    error!("Tobkiri Shell handoff rejected: {error:#}");
    request_exit(1);
}

fn publish_rotation_receipt_on_exit<W>(
    lifecycle: &Arc<Mutex<ShellHandoffLifecycle>>,
    write_receipt: W,
) -> Result<()>
where
    W: FnOnce(&ShellHandoffReceiptIdentity, ShellHandoffReceiptStatus) -> Result<()>,
{
    let mut lifecycle = lifecycle
        .lock()
        .map_err(|error| anyhow!("Shell handoff lifecycle lock is poisoned: {error}"))?;
    let pending = match &*lifecycle {
        ShellHandoffLifecycle::RotationPending(receipt) => Some(receipt.clone()),
        _ => None,
    };
    *lifecycle = ShellHandoffLifecycle::Exiting;
    drop(lifecycle);
    if let Some(receipt) = pending {
        write_receipt(&receipt, ShellHandoffReceiptStatus::RotationRequired)?;
    }
    Ok(())
}

pub(crate) fn run(context: tauri::Context<tauri::Wry>) {
    // The presentation Shell is a distinct process and does not pass through
    // the Launcher's logger initialization. Without its own initialization,
    // fail-closed handoff rejection and lifetime diagnostics disappear,
    // leaving the Launcher with only a receipt timeout.
    let _ = env_logger::try_init();
    let navigation_state = Arc::new(Mutex::new(ShellNavigationState::default()));
    let pet_state = Arc::new(Mutex::new(crate::task_pet_window::PetState::default()));
    let pet_navigation = pet_state.clone();
    let lifecycle = Arc::new(Mutex::new(ShellHandoffLifecycle::default()));
    let state_for_navigation_guard = Arc::clone(&navigation_state);
    let state_for_forwarded_handoff = Arc::clone(&navigation_state);
    let lifecycle_for_forwarded_handoff = Arc::clone(&lifecycle);
    let state_for_initial_handoff = Arc::clone(&navigation_state);
    let lifecycle_for_initial_handoff = Arc::clone(&lifecycle);
    let lifecycle_for_webview = Arc::clone(&lifecycle);
    let initial_args = std::env::args_os().collect::<Vec<OsString>>();

    let builder = tauri::Builder::default()
        .manage(pet_state)
        .invoke_handler(tauri::generate_handler![
            crate::task_pet_window::sync_task_pet,
            crate::task_pet_window::task_pet_context,
            crate::task_pet_window::drag_task_pet,
            crate::task_pet_window::hide_task_pet,
        ])
        .plugin(tauri_plugin_single_instance::init(
            move |app, args, _cwd| {
                let result = handoff_path_from_strings(&args).and_then(|path| {
                    apply_handoff(
                        app,
                        &path,
                        &state_for_forwarded_handoff,
                        &lifecycle_for_forwarded_handoff,
                    )
                });
                if let Err(error) = result {
                    warn!("Forwarded Tobkiri Shell handoff rejected: {error:#}");
                }
            },
        ))
        .plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("shell-nav-guard")
                .on_navigation(move |webview, url| {
                    if webview.label() == crate::task_pet_window::LABEL {
                        return crate::task_pet_window::navigation_allowed(&pet_navigation, url);
                    }
                    let allowed_ports = state_for_navigation_guard
                        .lock()
                        .map(|state| state.allowed_runtime_ports.clone())
                        .unwrap_or_default();
                    navigation_is_allowed(
                        url.scheme(),
                        url.host_str().unwrap_or(""),
                        url.port_or_known_default(),
                        &allowed_ports,
                    )
                })
                .on_page_load(move |webview, payload| {
                    if webview.label() != "main"
                        || !webview.url().is_ok_and(|url| &url == payload.url())
                    {
                        return;
                    }
                    match observe_main_document(
                        &lifecycle_for_webview,
                        payload.event(),
                        payload.url(),
                        write_shell_handoff_receipt,
                    ) {
                        Ok(true) => clean_document_url(webview, payload.url()),
                        Ok(false) => {}
                        Err(error) => {
                            warn!("Tobkiri Shell document handoff failed: {error:#}");
                            webview.app_handle().exit(1);
                        }
                    }
                })
                .build(),
        )
        .manage(Arc::clone(&navigation_state))
        .setup(move |app| {
            match handoff_path_from_os_args(initial_args.clone()).and_then(|path| {
                apply_handoff(
                    app.handle(),
                    &path,
                    &state_for_initial_handoff,
                    &lifecycle_for_initial_handoff,
                )
            }) {
                Ok(()) => {}
                Err(error) => reject_initial_handoff(&error, |code| app.handle().exit(code)),
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == crate::task_pet_window::LABEL {
                    api.prevent_close();
                    if let Some(pet) = window
                        .app_handle()
                        .get_webview_window(crate::task_pet_window::LABEL)
                    {
                        let state = window
                            .app_handle()
                            .state::<crate::task_pet_window::SharedPetState>();
                        let _ = crate::task_pet_window::hide_on_main_thread(&pet, state.inner());
                    }
                    return;
                }
                if !crate::task_pet_window::closes_shell(window.label()) {
                    return;
                }
                // The Shell owns no background work. Exit instead of leaving a
                // hidden process that could retain a stale authenticated URL.
                window.app_handle().exit(0);
            }
        });

    let app = match builder.build(context) {
        Ok(app) => app,
        Err(error) => {
            error!("Tobkiri Shell construction failed: {error:#}");
            std::process::exit(1);
        }
    };

    app.run(move |app_handle, event| {
        if matches!(&event, tauri::RunEvent::Exit) {
            // Tauri invokes plugin RunEvent hooks before this callback. The
            // single-instance plugin has therefore released its OS singleton
            // before the Launcher can observe this receipt.
            if let Err(error) =
                publish_rotation_receipt_on_exit(&lifecycle, write_shell_handoff_receipt)
            {
                error!("Tobkiri Shell rotation receipt failed: {error:#}");
            }
        }
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } = event
        {
            if let Some(window) = app_handle.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app_handle, event);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell_handoff::{
        LauncherProcessIdentity, ShellArtifactIdentity, ShellHandoffReceiptIdentity,
        ValidatedShellHandoff,
    };
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;
    use tauri::Url;

    fn handoff(code: char, receipt_nonce: char) -> ValidatedShellHandoff {
        ValidatedShellHandoff {
            launcher_process: LauncherProcessIdentity {
                pid: std::process::id(),
                start_tvsec: 1,
                start_tvusec: 2,
            },
            runtime_url: Url::parse(&format!(
                "http://127.0.0.1:8766/?code={}",
                code.to_string().repeat(64)
            ))
            .unwrap(),
            main_document: None,
            runtime_port: 8766,
            identity: crate::host_contract::ExecutionProfileIdentity::new(
                "profile-a",
                format!("sha256:{}", "a".repeat(64)),
                "activation:profile-a-2026",
                format!("sha256:{}", "b".repeat(64)),
            )
            .unwrap(),
            catalog_revision: format!("sha256:{}", "c".repeat(64)),
            artifact: ShellArtifactIdentity {
                provider_id: "fixture.shell".into(),
                artifact_id: "fixture.shell.macos-arm64".into(),
                artifact_digest: format!("sha256:{}", "d".repeat(64)),
                entrypoint_digest: format!("sha256:{}", "e".repeat(64)),
            },
            receipt: ShellHandoffReceiptIdentity {
                root: PathBuf::from("/private/fixture"),
                handoff_nonce: "H".repeat(40),
                receipt_nonce: receipt_nonce.to_string().repeat(40),
                process_receipt: false,
                wait_for_main_document: false,
            },
        }
    }

    fn states() -> (
        Arc<Mutex<ShellNavigationState>>,
        Arc<Mutex<ShellHandoffLifecycle>>,
    ) {
        (
            Arc::new(Mutex::new(ShellNavigationState::default())),
            Arc::new(Mutex::new(ShellHandoffLifecycle::Idle)),
        )
    }

    fn bound_states() -> (
        Arc<Mutex<ShellNavigationState>>,
        Arc<Mutex<ShellHandoffLifecycle>>,
    ) {
        let states = states();
        states.0.lock().unwrap().stage_initial(&handoff('a', 'R'));
        states
    }

    fn document_handoff(code: char, nonce: char) -> ValidatedShellHandoff {
        let mut input = handoff(code, nonce);
        input.runtime_url.set_path("/p/profile-a/chat");
        input
            .runtime_url
            .query_pairs_mut()
            .append_pair(DOCUMENT_QUERY_KEY, &nonce.to_string().repeat(40));
        let mut document = input.runtime_url.clone();
        document.set_query(None);
        document
            .query_pairs_mut()
            .append_pair(DOCUMENT_QUERY_KEY, &nonce.to_string().repeat(40));
        input.main_document = Some(document);
        input.receipt.process_receipt = true;
        input.receipt.wait_for_main_document = true;
        input
    }

    #[test]
    fn core_handoff_needs_a_fresh_commit_and_finish_of_the_main_document() {
        let (navigation, lifecycle) = bound_states();
        let handoff = document_handoff('b', 'S');
        let active = handoff.receipt.clone();
        let bootstrap = handoff.runtime_url.clone();
        let document = handoff.main_document.clone().unwrap();
        let mut wrong_profile = document.clone();
        wrong_profile.set_path("/p/profile-b/chat");
        let mut wrong_port = document.clone();
        wrong_port.set_port(Some(8767)).unwrap();
        let previous = document_handoff('a', 'R').main_document.unwrap();

        apply_validated_handoff(
            handoff,
            &navigation,
            &lifecycle,
            |_| Ok(()),
            || panic!("Core handoff requested exit"),
            |_| {},
            |_, _| panic!("receipt before WebKit finished"),
        )
        .unwrap();
        for irrelevant in [&bootstrap, &wrong_profile, &wrong_port, &previous] {
            for event in [PageLoadEvent::Started, PageLoadEvent::Finished] {
                assert!(
                    !observe_main_document(&lifecycle, event, irrelevant, |_, _| {
                        panic!("unrelated document counted for the new handoff")
                    })
                    .unwrap()
                );
            }
        }
        assert!(
            !observe_main_document(&lifecycle, PageLoadEvent::Finished, &document, |_, _| {
                panic!("finish without a current commit")
            })
            .unwrap()
        );
        assert!(
            !observe_main_document(&lifecycle, PageLoadEvent::Started, &document, |_, _| {
                panic!("commit is not a finish")
            })
            .unwrap()
        );
        assert!(observe_main_document(
            &lifecycle,
            PageLoadEvent::Finished,
            &document,
            |receipt, status| {
                assert_eq!(*receipt, active);
                assert_eq!(status, ShellHandoffReceiptStatus::MainDocumentLoaded);
                Ok(())
            }
        )
        .unwrap());
        assert!(
            !observe_main_document(&lifecycle, PageLoadEvent::Finished, &document, |_, _| {
                panic!("duplicate receipt")
            })
            .unwrap()
        );
    }

    #[test]
    fn core_handoff_records_a_fast_finish_before_show_but_discards_it_on_expiry() {
        let (navigation, lifecycle) = bound_states();
        let handoff = document_handoff('b', 'S');
        let active = handoff.receipt.clone();
        let document = handoff.main_document.clone().unwrap();
        begin_validated_handoff(handoff, &navigation, &lifecycle).unwrap();
        let no_receipt = |_: &ShellHandoffReceiptIdentity, _| panic!("window was never shown");
        assert!(
            !observe_main_document(&lifecycle, PageLoadEvent::Started, &document, no_receipt)
                .unwrap()
        );
        assert!(
            observe_main_document(&lifecycle, PageLoadEvent::Finished, &document, no_receipt)
                .unwrap()
        );
        assert!(expire_pending_admission(&lifecycle, &active).unwrap());
        assert!(mark_handoff_window_shown(&lifecycle, &active, no_receipt).is_err());
        assert!(
            !observe_main_document(&lifecycle, PageLoadEvent::Finished, &document, no_receipt)
                .unwrap()
        );
    }

    #[test]
    fn exact_forwarded_handoff_emits_binding_admitted_after_ui_requests_succeed() {
        let (navigation, lifecycle) = bound_states();
        let before = navigation.lock().unwrap().clone();
        let forwarded = handoff('b', 'S');
        let expected_url = forwarded.runtime_url.clone();
        let ui_applied = Cell::new(false);
        let writes = RefCell::new(Vec::new());
        apply_validated_handoff(
            forwarded,
            &navigation,
            &lifecycle,
            |runtime_url| {
                assert_eq!(runtime_url, &expected_url);
                assert!(matches!(
                    *lifecycle.lock().unwrap(),
                    ShellHandoffLifecycle::Admitting(_)
                ));
                ui_applied.set(true);
                Ok(())
            },
            || panic!("exact handoff requested exit"),
            |_| {},
            |_, status| {
                assert!(ui_applied.get());
                writes.borrow_mut().push(status);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *writes.borrow(),
            vec![ShellHandoffReceiptStatus::BindingAdmitted]
        );
        assert_eq!(*navigation.lock().unwrap(), before);
        assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Idle);

        let scheduled = RefCell::new(None);
        apply_validated_handoff(
            handoff('d', 'U'),
            &navigation,
            &lifecycle,
            |_| Ok(()),
            || panic!("next exact handoff requested exit"),
            |receipt| *scheduled.borrow_mut() = Some(receipt),
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(
            !expire_pending_admission(&lifecycle, scheduled.borrow().as_ref().unwrap()).unwrap()
        );
    }

    #[test]
    fn every_forwarded_binding_mismatch_preserves_state_and_requests_rotation() {
        let cases: &[(&str, fn(&mut ValidatedShellHandoff))] = &[
            ("Launcher process", |value| {
                value.launcher_process.start_tvusec =
                    value.launcher_process.start_tvusec.saturating_add(1)
            }),
            ("port", |value| value.runtime_port = 9876),
            ("profile", |value| {
                value.identity.profile_id = "profile-b".into()
            }),
            ("profile revision", |value| {
                value.identity.profile_revision = format!("sha256:{}", "f".repeat(64))
            }),
            ("activation", |value| {
                value.identity.activation_id = "activation:profile-a-2027".into()
            }),
            ("plan", |value| {
                value.identity.plan_digest = format!("sha256:{}", "f".repeat(64))
            }),
            ("catalog", |value| {
                value.catalog_revision = format!("sha256:{}", "f".repeat(64))
            }),
            ("provider", |value| {
                value.artifact.provider_id = "other.shell".into()
            }),
            ("artifact", |value| {
                value.artifact.artifact_id = "other.artifact".into()
            }),
            ("artifact digest", |value| {
                value.artifact.artifact_digest = format!("sha256:{}", "f".repeat(64))
            }),
            ("entrypoint digest", |value| {
                value.artifact.entrypoint_digest = format!("sha256:{}", "f".repeat(64))
            }),
        ];
        for (label, mutate) in cases {
            let (navigation, lifecycle) = bound_states();
            let before = navigation.lock().unwrap().clone();
            let mut forwarded = handoff('b', 'S');
            mutate(&mut forwarded);
            let exit_requested = Cell::new(false);
            let receipt_written = Cell::new(false);
            apply_validated_handoff(
                forwarded,
                &navigation,
                &lifecycle,
                |_| panic!("mismatched {label} navigated"),
                || exit_requested.set(true),
                |_| panic!("rotation scheduled admission timeout"),
                |_, _| {
                    receipt_written.set(true);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(*navigation.lock().unwrap(), before, "{label}");
            assert!(matches!(
                *lifecycle.lock().unwrap(),
                ShellHandoffLifecycle::RotationPending(_)
            ));
            assert!(exit_requested.get(), "{label}");
            assert!(!receipt_written.get(), "{label}");

            let exact_exit = Cell::new(false);
            assert!(apply_validated_handoff(
                handoff('c', 'T'),
                &navigation,
                &lifecycle,
                |_| panic!("exact handoff navigated while rotation pending"),
                || exact_exit.set(true),
                |_| {},
                |_, _| panic!("exact handoff admitted while rotation pending"),
            )
            .is_err());
            assert!(!exact_exit.get(), "{label}");
            assert!(!receipt_written.get(), "{label}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launcher_exit_watcher_rejects_changed_identity_and_observes_exact_process_exit() {
        let mut wrong = crate::shell_handoff::process_identity(std::process::id()).unwrap();
        wrong.start_tvusec = wrong.start_tvusec.saturating_add(1);
        assert!(LauncherExitWatcher::register(wrong).is_err());

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let identity = crate::shell_handoff::process_identity(child.id()).unwrap();
        let watcher = LauncherExitWatcher::register(identity).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        watcher.wait().unwrap();
    }

    #[test]
    fn ui_failure_requests_exit_without_a_receipt_for_initial_and_exact_handoffs() {
        for initially_bound in [false, true] {
            let (navigation, lifecycle) = if initially_bound {
                bound_states()
            } else {
                states()
            };
            let exit_requested = Cell::new(false);
            let receipt_written = Cell::new(false);
            assert!(apply_validated_handoff(
                handoff('b', 'S'),
                &navigation,
                &lifecycle,
                |_| Err(anyhow!("injected focus failure")),
                || exit_requested.set(true),
                |_| {},
                |_, _| {
                    receipt_written.set(true);
                    Ok(())
                },
            )
            .is_err());
            assert!(exit_requested.get());
            assert!(!receipt_written.get());
            assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Exiting);
            assert!(navigation.lock().unwrap().binding.is_some());
        }
    }

    #[test]
    fn receipt_publication_failure_requests_exit_and_releases_the_gate() {
        let (navigation, lifecycle) = states();
        let exit_requested = Cell::new(false);
        assert!(apply_validated_handoff(
            handoff('a', 'R'),
            &navigation,
            &lifecycle,
            |_| Ok(()),
            || exit_requested.set(true),
            |_| {},
            |_, status| {
                assert_eq!(status, ShellHandoffReceiptStatus::BindingAdmitted);
                Err(anyhow!("injected receipt publication failure"))
            },
        )
        .is_err());
        assert!(exit_requested.get());
        assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Exiting);
    }

    #[test]
    fn concurrent_initial_handoffs_are_serialized() {
        let (navigation, lifecycle) = states();
        let first = handoff('a', 'R');
        let second_ui = Cell::new(false);
        let second_exit = Cell::new(false);
        let first_written = Cell::new(false);
        apply_validated_handoff(
            first,
            &navigation,
            &lifecycle,
            |_| {
                assert!(apply_validated_handoff(
                    handoff('b', 'S'),
                    &navigation,
                    &lifecycle,
                    |_| {
                        second_ui.set(true);
                        Ok(())
                    },
                    || second_exit.set(true),
                    |_| panic!("second handoff scheduled a timeout"),
                    |_, _| panic!("second handoff emitted a receipt"),
                )
                .is_err());
                Ok(())
            },
            || panic!("initial handoff requested rotation"),
            |_| {},
            |_, status| {
                assert_eq!(status, ShellHandoffReceiptStatus::BindingAdmitted);
                first_written.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(first_written.get());
        assert!(!second_ui.get());
        assert!(!second_exit.get());
        assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Idle);
    }

    #[test]
    fn admission_timeout_requests_exit_and_cannot_publish_later() {
        let (navigation, lifecycle) = states();
        let exit_requested = Cell::new(false);
        let ui_applied = Cell::new(false);
        let receipt_written = Cell::new(false);
        assert!(apply_validated_handoff(
            handoff('a', 'R'),
            &navigation,
            &lifecycle,
            |_| {
                ui_applied.set(true);
                Ok(())
            },
            || exit_requested.set(true),
            |receipt| assert!(expire_pending_admission(&lifecycle, &receipt).unwrap()),
            |_, _| {
                receipt_written.set(true);
                Ok(())
            },
        )
        .is_err());
        assert!(exit_requested.get());
        assert!(!ui_applied.get());
        assert!(!receipt_written.get());
        assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Exiting);
        publish_rotation_receipt_on_exit(&lifecycle, |_, _| {
            panic!("timed-out admission emitted a receipt")
        })
        .unwrap();
    }

    #[test]
    fn invalid_forwarded_input_cannot_kill_or_rebind_a_healthy_shell() {
        let (navigation, lifecycle) = bound_states();
        let before = navigation.lock().unwrap().clone();
        let ui_applied = Cell::new(false);
        let exit_requested = Cell::new(false);
        let receipt_written = Cell::new(false);
        let result = consume_and_apply_handoff(
            Path::new("invalid-handoff"),
            &navigation,
            &lifecycle,
            |_| Err(anyhow!("injected invalid handoff")),
            |_| {
                ui_applied.set(true);
                Ok(())
            },
            || exit_requested.set(true),
            |_| {},
            |_, _| {
                receipt_written.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!ui_applied.get());
        assert!(!exit_requested.get());
        assert!(!receipt_written.get());
        assert_eq!(*navigation.lock().unwrap(), before);
        assert_eq!(*lifecycle.lock().unwrap(), ShellHandoffLifecycle::Idle);
    }

    #[test]
    fn invalid_initial_handoff_requests_process_exit() {
        let exit_code = Cell::new(None);
        reject_initial_handoff(&anyhow!("injected invalid initial handoff"), |code| {
            exit_code.set(Some(code))
        });
        assert_eq!(exit_code.get(), Some(1));
    }

    #[test]
    fn rotation_receipt_is_published_only_from_exit_handler() {
        let (navigation, lifecycle) = bound_states();
        let mut forwarded = handoff('b', 'S');
        forwarded.runtime_port = 9999;
        let writes = RefCell::new(Vec::new());
        apply_validated_handoff(
            forwarded,
            &navigation,
            &lifecycle,
            |_| panic!("rotation navigated"),
            || {},
            |_| {},
            |_, status| {
                writes.borrow_mut().push(status);
                Ok(())
            },
        )
        .unwrap();
        assert!(writes.borrow().is_empty());

        publish_rotation_receipt_on_exit(&lifecycle, |_, status| {
            writes.borrow_mut().push(status);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *writes.borrow(),
            vec![ShellHandoffReceiptStatus::RotationRequired]
        );
        publish_rotation_receipt_on_exit(&lifecycle, |_, status| {
            writes.borrow_mut().push(status);
            Ok(())
        })
        .unwrap();
        assert_eq!(writes.borrow().len(), 1);
    }
}

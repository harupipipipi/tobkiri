//! Native transport for a single Core Gate request in the Launcher approval window.

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager, Url, WebviewWindow, WindowEvent};
use tobkiri_core::{ApprovalAnswer, ApprovalPrompt, Digest, Risk};
use tobkiri_gate::{ControlKind, ControlReservation, CoreControl};
use tobkiri_launcher_panel_auth::{
    ApprovalAssetStop, PanelAuthBinding, PanelCaptureStatus, PanelListener, ProfilePanelHost,
};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::{
    native_harness_bootstrap::{
        AdmittedCorePresentation, BundledApprovalAssets, BundledProfileHost, NativeRuntimeState,
    },
    open_authority_approval_window_at_url, run_ui_work_on_main_thread, ShutdownState,
    AUTHORITY_APPROVAL_WINDOW_LABEL,
};

const ASK_TIMEOUT: Duration = Duration::from_secs(180);
const DANGEROUS_CONFIRMATION: &str = "この操作を承認";
const UNAVAILABLE: &str = "Core approval is unavailable";

#[derive(Clone, Serialize)]
pub(crate) struct ApprovalDocument {
    request_id: String,
    request_snapshot_digest: String,
    state: &'static str,
    expires_at: u64,
    typed_confirmation_required: bool,
    typed_confirmation_digest: Option<String>,
    redacted_metadata: BTreeMap<&'static str, String>,
}

impl ApprovalDocument {
    fn project(id: String, prompt: &ApprovalPrompt, deadline: Instant) -> Result<Self> {
        let review = tobkiri_launcher_core_host::trusted_review(prompt)?;
        let dangerous = prompt.risk == Risk::Dangerous;
        let mut redacted_metadata = BTreeMap::from([
            ("action", prompt.effect.kind().to_owned()),
            ("detail", review.detail),
        ]);
        if dangerous {
            redacted_metadata.insert("confirmation_phrase", DANGEROUS_CONFIRMATION.into());
            redacted_metadata.insert("risk", "重大な変更を伴う操作".into());
        }
        let expires_at = (SystemTime::now() + deadline.saturating_duration_since(Instant::now()))
            .duration_since(UNIX_EPOCH)?
            .as_secs();
        Ok(Self {
            request_id: id,
            request_snapshot_digest: prompt.snapshot_digest()?.to_string(),
            state: "pending",
            expires_at,
            typed_confirmation_required: dangerous,
            typed_confirmation_digest: dangerous
                .then(|| Digest::hash(DANGEROUS_CONFIRMATION.as_bytes()).to_string()),
            redacted_metadata,
        })
    }
}

struct Pending {
    document: ApprovalDocument,
    url: Url,
    deadline: Instant,
    answer: Option<oneshot::Sender<ApprovalAnswer>>,
    window: Option<WebviewWindow>,
    capture: Option<ApprovalCapture>,
    _funding: ControlReservation,
}

impl Pending {
    fn is_open(&self) -> bool {
        self.answer.is_some()
            && Instant::now() < self.deadline
            && self
                .capture
                .as_ref()
                .is_none_or(ApprovalCapture::shell_is_current)
    }

    fn matches(&self, label: &str, focused: bool, url: &Url, id: &str) -> bool {
        label == AUTHORITY_APPROVAL_WINDOW_LABEL
            && focused
            && url == &self.url
            && id == self.document.request_id
            && self.is_open()
    }

    fn settle(
        &mut self,
        digest: &str,
        decision: &str,
        confirmation: &str,
    ) -> Result<ApprovalDocument> {
        ensure!(digest == self.document.request_snapshot_digest, UNAVAILABLE);
        let (answer, state) = match decision {
            "approve"
                if !self.document.typed_confirmation_required
                    || confirmation == DANGEROUS_CONFIRMATION =>
            {
                (ApprovalAnswer::Approve, "approved")
            }
            "deny" if confirmation.is_empty() => (ApprovalAnswer::Deny, "denied"),
            _ => anyhow::bail!(UNAVAILABLE),
        };
        self.answer
            .take()
            .context(UNAVAILABLE)?
            .send(answer)
            .map_err(|_| anyhow::anyhow!(UNAVAILABLE))?;
        let mut document = self.document.clone();
        document.state = state;
        Ok(document)
    }
}

#[derive(Clone)]
struct ApprovalCapture {
    frontend: Arc<BundledProfileHost>,
    binding: PanelAuthBinding,
    owner: NativeRuntimeState,
    presentation: Arc<AdmittedCorePresentation>,
}

impl ApprovalCapture {
    fn shell_is_current(&self) -> bool {
        self.owner.core_presentation_is_current(&self.presentation)
    }

    async fn require_current(&self) -> Result<(), String> {
        if !self.shell_is_current() {
            return Err(UNAVAILABLE.into());
        }
        match self.frontend.capture().await {
            PanelCaptureStatus::Current(binding)
                if binding == self.binding && self.shell_is_current() =>
            {
                Ok(())
            }
            _ => Err(UNAVAILABLE.into()),
        }
    }

    async fn wait_for_shell_retirement(&self) {
        while self.shell_is_current() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// A single dedicated approval window lane. The pending entry is created
/// exclusively by the Session's native Host before opening its verified UI.
#[derive(Clone, Default)]
pub(crate) struct NativeCoreApprovals(Arc<WindowState>);

#[derive(Default)]
struct WindowState {
    display: AsyncMutex<()>,
    pending: Mutex<Option<Pending>>,
}

impl NativeCoreApprovals {
    pub(crate) fn permits_navigation(&self, label: &str, url: &Url) -> Option<bool> {
        if label != AUTHORITY_APPROVAL_WINDOW_LABEL {
            return None;
        }
        match self.0.pending.lock() {
            Ok(slot) => slot
                .as_ref()
                .map(|pending| &pending.url == url && pending.is_open()),
            Err(_) => Some(false),
        }
    }

    fn remove(&self, id: &str) -> Option<Pending> {
        let mut slot = self.0.pending.lock().ok()?;
        slot.as_ref().filter(|p| p.document.request_id == id)?;
        slot.take()
    }

    fn attach_window(&self, id: &str, window: &WebviewWindow) -> Result<(), String> {
        let mut slot = self.0.pending.lock().map_err(|_| UNAVAILABLE.to_owned())?;
        let pending = slot
            .as_mut()
            .filter(|p| p.document.request_id == id)
            .ok_or(UNAVAILABLE)?;
        pending.window = Some(window.clone());
        Ok(())
    }

    pub(crate) fn shutdown(&self, app: &AppHandle) {
        if let Some(window) = self.take_pending().and_then(|pending| pending.window) {
            let _ = app.run_on_main_thread(move || {
                let _ = window.close();
            });
        }
    }

    fn take_pending(&self) -> Option<Pending> {
        self.0.pending.lock().ok()?.take()
    }

    fn with_pending<T>(
        &self,
        window: &WebviewWindow,
        id: &str,
        use_pending: impl FnOnce(&mut Pending) -> Result<T>,
    ) -> Result<T, String> {
        // Read platform getters before locking; navigation itself checks the lane.
        let focused = window.is_focused().map_err(|_| UNAVAILABLE.to_owned())?;
        let url = window.url().map_err(|_| UNAVAILABLE.to_owned())?;
        let mut slot = self.0.pending.lock().map_err(|_| UNAVAILABLE.to_owned())?;
        let pending = slot
            .as_mut()
            .filter(|p| p.matches(window.label(), focused, &url, id))
            .ok_or(UNAVAILABLE)?;
        use_pending(pending).map_err(|_| UNAVAILABLE.to_owned())
    }
}

#[tauri::command]
pub(crate) fn core_approval_read(
    window: WebviewWindow,
    approvals: tauri::State<'_, NativeCoreApprovals>,
    prompt_id: String,
) -> Result<ApprovalDocument, String> {
    approvals.with_pending(&window, &prompt_id, |pending| Ok(pending.document.clone()))
}

#[tauri::command]
pub(crate) async fn core_approval_answer(
    window: WebviewWindow,
    approvals: tauri::State<'_, NativeCoreApprovals>,
    prompt_id: String,
    snapshot_digest: String,
    decision: String,
    confirmation_text: String,
) -> Result<ApprovalDocument, String> {
    let capture = approvals.with_pending(&window, &prompt_id, |pending| {
        pending.capture.clone().context(UNAVAILABLE)
    })?;
    capture.require_current().await?;
    approvals.with_pending(&window, &prompt_id, |pending| {
        pending.settle(&snapshot_digest, &decision, confirmation_text.trim())
    })
}

struct WindowLease {
    app: AppHandle,
    approvals: NativeCoreApprovals,
    id: String,
}

impl Drop for WindowLease {
    fn drop(&mut self) {
        if let Some(window) = self.approvals.remove(&self.id).and_then(|p| p.window) {
            let _ = self.app.run_on_main_thread(move || {
                let _ = window.close();
            });
        }
    }
}

/// Request presentation fixed to the verified native Session and its
/// original signed Application capture. Reused for that Session's requests.
pub(crate) struct CoreApprovalPresenter {
    app: AppHandle,
    capture: ApprovalCapture,
    control: CoreControl,
}

impl CoreApprovalPresenter {
    pub(crate) fn new(
        app: AppHandle,
        frontend: Arc<BundledProfileHost>,
        capture: PanelAuthBinding,
        control: CoreControl,
        presentation: Arc<AdmittedCorePresentation>,
    ) -> Result<Self> {
        let owner = app
            .try_state::<NativeRuntimeState>()
            .context(UNAVAILABLE)?
            .inner()
            .clone();
        ensure!(
            frontend.belongs_to(&presentation) && owner.core_presentation_is_current(&presentation),
            UNAVAILABLE
        );
        Ok(Self {
            app,
            capture: ApprovalCapture {
                frontend,
                binding: capture,
                owner,
                presentation,
            },
            control,
        })
    }

    async fn ask_inner(&self, prompt: ApprovalPrompt) -> Result<ApprovalAnswer> {
        ensure!(
            self.capture.presentation.permits_prompt(&prompt),
            UNAVAILABLE
        );
        self.capture
            .require_current()
            .await
            .map_err(anyhow::Error::msg)?;
        let approvals = self
            .app
            .try_state::<NativeCoreApprovals>()
            .context(UNAVAILABLE)?
            .inner()
            .clone();
        let deadline = Instant::now() + ASK_TIMEOUT;
        let _display = tokio::time::timeout_at(deadline.into(), approvals.0.display.lock()).await?;
        ensure!(
            self.capture.shell_is_current()
                && !self.app.state::<ShutdownState>().0.load(Ordering::Acquire),
            UNAVAILABLE
        );
        let funding = self.control.reserve(ControlKind::Frame, 4 * 512 * 1024)?;
        let id = hex::encode(rand::random::<[u8; 16]>());
        let document = ApprovalDocument::project(id.clone(), &prompt, deadline)?;
        let listener = PanelListener::bind(0).await?;
        let url = Url::parse_with_params(
            &format!("http://localhost:{}/approval", listener.local_addr().port()),
            &[("core_prompt_id", &id)],
        )?;
        let (answer, reply) = oneshot::channel();
        {
            let mut slot = approvals
                .0
                .pending
                .lock()
                .map_err(|_| anyhow::anyhow!(UNAVAILABLE))?;
            ensure!(slot.is_none(), UNAVAILABLE);
            *slot = Some(Pending {
                document,
                url: url.clone(),
                deadline,
                answer: Some(answer),
                window: None,
                capture: Some(self.capture.clone()),
                _funding: funding,
            });
        }
        let _window = WindowLease {
            app: self.app.clone(),
            approvals: approvals.clone(),
            id: id.clone(),
        };
        let shutdown = ApprovalAssetStop::new();
        let _stop_assets = shutdown.clone().drop_guard();
        let host = BundledApprovalAssets::new(
            self.capture.frontend.clone(),
            self.capture.binding.clone(),
            self.capture.presentation.clone(),
        );
        let mut asset_task = tauri::async_runtime::spawn(listener.serve_approval_assets(
            shutdown.clone(),
            id.clone(),
            host,
        ));
        let response = async {
            let app = self.app.clone();
            let app_for_open = app.clone();
            let approvals_for_open = approvals.clone();
            let id_for_open = id.clone();
            let url_for_open = url.clone();
            tauri::async_runtime::spawn_blocking(move || {
                run_ui_work_on_main_thread(&app, "Core approval window open", move || {
                    if approvals_for_open
                        .permits_navigation(AUTHORITY_APPROVAL_WINDOW_LABEL, &url_for_open)
                        != Some(true)
                        || app_for_open
                            .state::<ShutdownState>()
                            .0
                            .load(Ordering::Acquire)
                        || app_for_open
                            .get_webview_window(AUTHORITY_APPROVAL_WINDOW_LABEL)
                            .is_some()
                    {
                        return Err(UNAVAILABLE.into());
                    }
                    open_authority_approval_window_at_url(&app_for_open, url_for_open)?;
                    let window = app_for_open
                        .get_webview_window(AUTHORITY_APPROVAL_WINDOW_LABEL)
                        .ok_or(UNAVAILABLE)?;
                    if let Err(error) = approvals_for_open.attach_window(&id_for_open, &window) {
                        let _ = window.close();
                        return Err(error);
                    }
                    window.on_window_event(move |event| {
                        if matches!(
                            event,
                            WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
                        ) {
                            approvals_for_open.remove(&id_for_open);
                        }
                    });
                    Ok(())
                })
            })
            .await?
            .map_err(anyhow::Error::msg)?;
            tokio::select! {
                result = tokio::time::timeout_at(deadline.into(), reply) => Ok(result??),
                () = self.capture.wait_for_shell_retirement() => anyhow::bail!(UNAVAILABLE),
            }
        };
        tokio::select! {
            result = response => {
                shutdown.cancel();
                asset_task.await??;
                result
            }
            result = &mut asset_task => {
                result??;
                anyhow::bail!(UNAVAILABLE)
            }
        }
    }
}

#[async_trait::async_trait]
impl tobkiri_core::TrustedPrompt for CoreApprovalPresenter {
    async fn prompt_approval(&self, prompt: ApprovalPrompt) -> ApprovalAnswer {
        self.ask_inner(prompt)
            .await
            .unwrap_or(ApprovalAnswer::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tobkiri_core::EffectRequest;
    use tobkiri_gate::{GrantId, Principal};

    const ID: &str = "a83db15c3a524898ab7b77abab9d8bb7";

    fn fixture(risk: Risk) -> (Pending, oneshot::Receiver<ApprovalAnswer>) {
        let prompt = ApprovalPrompt {
            reservation: GrantId::parse(&format!("grant_{}", "b".repeat(64))).unwrap(),
            profile: tobkiri_core::ids::ProfileId::parse("prof_approval_fixture").unwrap(),
            principal: Principal::User,
            request: tobkiri_core::ids::RequestId::new("req_approval_fixture").unwrap(),
            effect: EffectRequest::Clock,
            args_digest: Digest::hash(b"arguments"),
            security_epoch: 5,
            risk,
            summary: "Clock access".into(),
        };
        let (answer, reply) = oneshot::channel();
        let deadline = Instant::now() + ASK_TIMEOUT;
        let pending = Pending {
            document: ApprovalDocument::project(ID.into(), &prompt, deadline).unwrap(),
            url: Url::parse_with_params(
                "http://localhost:8765/approval",
                &[("core_prompt_id", ID)],
            )
            .unwrap(),
            deadline,
            answer: Some(answer),
            window: None,
            capture: None,
            _funding: CoreControl::default()
                .reserve(ControlKind::Frame, 2048)
                .unwrap(),
        };
        (pending, reply)
    }

    #[test]
    fn core_approval_only_accepts_the_live_focused_window_with_exact_bound_url() {
        let (mut pending, _reply) = fixture(Risk::Normal);
        let label = AUTHORITY_APPROVAL_WINDOW_LABEL;
        assert!(pending.matches(label, true, &pending.url, ID));
        assert!(!pending.matches("main", true, &pending.url, ID));
        assert!(!pending.matches(label, false, &pending.url, ID));
        assert!(!pending.matches(label, true, &pending.url, "different-id"));
        let mut other_url = pending.url.clone();
        other_url.set_port(Some(8766)).unwrap();
        assert!(!pending.matches(label, true, &other_url, ID));
        let mut other_url = pending.url.clone();
        other_url
            .query_pairs_mut()
            .append_pair("request_id", "old-request");
        assert!(!pending.matches(label, true, &other_url, ID));
        pending.deadline = Instant::now();
        assert!(!pending.matches(label, true, &pending.url, ID));
    }

    #[test]
    fn core_approval_requires_the_exact_display_and_one_dangerous_confirmation() {
        let (mut pending, mut reply) = fixture(Risk::Dangerous);
        let snapshot = pending.document.request_snapshot_digest.clone();
        assert!(pending
            .settle("other-snapshot", "approve", DANGEROUS_CONFIRMATION)
            .is_err());
        assert!(pending
            .settle(&snapshot, "approve", "incorrect phrase")
            .is_err());
        assert!(pending
            .settle(&snapshot, "other-decision", DANGEROUS_CONFIRMATION)
            .is_err());
        assert!(matches!(
            reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let approved = pending
            .settle(&snapshot, "approve", DANGEROUS_CONFIRMATION)
            .unwrap();
        assert_eq!(approved.state, "approved");
        assert!(matches!(reply.try_recv(), Ok(ApprovalAnswer::Approve)));
        assert!(pending.settle(&snapshot, "deny", "").is_err());
    }

    #[test]
    fn retiring_a_prompt_cannot_deliver_an_approval_answer() {
        let lane = NativeCoreApprovals::default();
        let (pending, mut reply) = fixture(Risk::Normal);
        let url = pending.url.clone();
        *lane.0.pending.lock().unwrap() = Some(pending);
        assert_eq!(
            lane.permits_navigation(AUTHORITY_APPROVAL_WINDOW_LABEL, &url),
            Some(true)
        );
        assert_eq!(lane.permits_navigation("main", &url), None);
        assert!(lane.remove("a-stale-id").is_none());
        assert!(matches!(
            reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(lane.take_pending());
        assert!(matches!(
            reply.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(
            lane.permits_navigation(AUTHORITY_APPROVAL_WINDOW_LABEL, &url),
            None
        );
    }
}

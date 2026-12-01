//! Read WebView assets owned by the signed bundled Application selection.

use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Weak},
    time::Instant,
};

use anyhow::{bail, ensure, Context, Result};
use tauri::{AppHandle, Manager};
use tobkiri_core::{CoreBuffer, Digest, VerifiedSourceBytes};
use tobkiri_gate::{ControlKind, ControlReservation, CoreControl};
use tobkiri_harness_native::OriginalActiveProfile;
use tobkiri_launcher_panel_auth::{
    profile_assets::{mime_type_for_relative_path, ProfileUiAssetCandidate},
    ApprovalAssetHost, ApprovalUiAssetCandidate, PanelAuthBinding, PanelCaptureStatus,
    PanelHttpSession, ParsedContractRequest, ProfileAssetUnavailable, ProfilePanelAsset,
    ProfilePanelHost, ProfileReadBinding, ProfileReadError,
};

use crate::{
    defaultspack_authority::ApplicationAuthority, frontend_entry::VerifiedFrontendReads,
    health_check::encode_profile_path_segment, host_contract::ExecutionProfileIdentity,
    preparation_budget,
};

use super::{
    panel_capture::{read_panel_capture, run_panel_capture},
    AdmittedCorePresentation, NativeRuntimeState, VerifiedRegistryLaunch,
};

#[path = "native_panel_conversation_reads.rs"]
mod conversation_reads;

const BUNDLED_UI_OWNER: &str = "defaultspack";
const DELEGATED_UI_OWNER: &str = "defaultspack_ui_assets_pack";

/// The inspected response owns its prepaid buffer through transport completion.
pub(crate) struct BundledUiAsset(CoreBuffer);

impl AsRef<[u8]> for BundledUiAsset {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// Bind the native listener to an admitted Launch's current bundled surface.
pub(crate) struct BundledProfileHost {
    app: AppHandle,
    expected: ExecutionProfileIdentity,
    catalog: String,
    profile_segment: String,
    frontend_reads: Option<VerifiedFrontendReads>,
    registry_source: Option<Arc<VerifiedRegistryLaunch>>,
    presentation: Weak<AdmittedCorePresentation>,
}

impl BundledProfileHost {
    /// Build from Host metadata selected before the listener receives requests.
    pub(crate) fn new(
        app: AppHandle,
        authority: &ApplicationAuthority,
        registry_source: Option<Arc<VerifiedRegistryLaunch>>,
        presentation: Weak<AdmittedCorePresentation>,
    ) -> Result<Self> {
        let expected = authority.execution_identity()?;
        if let Some(proof) = &registry_source {
            ensure!(
                proof.identity.matches(&expected)
                    && proof.catalog_revision == authority.catalog_revision,
                "panel Registry source differs from its admitted Application"
            );
        }
        let profile_segment = encode_profile_path_segment(&expected.profile_id)?;
        Ok(Self {
            app,
            expected,
            catalog: authority.catalog_revision.clone(),
            profile_segment,
            frontend_reads: authority.launch.frontend_reads.clone(),
            registry_source,
            presentation,
        })
    }
    pub(crate) fn belongs_to(&self, presentation: &AdmittedCorePresentation) -> bool {
        same_presentation(&self.presentation, presentation)
            && presentation.matches_frontend(&self.expected, &self.catalog)
    }
}

fn same_presentation<T>(expected: &Weak<T>, current: &T) -> bool {
    std::ptr::eq(expected.as_ptr(), current)
}

pub(super) struct CoreStartupFrontend {
    pub(super) host: Arc<BundledProfileHost>,
    pub(super) binding: PanelAuthBinding,
    pub(super) assets: BTreeMap<String, Digest>,
    _funding: ControlReservation,
}

/// Use the same signed application capture for the Core session, its static
/// frontend comparison and the dedicated approval window.
pub(super) async fn capture_core_startup_frontend(
    app: &AppHandle,
    identity: &ExecutionProfileIdentity,
    catalog: &str,
    deadline: Instant,
    control: CoreControl,
    presentation: &Arc<AdmittedCorePresentation>,
) -> Result<CoreStartupFrontend> {
    let handle = app.clone();
    let registry_source = presentation.registry_source.clone();
    let presentation = Arc::downgrade(presentation);
    run_panel_capture(
        app,
        identity,
        catalog,
        deadline,
        async move |inspection, active, binding, _| {
            inspection.with_source(|source| {
                let authority = source.authority();
                require_bundled_ui_owner(&active, authority)?;
                let public_assets = || {
                    authority
                        .verified_artifacts
                        .iter()
                        .filter(|(path, artifact)| {
                            path.starts_with("ui/") && artifact.role == "asset"
                        })
                };
                let required = public_assets().try_fold(4096_u64, |total, (path, _)| {
                    total
                        .checked_add(path.len() as u64 + 256)
                        .context("verified Application UI inventory is too large")
                })?;
                let funding = control.reserve(ControlKind::Registration, required)?;
                let assets = public_assets()
                    .map(|(path, artifact)| Ok((path.clone(), Digest::parse(&artifact.digest)?)))
                    .collect::<Result<_>>()?;
                Ok(CoreStartupFrontend {
                    host: Arc::new(BundledProfileHost::new(
                        handle,
                        authority,
                        registry_source,
                        presentation,
                    )?),
                    binding,
                    assets,
                    _funding: funding,
                })
            })?
        },
    )
    .await
}

impl ProfilePanelHost for BundledProfileHost {
    type AssetBody = BundledUiAsset;

    fn profile_segment(&self) -> &str {
        &self.profile_segment
    }

    fn capture(&self) -> impl Future<Output = PanelCaptureStatus> + Send + '_ {
        async move {
            let deadline = Instant::now() + preparation_budget::TIMEOUT;
            match read_panel_capture(&self.app, &self.expected, &self.catalog, deadline).await {
                Ok(binding) => PanelCaptureStatus::Current(binding),
                Err(_) => PanelCaptureStatus::Unavailable,
            }
        }
    }

    fn resolve_read_contract(
        &self,
        selector: &ParsedContractRequest,
        _session: &PanelHttpSession,
    ) -> Result<Option<ProfileReadBinding<'_>>, ProfileReadError> {
        let route = self
            .frontend_reads
            .as_ref()
            .and_then(|routes| routes.get(&selector.method, &selector.namespace, &selector.path));
        let route = route
            .filter(|route| conversation_reads::supported_route(&selector.path, route).is_some());
        Ok(route.map(|route| ProfileReadBinding {
            contract_id: &route.target.contract_id,
            operation_id: &route.target.operation_id,
            allowed_keys: &route.target.allowed_payload_keys,
            path_parameters: BTreeMap::new(),
        }))
    }

    async fn read_contract<'a>(
        &'a self,
        read: tobkiri_launcher_panel_auth::AuthorizedContractRead<'a>,
        session: &'a PanelHttpSession,
    ) -> Result<tobkiri_launcher_panel_auth::ProfileReadReply, ProfileReadError> {
        conversation_reads::read(self, read, session).await
    }

    fn read_asset<'a>(
        &'a self,
        session: &'a PanelHttpSession,
        candidate: ProfileUiAssetCandidate,
    ) -> impl Future<
        Output = Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable>,
    > + Send
           + 'a {
        async move {
            let deadline = Instant::now() + preparation_budget::TIMEOUT;
            read_bundled_panel_asset(
                self,
                session.binding(),
                candidate.relative(),
                candidate.fallback(),
                deadline,
            )
            .await
            .map(|asset| asset.map(|(body, mime)| ProfilePanelAsset::new(body, mime)))
            .map_err(|_| ProfileAssetUnavailable)
        }
    }
}

/// The approval listener inherits the already admitted signed Application and
/// exact capture. A request can choose only an asset path within that owner.
pub(crate) struct BundledApprovalAssets {
    frontend: Arc<BundledProfileHost>,
    capture: PanelAuthBinding,
    presentation: Arc<AdmittedCorePresentation>,
}

/// Both bodies retain the original runtime allocation until HTTP finishes.
pub(crate) enum ApprovalUiAssetBody {
    Setup(BundledUiAsset),
    Session(VerifiedSourceBytes),
}

impl AsRef<[u8]> for ApprovalUiAssetBody {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Setup(body) => body.as_ref(),
            Self::Session(body) => body.as_ref(),
        }
    }
}

impl BundledApprovalAssets {
    pub(crate) fn new(
        frontend: Arc<BundledProfileHost>,
        capture: PanelAuthBinding,
        presentation: Arc<AdmittedCorePresentation>,
    ) -> Self {
        Self {
            frontend,
            capture,
            presentation,
        }
    }

    fn still_admitted(&self) -> bool {
        self.frontend
            .app
            .try_state::<NativeRuntimeState>()
            .is_some_and(|runtime| runtime.core_presentation_is_current(&self.presentation))
    }

    async fn require_current(&self) -> Result<(), ProfileAssetUnavailable> {
        if !self.still_admitted() {
            return Err(ProfileAssetUnavailable);
        }
        match self.frontend.capture().await {
            PanelCaptureStatus::Current(binding)
                if binding == self.capture && self.still_admitted() =>
            {
                Ok(())
            }
            _ => Err(ProfileAssetUnavailable),
        }
    }
}

impl ApprovalAssetHost for BundledApprovalAssets {
    type AssetBody = ApprovalUiAssetBody;

    async fn read_approval_asset(
        &self,
        candidate: ApprovalUiAssetCandidate,
    ) -> Result<Option<ProfilePanelAsset<Self::AssetBody>>, ProfileAssetUnavailable> {
        let relative = candidate.relative();
        let mime = mime_type_for_relative_path(relative);
        let body = if let Some(mounted) = self.presentation.mounted_ui() {
            self.require_current().await?;
            let body = mounted
                .read_asset(relative)
                .map_err(|_| ProfileAssetUnavailable)?;
            self.require_current().await?;
            body.map(ApprovalUiAssetBody::Session)
        } else {
            if !self.still_admitted() {
                return Err(ProfileAssetUnavailable);
            }
            let deadline = Instant::now() + preparation_budget::TIMEOUT;
            let asset =
                read_bundled_panel_asset(&self.frontend, &self.capture, relative, None, deadline)
                    .await
                    .map_err(|_| ProfileAssetUnavailable)?;
            if !self.still_admitted() {
                return Err(ProfileAssetUnavailable);
            }
            asset.map(|(body, _)| ApprovalUiAssetBody::Setup(body))
        };
        Ok(body.map(|body| ProfilePanelAsset::new(body, mime)))
    }
}

/// Resolve and read one declared bundled file or the same Pack's SPA entry.
/// Callers supply the exact admitted capture and permitted path.
async fn read_bundled_panel_asset(
    host: &BundledProfileHost,
    capture: &PanelAuthBinding,
    relative: &str,
    fallback: Option<&'static str>,
    deadline: Instant,
) -> Result<Option<(BundledUiAsset, &'static str)>> {
    let authenticated = capture.clone();
    let relative = relative.to_owned();
    let asset = run_panel_capture(
        &host.app,
        &host.expected,
        &host.catalog,
        deadline,
        async move |inspection, active, current, _| {
            ensure!(
                current == authenticated,
                "panel session changed before UI read"
            );
            let (relative, root_identity) = inspection.with_source(|source| {
                let authority = source.authority();
                require_bundled_ui_owner(&active, authority)?;
                let path = [Some(relative.as_str()), fallback]
                    .into_iter()
                    .flatten()
                    .find(|&path| {
                        authority
                            .verified_artifacts
                            .get(path)
                            .is_some_and(|artifact| artifact.role == "asset")
                    })
                    .map(str::to_owned);
                Ok::<_, anyhow::Error>((path, source.materialized_pack_identity()))
            })??;
            let Some(relative) = relative else {
                return Ok(None);
            };
            let body = inspection
                .read_public_ui_asset(&relative, root_identity)
                .await?;
            Ok(Some((
                BundledUiAsset(body),
                mime_type_for_relative_path(&relative),
            )))
        },
    )
    .await?;

    if asset.is_some() {
        // The new observation has its own physical custody. A revocation
        // during the read cannot publish the retained bytes.
        let current =
            read_panel_capture(&host.app, &host.expected, &host.catalog, deadline).await?;
        ensure!(&current == capture, "panel session changed during UI read");
    }
    Ok(asset)
}

fn require_bundled_ui_owner(
    active: &OriginalActiveProfile,
    authority: &ApplicationAuthority,
) -> Result<()> {
    ensure!(
        authority.materialized_pack_id == BUNDLED_UI_OWNER,
        "selected Application does not have the bundled UI owner"
    );
    let (_, lock, _) = active.records();
    let effective = lock
        .get_key("effective_set")
        .context("active Pack inventory is unavailable")?;
    let rows = effective
        .array()
        .context("active Pack inventory is invalid")?;
    let mut matches_bundle = false;
    for row in rows.iter() {
        let role = row.get_key("role").context("active Pack role is missing")?;
        if role.as_str() != Some("pack") {
            continue;
        }
        let id = row
            .get_key("identity")
            .context("active Pack identity is missing")?;
        match id.as_str() {
            Some(DELEGATED_UI_OWNER) => bail!("the active Profile selected a delegated UI owner"),
            Some(BUNDLED_UI_OWNER) => {
                matches_bundle = row.get_key("artifact_digest").is_some_and(|digest| {
                    digest.as_str() == Some(&authority.materialized_pack_artifact_digest)
                });
            }
            _ => {}
        }
    }
    ensure!(
        matches_bundle,
        "bundled UI does not match the active Pack pin"
    );
    Ok(())
}

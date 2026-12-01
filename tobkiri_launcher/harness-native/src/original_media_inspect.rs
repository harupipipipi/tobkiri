//! Select the original Shell-to-Media Inspect route and its Host-owned child chain.
use super::*;

const MEDIA_PROFILE: &str = "defaults";

pub(super) const MEDIA_INSPECT_CALL_REVISION: &str =
    "sha256:126f3e57d7495583979089d400899841257afaff7ab899253d80bba60c6517a3";
pub(super) const MEDIA_INSPECT_IMPLEMENTATION: &str =
    "sha256:73d0c3316b34ace2b00abf868dbbc6ac47c67be1a694b472485637f63b22553e";
pub(super) const FILE_INSPECT_MEDIA_CALL_REVISION: &str =
    "sha256:120000de7f447efd8b7973c23cf293a22ec144fe49d8a1eb08c9aea73d30345b";
pub(super) const FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:8fa2cb59c3a6c02ff413cc74e035901a89e7a28c74e2782dd80f75bf3fc4b3e0";
const RAW_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:619f5fe1e68a619e5161f09cd8b4a1ad64439651b12b33907d3fb4b9aeedecca";
const RAW_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:2225491b983d00e3c3f5800e27a0ae364183301c21777004d70a1413b3cd5b73";
const STAT_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:d312d9b22b037747d6f226d00dae449a86de347de1530783a625b1bb8fe6d055";
const STAT_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:29d684f8fd3fc2d0c4878c928ab6889f1454d02b9905fc65f93754c871d5efbd";
const NATIVE_WORKSPACE_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:6406c88ec1e39b8aac13cfa44b688ea30819813e5d96f41f78ee63243c62d6c0";
const NATIVE_WORKSPACE_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:9509bd1f9a8f9c715a6c0d9d51d62c17d962f7f0becabfca0d7c702611913aaf";
const FILE_LIST_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:3d6503775f3929acd4c34e9f6fd82f48fef88e64b4947569311b0a5928df057c";
const FILE_LIST_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:cc2d13088172213db17ea7d3227cb2e38c42a1b150af416b50a49a870a4ca9ae";
const FILE_READ_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:d23b280b54750b767af6b1edab30ac9079eecf33794ae0ffef9aa5415f85fab1";
const FILE_READ_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:c3f09f5d4bf2e67376b441f73395c09f699c9ea77ada81948f0ae15678807dcb";
const FILE_SEARCH_FILE_INSPECT_MEDIA_ARTIFACT: &str =
    "sha256:894e693ab8dfc5d0def7bbb427563ba7075cfaab9e798fdbc791da3af0d437d1";
const FILE_SEARCH_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:b9424474209bf4d268410d8e531b1cb28e138731c543bfda76757be11fc00ba5";
pub(super) const PREVIOUS_FILE_INSPECT_MEDIA_IMPLEMENTATION: &str =
    "sha256:122d1cc3bb7544137f2262a05b8e49cfeea2d9e65cef4de0fe99a379eb4ba416";
pub(super) const WORKSPACE_RESOURCE_REVISION: &str =
    "sha256:71356e27c97eb72918a59d95fa91b06efaf3b759842080f5a59e91272e369b1a";
pub(super) const WORKSPACE_RESOURCE_IMPLEMENTATION: &str =
    "sha256:6a66ac3cfe3bc3395c8cc179d14938509b352c698925454a572811fa2ecbae60";

const MEDIA_INSPECT_EXECUTION: Execution = Execution {
    backend: "tobkiri.python-pack-v4",
    kind: "pack_vm",
    domain: "dedicated_process",
};

pub(super) static MEDIA_INSPECT_CALL: Route = Route {
    pack: "rumi_media_inspect_service_pack",
    function: "rumi_media_inspect_service_pack.media-inspect.service",
    contract: "tobkiri.service.media.inspect.v1",
    operation: "rumi_media_inspect_service_pack.media-inspect",
    variant: "rumi_media_inspect_service_pack.media-inspect.service.python",
    execution: MEDIA_INSPECT_EXECUTION,
};

pub(super) static FILE_INSPECT_MEDIA_CALL: Route = Route {
    pack: "rumi_file_inspect_pack",
    function: "rumi_file_inspect_pack.file-inspect.media",
    contract: "tobkiri.service.file.inspect.v1",
    operation: "rumi_file_inspect_pack.file-inspect.for-media",
    variant: "rumi_file_inspect_pack.file-inspect.media.python",
    execution: PYTHON_HOST,
};

pub(super) static WORKSPACE_RESOURCE_CALL: Route = Route {
    pack: "rumi_workspace_mount_pack",
    function: "rumi_workspace_mount_pack.workspace-mount.resource",
    contract: "tobkiri.resource.workspace.v1",
    operation: "rumi_workspace_mount_pack.workspace-resource",
    variant: "rumi_workspace_mount_pack.workspace-mount.resource.python",
    execution: PYTHON_HOST,
};

/// The exact selected Shell call, File Inspect child, and Workspace metadata grant.
pub struct OriginalMediaInspectChoice<'a> {
    _active: &'a OriginalActiveProfile,
    pins: [OriginalRoutePin; 3],
}

impl<'a> OriginalMediaInspectChoice<'a> {
    /// Select Media Inspect only when all three signed Profile edges match this release.
    pub fn select(
        active: &'a OriginalActiveProfile,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<Self>> {
        let Some(pins) = select_media_inspect_records(active.records(), budget)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _active: active,
            pins,
        }))
    }

    /// Return the exact three signed routes in caller order.
    pub fn pins(&self) -> &[OriginalRoutePin; 3] {
        &self.pins
    }

    /// Permit the binary File read for the exact File release that owns its bridge.
    pub fn permits_raw_file_read(&self) -> bool {
        let file = &self.pins[1];
        self.permits_native_file_stat()
            || (file.artifact_digest() == RAW_FILE_INSPECT_MEDIA_ARTIFACT
                && file.function_implementation_digest() == RAW_FILE_INSPECT_MEDIA_IMPLEMENTATION)
    }

    /// Permit descriptor stat only for the signed File release that owns its bridge.
    pub fn permits_native_file_stat(&self) -> bool {
        let file = &self.pins[1];
        matches!(
            (
                file.artifact_digest(),
                file.function_implementation_digest()
            ),
            (
                STAT_FILE_INSPECT_MEDIA_ARTIFACT,
                STAT_FILE_INSPECT_MEDIA_IMPLEMENTATION
            ) | (
                NATIVE_WORKSPACE_FILE_INSPECT_MEDIA_ARTIFACT,
                NATIVE_WORKSPACE_FILE_INSPECT_MEDIA_IMPLEMENTATION,
            ) | (
                FILE_LIST_FILE_INSPECT_MEDIA_ARTIFACT,
                FILE_LIST_FILE_INSPECT_MEDIA_IMPLEMENTATION,
            ) | (
                FILE_READ_FILE_INSPECT_MEDIA_ARTIFACT,
                FILE_READ_FILE_INSPECT_MEDIA_IMPLEMENTATION,
            ) | (
                FILE_SEARCH_FILE_INSPECT_MEDIA_ARTIFACT,
                FILE_SEARCH_FILE_INSPECT_MEDIA_IMPLEMENTATION,
            )
        )
    }
}

pub(super) fn select_media_inspect_records(
    active: (&CoreValue, &CoreValue, &CoreValue),
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<[OriginalRoutePin; 3]>> {
    if !is_text(active.0, "profile_id", MEDIA_PROFILE) {
        return Ok(None);
    }
    let Some(records) = selected_desktop_shell_records(active, budget)? else {
        return Ok(None);
    };
    let Some(media) = records.select_route("shell.tauri.default", &MEDIA_INSPECT_CALL)? else {
        return Ok(None);
    };
    let Some(file_inspect) = records.select_route(media.function_id(), &FILE_INSPECT_MEDIA_CALL)?
    else {
        return Ok(None);
    };
    let Some(workspace_resource) =
        records.select_route(file_inspect.function_id(), &WORKSPACE_RESOURCE_CALL)?
    else {
        return Ok(None);
    };
    if media.contract_revision_digest() != MEDIA_INSPECT_CALL_REVISION
        || media.function_implementation_digest() != MEDIA_INSPECT_IMPLEMENTATION
        || file_inspect.contract_revision_digest() != FILE_INSPECT_MEDIA_CALL_REVISION
        || !matches!(
            file_inspect.function_implementation_digest(),
            FILE_INSPECT_MEDIA_IMPLEMENTATION
                | PREVIOUS_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | RAW_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | STAT_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | NATIVE_WORKSPACE_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | FILE_LIST_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | FILE_READ_FILE_INSPECT_MEDIA_IMPLEMENTATION
                | FILE_SEARCH_FILE_INSPECT_MEDIA_IMPLEMENTATION
        )
        || workspace_resource.contract_revision_digest() != WORKSPACE_RESOURCE_REVISION
        || workspace_resource.function_implementation_digest() != WORKSPACE_RESOURCE_IMPLEMENTATION
    {
        return Ok(None);
    }
    Ok(Some([media, file_inspect, workspace_resource]))
}

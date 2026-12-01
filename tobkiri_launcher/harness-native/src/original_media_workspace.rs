//! Resolve the existing Workspace selection for admitted File and Media effects.

use crate::original_media_file_read::{
    OriginalMediaFileRead, OriginalMediaFileStat, read_original_media_file,
    read_original_selected_workspace_file_from_root, stat_original_media_file,
};
use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    fmt,
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tobkiri_canon::{
    AllocationBudget, AllocationKind, AllocationRequest, CoreBuffer, Digest, ids::ProfileId,
};
use tobkiri_store::DataRoot;

const MOUNTS_LIMIT: usize = 4 * 1024 * 1024;
// Account for the bounded file, the decoder's string scratch and the limited
// path copies and compact binding digest.
const READ_STORAGE: u64 = (2 * MOUNTS_LIMIT + 24 * libc::PATH_MAX as usize + 4096) as u64;

/// Identity supplied by the already verified, selected read-only Workspace binding.
pub struct OriginalSelectedWorkspaceBinding<'a> {
    /// The exact selected Workspace ID.
    pub workspace_id: &'a str,
    /// The mounted directory revision rather than the catalog's global revision.
    pub mount_revision: u64,
    /// Canonical directory from the verified invocation's binding.
    pub canonical_root: &'a str,
    /// Device of the captured directory.
    pub root_st_dev: u64,
    /// Inode of the captured directory.
    pub root_st_ino: u64,
    /// Lowercase SHA-256 of the original compact read-only binding.
    pub root_identity: &'a str,
}

/// Compatibility name for Media jobs using the selected Workspace binding.
pub type OriginalMediaWorkspaceBinding<'a> = OriginalSelectedWorkspaceBinding<'a>;

/// Verify only the selected Workspace metadata for an admitted Media phase.
///
/// The caller owns the live Media guard. The directory handle stays inside
/// this check. File reads still require their own invocation authority.
pub fn verify_original_media_workspace(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<()> {
    check_live(deadline, &mut assert_current)?;
    drop(open_selected(data, profile, binding, budget)?);
    check_live(deadline, &mut assert_current)
}

/// List canonical paths for an already admitted original File invocation.
///
/// The trusted caller supplies the current Profile, the binding captured from
/// the selected Workspace, and the live invocation guard. This wrapper adds no
/// File or Media authority; it pins the selected mount, runs the existing
/// descriptor-relative list, and rechecks the selected mount before returning
/// its allocation-owned result. The canonical POSIX `directory` bytes pass
/// unchanged to the list implementation; `b"."` selects the Workspace root.
pub fn list_original_selected_workspace_files(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    list: (&[u8], bool),
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
) -> Result<CoreBuffer> {
    let (directory, recursive) = list;
    with_original_media_workspace(
        data,
        profile,
        binding,
        budget,
        deadline,
        &assert_current,
        |root| {
            crate::list_original_workspace_files(
                root,
                directory,
                recursive,
                budget,
                deadline,
                &assert_current,
            )
        },
    )
}

/// Search one canonical directory for an admitted ordinary File invocation.
///
/// The signed File and Workspace leases remain with the caller. The selected
/// mount is pinned before enumeration and rechecked before returning paths or
/// the original directory-open error.
pub fn search_original_selected_workspace_files(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    search: (&[u8], &str),
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
) -> Result<CoreBuffer> {
    let (directory, pattern) = search;
    with_original_media_workspace(
        data,
        profile,
        binding,
        budget,
        deadline,
        &assert_current,
        |root| {
            Ok(crate::search_original_workspace_files(
                root,
                directory,
                pattern,
                budget,
                deadline,
                &assert_current,
            ))
        },
    )?
}

/// Read one canonical file for the already admitted Media→File→Workspace chain.
///
/// The trusted Launcher supplies its current Profile, selected Workspace binding,
/// and live invocation guard. The caller must validate the original File policy
/// and signed caller chain before entry. This retains the physical mount checks
/// before and after the existing descriptor-relative, bounded File effect.
pub fn read_original_media_workspace_file(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    file: (&str, usize),
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
) -> Result<OriginalMediaFileRead> {
    let (relative, max_bytes) = file;
    with_original_media_workspace(
        data,
        profile,
        binding,
        budget,
        deadline,
        &assert_current,
        |root| {
            read_original_media_file(root, relative, max_bytes, budget, deadline, &assert_current)
        },
    )
}

/// Read the original File effect's raw canonical Unix path from the selected
/// Workspace for an already admitted invocation.
///
/// This uses the same selected mount checks as the Media wrapper and performs
/// them again after every read outcome, including physical I/O failures. The
/// path remains raw bytes so Unix backslashes and non-UTF-8 names are preserved.
pub fn read_original_selected_workspace_file(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    path: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
) -> Result<OriginalMediaFileRead> {
    with_original_media_workspace(
        data,
        profile,
        binding,
        budget,
        deadline,
        &assert_current,
        |root| {
            // Nest the physical result so the selected-mount wrapper performs
            // its after-checks even when the descriptor-relative read failed.
            Ok(read_original_selected_workspace_file_from_root(
                root,
                path,
                budget,
                deadline,
                &assert_current,
            ))
        },
    )?
}

/// Stat one canonical path for the already admitted Media→File→Workspace chain.
///
/// The trusted caller supplies the same verified binding, original File policy
/// and live invocation guard as for `read_original_media_workspace_file`. The
/// selected mount is checked before and after the nofollow, metadata-only effect.
pub fn stat_original_media_workspace_file(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    relative: &str,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
) -> Result<OriginalMediaFileStat> {
    with_original_media_workspace(
        data,
        profile,
        binding,
        budget,
        deadline,
        &assert_current,
        |root| stat_original_media_file(root, relative, budget, deadline, &assert_current),
    )
}

/// Use the descriptor of the currently selected original mount for one effect.
///
/// Only the trusted Launcher owner of an already admitted route may call this.
/// `assert_current` checks the caller-owned live invocation state. `read`
/// borrows the pinned directory and must perform only the already admitted,
/// descriptor-relative effect.
pub(crate) fn with_original_media_workspace<T>(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
    read: impl FnOnce(&File) -> Result<T>,
) -> Result<T> {
    let mut live = || check_live(deadline, &mut assert_current);
    live()?;
    let opened = open_selected(data, profile, binding, budget)?;
    require_same_selected(data, profile, binding, budget, &opened)?;
    live()?;
    let result = read(&opened)?;
    live()?;
    require_same_selected(data, profile, binding, budget, &opened)?;
    live()?;
    Ok(result)
}

fn check_live(deadline: Instant, assert_current: &mut impl FnMut() -> Result<()>) -> Result<()> {
    ensure!(Instant::now() < deadline, "Workspace read deadline expired");
    assert_current()?;
    ensure!(Instant::now() < deadline, "Workspace read deadline expired");
    Ok(())
}

fn require_same_selected(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    budget: &Arc<dyn AllocationBudget>,
    opened: &File,
) -> Result<()> {
    let current = open_selected(data, profile, binding, budget)?;
    ensure!(
        identity(&opened.metadata()?) == identity(&current.metadata()?),
        "selected Workspace directory changed",
    );
    Ok(())
}

fn open_selected(
    data: &DataRoot,
    profile: &ProfileId,
    binding: &OriginalSelectedWorkspaceBinding<'_>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<File> {
    ensure!(
        workspace_id_valid(binding.workspace_id),
        "invalid Workspace ID"
    );
    let _reserved = ReadReservation::new(budget)?;
    let path = PathBuf::from("packs/rumi_workspace_mount_pack/profiles")
        .join(profile.as_str())
        .join("mounts.json");
    let raw = data
        .read_existing_owned(path, MOUNTS_LIMIT)
        .context("selected Workspace metadata is unavailable")?;
    let state: MountState<'_> =
        serde_json::from_slice(&raw).context("invalid Workspace mount state")?;
    ensure!(
        state.version == "rumi.workspace-mounts.v1" && state.profile_id == profile.as_str(),
        "Workspace mount state belongs to another Profile",
    );
    ensure!(
        state.selected_workspace_id == Some(binding.workspace_id),
        "selected Workspace changed",
    );
    let mount = SelectedMount(binding.workspace_id)
        .deserialize(&mut serde_json::Deserializer::from_str(state.mounts.get()))?
        .context("selected Workspace record is missing")?;
    ensure!(
        mount.mount_revision == binding.mount_revision,
        "selected Workspace mount revision changed",
    );
    ensure!(
        mount.root_path.get().len() <= 6 * libc::PATH_MAX as usize + 2,
        "mounted Workspace path exceeds its limit",
    );
    let stored_path: String = serde_json::from_str(mount.root_path.get())?;
    let stored = Path::new(&stored_path);
    ensure!(
        stored.is_absolute() && stored_path.len() < libc::PATH_MAX as usize,
        "invalid mounted Workspace path",
    );
    ensure!(
        stored.symlink_metadata()?.is_dir(),
        "mounted Workspace path must name a directory",
    );
    // Preserve the existing mount writer's spelling on case-insensitive or
    // Unicode-normalizing filesystems. Resolve an ancestor alias only when
    // the separately captured binding already names the resolved directory.
    let root = if stored_path == binding.canonical_root {
        Cow::Borrowed(stored)
    } else {
        Cow::Owned(stored.canonicalize()?)
    };
    ensure!(
        root.to_str() == Some(binding.canonical_root),
        "selected Workspace path changed",
    );
    let directory = DataRoot::open_existing(root)?.filesystem_protection_handle()?;
    let actual = identity(&directory.metadata()?);
    ensure!(
        actual == (binding.root_st_dev, binding.root_st_ino)
            && mount
                .metadata
                .directory_identity
                .is_none_or(|value| value == actual),
        "selected Workspace identity changed",
    );
    let encoded = serde_json::to_vec(&IdentityMaterial {
        access: "read_only",
        canonical_root: binding.canonical_root,
        mount_revision: mount.mount_revision,
        root_st_dev: actual.0,
        root_st_ino: actual.1,
        workspace_id: binding.workspace_id,
    })?;
    ensure!(
        Digest::hash(&encoded).hex() == binding.root_identity,
        "selected Workspace binding digest changed",
    );
    Ok(directory)
}

fn identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn workspace_id_valid(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

#[derive(Deserialize)]
struct MountState<'a> {
    version: &'a str,
    profile_id: &'a str,
    selected_workspace_id: Option<&'a str>,
    #[serde(borrow)]
    mounts: &'a RawValue,
}

#[derive(Deserialize)]
struct MountRecord<'a> {
    id: &'a str,
    #[serde(borrow)]
    root_path: &'a RawValue,
    mount_revision: u64,
    metadata: MountMetadata,
}

#[derive(Deserialize)]
struct MountMetadata {
    directory_identity: Option<(u64, u64)>,
}

struct SelectedMount<'a>(&'a str);

impl<'de> DeserializeSeed<'de> for SelectedMount<'_> {
    type Value = Option<MountRecord<'de>>;

    fn deserialize<D: serde::Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
        input.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for SelectedMount<'_> {
    type Value = Option<MountRecord<'de>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Workspace records keyed by their IDs")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
        #[derive(Deserialize)]
        struct RecordId<'a> {
            id: &'a str,
        }

        let mut selected = None;
        while let Some(key) = input.next_key::<&str>()? {
            let row = input.next_value::<&RawValue>()?;
            if key == self.0 {
                if selected.is_some() {
                    return Err(de::Error::custom("selected Workspace record is ambiguous"));
                }
                let mount: MountRecord<'_> =
                    serde_json::from_str(row.get()).map_err(de::Error::custom)?;
                if mount.id != key {
                    return Err(de::Error::custom(
                        "selected Workspace record ID differs from its key",
                    ));
                }
                selected = Some(mount);
            } else {
                let identity: RecordId<'_> =
                    serde_json::from_str(row.get()).map_err(de::Error::custom)?;
                if identity.id != key {
                    return Err(de::Error::custom(
                        "Workspace record ID differs from its key",
                    ));
                }
            }
        }
        Ok(selected)
    }
}

// Declaration order is the old binding's sorted-key JSON order.
#[derive(Serialize)]
struct IdentityMaterial<'a> {
    access: &'static str,
    canonical_root: &'a str,
    mount_revision: u64,
    root_st_dev: u64,
    root_st_ino: u64,
    workspace_id: &'a str,
}

struct ReadReservation<'a>(&'a Arc<dyn AllocationBudget>);

impl<'a> ReadReservation<'a> {
    fn new(budget: &'a Arc<dyn AllocationBudget>) -> Result<Self> {
        budget.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes: READ_STORAGE,
            elements: 0,
            depth: 0,
            work: MOUNTS_LIMIT as u64,
        })?;
        Ok(Self(budget))
    }
}

impl Drop for ReadReservation<'_> {
    fn drop(&mut self) {
        self.0.release(READ_STORAGE);
    }
}

#[cfg(test)]
#[path = "original_media_workspace_tests.rs"]
mod tests;

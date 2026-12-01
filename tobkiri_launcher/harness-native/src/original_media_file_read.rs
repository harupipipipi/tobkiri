//! Admitted, descriptor-relative reads and metadata for original Media File effects.

use crate::original_file_path_policy::validate_original_file_path;
use crate::original_workspace_file::{OriginalFileReadFailure, WorkspaceFileIo};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::Arc,
    time::Instant,
};
use tobkiri_canon::{AllocationBudget, AllocationError, CoreBuffer};

const MAX_READ_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
enum FileReadFailureMode {
    Media,
    SelectedWorkspace,
}

/// Raw bytes and the size observed by the original File effect's initial fstat.
///
/// The bytes retain the supplied allocation owner until their last shared copy
/// is dropped. A concurrent shrink or a short read can make their length differ
/// from `size`, just as with the original single `os.read`.
#[derive(Debug)]
pub struct OriginalMediaFileRead {
    /// The actual bytes returned by one successful bounded read.
    pub bytes: CoreBuffer,
    /// The regular file's size immediately before that read.
    pub size: u64,
}

/// Metadata observed by one original File stat effect without reading bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginalMediaFileStat {
    /// Original File kind: zero for other, one for a file, two for a directory.
    pub kind: u8,
    /// Size reported by the descriptor's fstat, including for nonregular files.
    pub size: u64,
    /// Exact signed Unix modification time in nanoseconds.
    pub modified_ns: i128,
}

/// Stat one canonical path for an already authorized original Media File effect.
///
/// The same authority, canonical-path policy and selected Workspace requirements
/// as `read_original_media_file` apply. This uses that reader's nofollow walk and
/// guarded fstat, allows nonregular files, and never reads their contents.
pub fn stat_original_media_file(
    root: &File,
    relative: &str,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<OriginalMediaFileStat> {
    let mut operation = WorkspaceFileIo {
        budget,
        deadline,
        assert_current: &mut assert_current,
    };
    operation.check()?;
    let (_file, metadata) = open_original_media_file(root, relative, &mut operation)?;
    let stat = OriginalMediaFileStat {
        kind: if metadata.is_file() {
            1
        } else if metadata.is_dir() {
            2
        } else {
            0
        },
        size: metadata.len(),
        // Multiplication in i128 preserves both pre-epoch timestamps and times
        // whose nanoseconds exceed i64 without floating-point rounding.
        modified_ns: i128::from(metadata.mtime()) * 1_000_000_000
            + i128::from(metadata.mtime_nsec()),
    };
    operation.check()?;
    Ok(stat)
}

/// Read raw bytes for an already authorized original Media File invocation.
///
/// Only the trusted owner of the signed Media→File→Workspace route may call
/// this. `root` must be the already authenticated, revalidated selected
/// Workspace descriptor from `with_original_media_workspace`. `relative` must
/// already have passed the original Python File policy, including its complete
/// Unicode `casefold` restricted-path check, and be its canonical POSIX spelling.
/// The Rust reader also checks the restricted name patterns. The caller keeps
/// the Workspace and invocation current
/// before and after this effect; `assert_current` also checks live authority and
/// cancellation throughout its native I/O.
///
/// This helper grants no authority and never resolves a new Workspace or opens
/// an absolute path. It opens every component without following symlinks,
/// requires a regular file, checks fstat's size, and performs one successful
/// nonblocking read of at most `max_bytes + 1` bytes. Only EINTR is retried. Text
/// decoding, line selection and response projection remain with the File effect.
pub fn read_original_media_file(
    root: &File,
    relative: &str,
    max_bytes: usize,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<OriginalMediaFileRead> {
    let mut operation = WorkspaceFileIo {
        budget,
        deadline,
        assert_current: &mut assert_current,
    };
    operation.check()?;
    ensure!(
        (1..=MAX_READ_BYTES).contains(&max_bytes),
        "invalid requested file read budget",
    );
    let (file, metadata) = open_original_media_file(root, relative, &mut operation)?;
    ensure!(metadata.is_file(), "workspace path is not a regular file");
    read_opened_file(
        &file,
        metadata.len(),
        max_bytes,
        budget,
        &mut operation,
        FileReadFailureMode::Media,
    )
}

/// Read the original File effect's canonical raw Unix path with its fixed cap.
///
/// The caller owns the selected Workspace checks around this physical effect.
/// Lexical, live-guard, deadline and allocation failures stay ordinary errors;
/// filesystem, file-kind and read-limit outcomes use `OriginalFileReadFailure`.
pub(crate) fn read_original_selected_workspace_file_from_root(
    root: &File,
    path: &[u8],
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<OriginalMediaFileRead> {
    let mut operation = WorkspaceFileIo {
        budget,
        deadline,
        assert_current: &mut assert_current,
    };
    operation.check()?;
    if path == b"." {
        return Err(OriginalFileReadFailure::NonRegularFile.into());
    }
    let (file, metadata) = open_original_selected_workspace_file(root, path, &mut operation)?;
    if !metadata.is_file() {
        return Err(OriginalFileReadFailure::NonRegularFile.into());
    }
    read_opened_file(
        &file,
        metadata.len(),
        MAX_READ_BYTES,
        budget,
        &mut operation,
        FileReadFailureMode::SelectedWorkspace,
    )
}

fn read_opened_file(
    file: &File,
    size: u64,
    max_bytes: usize,
    budget: &Arc<dyn AllocationBudget>,
    operation: &mut WorkspaceFileIo<'_, impl FnMut() -> Result<()>>,
    failure_mode: FileReadFailureMode,
) -> Result<OriginalMediaFileRead> {
    if size > max_bytes as u64 {
        return Err(match failure_mode {
            FileReadFailureMode::Media => anyhow::anyhow!("file exceeds requested read budget"),
            FileReadFailureMode::SelectedWorkspace => {
                OriginalFileReadFailure::ReadBudgetExceeded.into()
            }
        });
    }

    // The extra byte detects growth after fstat. CoreBuffer funds both the
    // actual capacity and shared owner; no unaccounted raw Vec or byte copy is
    // introduced. The closure cannot resize or retain the borrowed storage.
    let requested = max_bytes + 1;
    let mut output = CoreBuffer::builder(budget, requested);
    let mut effect_error = None;
    let written = output.write_chunk(requested, |bytes| {
        match read_once(file, bytes, operation, failure_mode) {
            Ok(count) => Ok(count),
            Err(error) => {
                effect_error = Some(error);
                Err(AllocationError::Unavailable)
            }
        }
    });
    if let Some(error) = effect_error {
        return Err(error);
    }
    let written = written?;
    if written > max_bytes {
        return Err(match failure_mode {
            FileReadFailureMode::Media => anyhow::anyhow!("file exceeds requested read budget"),
            FileReadFailureMode::SelectedWorkspace => {
                OriginalFileReadFailure::ReadBudgetExceeded.into()
            }
        });
    }
    let bytes = output.finish()?;
    operation.check()?;
    Ok(OriginalMediaFileRead { bytes, size })
}

fn open_original_selected_workspace_file(
    root: &File,
    path: &[u8],
    operation: &mut WorkspaceFileIo<'_, impl FnMut() -> Result<()>>,
) -> Result<(File, Metadata)> {
    operation.work(path.len())?;
    validate_original_file_path(path, false)?;

    let root_metadata = operation
        .metadata(root)?
        .map_err(|error| selected_workspace_io_failure(error, None))?;
    ensure!(
        root_metadata.is_dir(),
        "selected Workspace descriptor is not a directory",
    );

    let file = operation
        .open_relative_with_component(root, path)?
        .map_err(|(error, component)| selected_workspace_io_failure(error, Some(component)))?;
    let metadata = operation
        .metadata(&file)?
        .map_err(|error| selected_workspace_io_failure(error, None))?;
    Ok((file, metadata))
}

fn selected_workspace_io_failure(error: io::Error, component: Option<usize>) -> anyhow::Error {
    OriginalFileReadFailure::Io {
        component,
        errno: error.raw_os_error(),
    }
    .into()
}

fn open_original_media_file(
    root: &File,
    relative: &str,
    operation: &mut WorkspaceFileIo<'_, impl FnMut() -> Result<()>>,
) -> Result<(File, Metadata)> {
    operation.work(relative.len())?;
    validate_original_file_path(relative.as_bytes(), false)?;

    ensure!(
        operation
            .metadata(root)?
            .context("selected Workspace descriptor is unavailable")?
            .is_dir(),
        "selected Workspace descriptor is not a directory",
    );

    let file = operation
        .open_relative(root, relative.as_bytes())?
        .context("workspace file open failed")?;
    let metadata = operation
        .metadata(&file)?
        .context("workspace file metadata is unavailable")?;
    Ok((file, metadata))
}

fn read_once(
    file: &File,
    bytes: &mut [u8],
    operation: &mut WorkspaceFileIo<'_, impl FnMut() -> Result<()>>,
    failure_mode: FileReadFailureMode,
) -> Result<usize> {
    loop {
        operation.work(1)?;
        operation.check()?;
        // SAFETY: the file is borrowed live and bytes is the complete writable
        // prepaid slice, bounded by MAX_READ_BYTES + 1.
        let count = unsafe { libc::read(file.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        let error = (count < 0).then(io::Error::last_os_error);
        operation.check()?;
        if let Some(error) = error {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(match failure_mode {
                FileReadFailureMode::Media => {
                    anyhow::Error::new(error).context("workspace file read failed")
                }
                FileReadFailureMode::SelectedWorkspace => {
                    selected_workspace_io_failure(error, None)
                }
            });
        }
        // A nonnegative ssize_t fits usize; read cannot exceed the supplied
        // slice length. Do not fill a short read or issue an EOF probe.
        return Ok(count as usize);
    }
}

#[cfg(test)]
#[path = "original_media_file_read_tests.rs"]
mod tests;

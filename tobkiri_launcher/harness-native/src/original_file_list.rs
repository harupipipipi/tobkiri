//! Physical, descriptor-relative enumeration for the original untracked File list.

use crate::original_file_path_policy::{compare_original_file_path, validate_original_file_path};
use crate::original_file_search_pattern::OriginalFileSearchPattern;
use crate::original_workspace_file::{WorkspaceFileIo, own_descriptor};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::CStr,
    fmt,
    fs::File,
    io,
    os::fd::{AsRawFd, IntoRawFd},
    ptr::NonNull,
    sync::Arc,
    time::Instant,
};
use tobkiri_canon::{
    AllocationBudget, AllocationError, AllocationKind, AllocationRequest, CoreBuffer,
};

const MAX_RESULTS: usize = 10_000;
// One libc directory stream at a time. This includes the bounded directory
// read buffer (up to 1 MiB on supported libc implementations) and DIR metadata.
const DIRECTORY_STORAGE: usize = 1024 * 1024 + 4096;

/// List physical paths for an already authorized original File invocation.
///
/// The caller owns the signed File/Workspace authorization, pinned selected
/// Workspace descriptor, and the repeated selected-mount identity checks.
/// `assert_current` must check live authorization and cancellation. This helper
/// grants no authority and opens no absolute path. Every component is opened
/// with nofollow, and the leaf is nonblocking. `directory` is the original
/// canonical POSIX byte spelling; `b"."` selects the root. Unix filename bytes
/// are preserved, including names Python decodes with surrogateescape.
///
/// The private result wire is a big-endian u32 count, followed by that many
/// entries: u32 path byte length, raw path bytes, u8 kind (0 other, 1 regular,
/// 2 directory), and signed i64 Unix size. The returned bytes retain the
/// allocation owner.
/// Recursive traversal omits directories, visits sorted children with a LIFO
/// directory stack, selects at most 10,000 paths, globally sorts those paths,
/// and reopens each from the pinned root before collecting result metadata.
/// Physical errors on children are skipped; guard and resource errors propagate.
pub fn list_original_workspace_files(
    root: &File,
    directory: &[u8],
    recursive: bool,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<CoreBuffer> {
    let mut operation = WorkspaceFileIo {
        budget,
        deadline,
        assert_current: &mut assert_current,
    };
    operation.check()?;
    ensure!(
        cfg!(any(target_os = "macos", target_os = "linux")),
        "physical workspace lists are unsupported on this host",
    );
    operation.work(directory.len())?;
    validate_original_file_path(directory, true)?;
    let opened = operation.open(root, directory)??;
    ensure!(
        operation.metadata(&opened)??.is_dir(),
        "workspace list path is not a directory",
    );
    let mut selected = traverse_original_workspace_paths(
        root,
        directory,
        opened,
        recursive,
        !recursive,
        &mut operation,
        budget,
    )?;
    operation.sort(&mut selected)?;
    let mut items = FundedVec::new(budget);
    let mut output_length = 4_usize;
    for path in selected.values.drain(..) {
        operation.check()?;
        operation.work(path.len())?;
        if validate_original_file_path(path.as_bytes(), false).is_err() {
            continue;
        }
        let file = match operation.open(root, path.as_bytes())? {
            Ok(file) => file,
            Err(_) => continue,
        };
        let metadata = match operation.metadata(&file)? {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        u32::try_from(path.len()).context("workspace list path exceeds wire limit")?;
        output_length = output_length
            .checked_add(13)
            .and_then(|length| length.checked_add(path.len()))
            .context("workspace list output length overflow")?;
        items.push(Listed {
            path,
            kind: if metadata.is_file() {
                1
            } else if metadata.is_dir() {
                2
            } else {
                0
            },
            size: metadata.len() as i64,
        })?;
    }
    drop(selected);
    operation.check()?;
    let output = CoreBuffer::write_exact(output_length, budget, |bytes| {
        bytes[..4].copy_from_slice(&(items.values.len() as u32).to_be_bytes());
        let mut offset = 4;
        for item in &items.values {
            bytes[offset..offset + 4].copy_from_slice(&(item.path.len() as u32).to_be_bytes());
            offset += 4;
            bytes[offset..offset + item.path.len()].copy_from_slice(item.path.as_bytes());
            offset += item.path.len();
            bytes[offset] = item.kind;
            offset += 1;
            bytes[offset..offset + 8].copy_from_slice(&item.size.to_be_bytes());
            offset += 8;
        }
        Ok(())
    })?;
    operation.check()?;
    Ok(output)
}

/// Search sorted physical paths from an already authorized original File invocation.
///
/// The caller owns signed File/Workspace authorization, the pinned selected
/// Workspace descriptor, and repeated selected-mount identity checks.
/// `assert_current` checks live authorization and cancellation. The initial
/// directory's physical open/stat failures are returned as
/// [`OriginalFileSearchFailure`]; physical errors while walking children are
/// skipped. `pattern` is the pattern already trimmed by the File Pack. The
/// result is an owned wire buffer: success byte `0`, big-endian
/// u32 match count, then sorted rows of big-endian u32 path byte length and raw
/// Unix path bytes. The recursive 10,000-candidate cap is applied before
/// matching and includes directories.
pub fn search_original_workspace_files(
    root: &File,
    directory: &[u8],
    pattern: &str,
    budget: &Arc<dyn AllocationBudget>,
    deadline: Instant,
    mut assert_current: impl FnMut() -> Result<()>,
) -> Result<CoreBuffer> {
    let mut operation = WorkspaceFileIo {
        budget,
        deadline,
        assert_current: &mut assert_current,
    };
    operation.check()?;
    ensure!(
        cfg!(any(target_os = "macos", target_os = "linux")),
        "physical workspace search is unsupported on this host",
    );
    operation.work(directory.len())?;
    validate_original_file_path(directory, true)?;
    operation.work(pattern.len())?;
    let matcher = OriginalFileSearchPattern::compile(pattern, budget)?;
    operation.check()?;
    let opened: Result<File> = if directory == b"." {
        operation
            .duplicate(root)?
            .map_err(|error| search_io_error(error, None))
    } else {
        match operation.open_relative_with_component(root, directory)? {
            Ok(file) => Ok(file),
            Err((error, component)) => Err(search_io_error(error, Some(component))),
        }
    };
    let opened = opened?;
    let metadata = operation
        .metadata(&opened)?
        .map_err(|error| search_io_error(error, None))?;
    if !metadata.is_dir() {
        return Err(OriginalFileSearchFailure::NonDirectory.into());
    }

    let mut candidates = traverse_original_workspace_paths(
        root,
        directory,
        opened,
        true,
        true,
        &mut operation,
        budget,
    )?;
    operation.sort(&mut candidates)?;
    let mut matches = FundedVec::new(budget);
    for candidate in candidates.values.drain(..) {
        operation.check()?;
        operation.work(candidate.len())?;
        let matched = matcher.matches(candidate.as_bytes(), |work| {
            operation.work(work)?;
            operation.check()
        })? || matcher.matches(basename(candidate.as_bytes()), |work| {
            operation.work(work)?;
            operation.check()
        })?;
        if matched {
            matches.push(candidate)?;
        }
    }
    drop(candidates);

    let mut output_length = 5_usize;
    for path in &matches.values {
        operation.check()?;
        u32::try_from(path.len()).context("workspace search path exceeds wire limit")?;
        output_length = output_length
            .checked_add(4)
            .and_then(|length| length.checked_add(path.len()))
            .context("workspace search output length overflow")?;
    }
    let count = u32::try_from(matches.values.len())
        .context("workspace search result count exceeds wire limit")?;
    let output = CoreBuffer::write_exact(output_length, budget, |bytes| {
        bytes[0] = 0;
        bytes[1..5].copy_from_slice(&count.to_be_bytes());
        let mut offset = 5;
        for path in &matches.values {
            bytes[offset..offset + 4].copy_from_slice(&(path.len() as u32).to_be_bytes());
            offset += 4;
            bytes[offset..offset + path.len()].copy_from_slice(path.as_bytes());
            offset += path.len();
        }
        Ok(())
    })?;
    operation.check()?;
    Ok(output)
}

/// An initial physical search directory outcome suitable for wire conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginalFileSearchFailure {
    /// Opening the initial directory or reading its metadata failed.
    Io {
        /// Failed zero-based canonical path component, when the open failed.
        component: Option<usize>,
        /// Raw Unix errno supplied by the operating system, when available.
        errno: Option<i32>,
    },
    /// The initial path resolved but its descriptor is not a directory.
    NonDirectory,
}

impl fmt::Display for OriginalFileSearchFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { component, errno } => write!(
                formatter,
                "workspace search directory I/O failed (component {component:?}, errno {errno:?})"
            ),
            Self::NonDirectory => formatter.write_str("workspace search path is not a directory"),
        }
    }
}

impl std::error::Error for OriginalFileSearchFailure {}

fn search_io_error(error: io::Error, component: Option<usize>) -> anyhow::Error {
    OriginalFileSearchFailure::Io {
        component,
        errno: error.raw_os_error(),
    }
    .into()
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|byte| *byte == b'/').next().unwrap_or(path)
}

fn traverse_original_workspace_paths<F: FnMut() -> Result<()>>(
    root: &File,
    directory: &[u8],
    opened: File,
    recursive: bool,
    include_directories: bool,
    operation: &mut WorkspaceFileIo<'_, F>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<FundedVec<CoreBuffer>> {
    let mut pending = FundedVec::new(budget);
    pending.push(Pending {
        path: CoreBuffer::copy_from(directory, budget)?,
        file: opened,
    })?;
    let mut selected = FundedVec::new(budget);
    while selected.values.len() < MAX_RESULTS {
        let Some(current) = pending.values.pop() else {
            break;
        };
        operation.check()?;
        let names = match operation.names(&current.file)? {
            Ok(names) => names,
            Err(_) => continue,
        };
        for name in &names.values {
            operation.check()?;
            if excluded(name.as_bytes()) {
                continue;
            }
            let relative = join(current.path.as_bytes(), name.as_bytes(), budget)?;
            operation.work(relative.len())?;
            if validate_original_file_path(relative.as_bytes(), false).is_err() {
                continue;
            }
            let child = match operation.open(root, relative.as_bytes())? {
                Ok(child) => child,
                Err(_) => continue,
            };
            let metadata = match operation.metadata(&child)? {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.is_dir() && recursive {
                if include_directories {
                    selected.push(relative.share())?;
                }
                pending.push(Pending {
                    path: relative,
                    file: child,
                })?;
            } else {
                selected.push(relative)?;
            }
            if selected.values.len() >= MAX_RESULTS {
                break;
            }
        }
        if !recursive {
            break;
        }
    }
    // Close every unused pending directory before the caller's next pass.
    drop(pending);
    Ok(selected)
}

struct Pending {
    path: CoreBuffer,
    file: File,
}

struct Listed {
    path: CoreBuffer,
    kind: u8,
    size: i64,
}

impl<F: FnMut() -> Result<()>> WorkspaceFileIo<'_, F> {
    fn duplicate(&mut self, file: &File) -> Result<io::Result<File>> {
        loop {
            self.work(1)?;
            self.check()?;
            // SAFETY: the borrowed file is live; the result is a new owner.
            let descriptor = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            // SAFETY: fcntl returns a new owned descriptor or an error.
            let opened = unsafe { own_descriptor(descriptor) };
            self.check()?;
            match opened {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return Ok(result),
            }
        }
    }

    fn open(&mut self, root: &File, relative: &[u8]) -> Result<io::Result<File>> {
        self.work(relative.len())?;
        if relative == b"." {
            return self.duplicate(root);
        }
        self.open_relative(root, relative)
    }

    fn names(&mut self, file: &File) -> Result<io::Result<FundedVec<CoreBuffer>>> {
        let mut storage = Reservation::new(self.budget);
        storage.charge(DIRECTORY_STORAGE, 1)?;
        // A new open description keeps this scan's cursor independent of the
        // pinned root and other scans. Never walk an absolute descriptor path.
        let cursor = match self.open_at(file, c".", true)? {
            Ok(cursor) => cursor,
            Err(error) => return Ok(Err(error)),
        };
        self.work(1)?;
        self.check()?;
        // SAFETY: cursor owns its descriptor. fdopendir takes ownership only
        // on success, after which Directory alone is responsible for closedir.
        let pointer = unsafe { libc::fdopendir(cursor.as_raw_fd()) };
        let directory = match NonNull::new(pointer) {
            Some(pointer) => {
                let _ = cursor.into_raw_fd();
                Ok(Directory {
                    pointer,
                    _storage: storage,
                })
            }
            None => Err(io::Error::last_os_error()),
        };
        self.check()?;
        let directory = match directory {
            Ok(directory) => directory,
            Err(error) => return Ok(Err(error)),
        };
        let mut names = FundedVec::new(self.budget);
        loop {
            self.work(1)?;
            self.check()?;
            clear_errno();
            // SAFETY: directory exclusively owns a live DIR stream. Entry is
            // borrowed only until the next readdir call, and copied beforehand.
            let entry = unsafe { libc::readdir(directory.pointer.as_ptr()) };
            let error = if entry.is_null() {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            self.check()?;
            if let Some(error) = error {
                if error.raw_os_error() == Some(0) {
                    break;
                }
                return Ok(Err(error));
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            ensure!(
                !name.is_empty() && !name.contains(&b'/'),
                "invalid directory entry"
            );
            self.work(name.len())?;
            names.push(CoreBuffer::copy_from(name, self.budget)?)?;
        }
        drop(directory);
        self.sort(&mut names)?;
        Ok(Ok(names))
    }

    fn sort(&mut self, paths: &mut FundedVec<CoreBuffer>) -> Result<()> {
        let passes = usize::BITS - paths.values.len().leading_zeros();
        for path in &paths.values {
            self.work(
                path.len()
                    .checked_mul(passes as usize + 1)
                    .context("workspace list sort work overflow")?,
            )?;
        }
        self.check()?;
        // Unstable sorting is allocation-free. Equal byte paths remain equal
        // under mutation too; entries are neither deduplicated nor reordered
        // by metadata. Stability cannot change the selected path sequence.
        paths.values.sort_unstable_by(|left, right| {
            compare_original_file_path(left.as_bytes(), right.as_bytes())
        });
        self.check()
    }
}

fn join(directory: &[u8], name: &[u8], budget: &Arc<dyn AllocationBudget>) -> Result<CoreBuffer> {
    if directory == b"." {
        return Ok(CoreBuffer::copy_from(name, budget)?);
    }
    let length = directory
        .len()
        .checked_add(1)
        .and_then(|length| length.checked_add(name.len()))
        .context("workspace list path length overflow")?;
    Ok(CoreBuffer::write_exact(length, budget, |bytes| {
        bytes[..directory.len()].copy_from_slice(directory);
        bytes[directory.len()] = b'/';
        bytes[directory.len() + 1..].copy_from_slice(name);
        Ok(())
    })?)
}

fn excluded(name: &[u8]) -> bool {
    matches!(
        name,
        b".git" | b".venv" | b"build" | b"dist" | b"node_modules" | b"target" | b"vendor"
    )
}

struct Directory {
    pointer: NonNull<libc::DIR>,
    _storage: Reservation,
}

impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: fdopendir transferred this unique stream to Directory.
        unsafe {
            libc::closedir(self.pointer.as_ptr());
        }
    }
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: libc exposes this thread's errno storage.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(target_os = "linux")]
fn clear_errno() {
    // SAFETY: libc exposes this thread's errno storage.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clear_errno() {
    // This adapter's physical directory stream is supported only on these
    // hosts; other Unix targets must fail before reaching enumeration.
}

// Storage precedes its lease so physical destruction always precedes release.
// Growth funds both the existing and replacement allocations before reserve.
struct FundedVec<T> {
    values: Vec<T>,
    reservation: Reservation,
}

impl<T> FundedVec<T> {
    fn new(budget: &Arc<dyn AllocationBudget>) -> Self {
        Self {
            values: Vec::new(),
            reservation: Reservation::new(budget),
        }
    }

    fn push(&mut self, value: T) -> Result<()> {
        if self.values.len() == self.values.capacity() {
            let previous = self
                .values
                .capacity()
                .checked_mul(size_of::<T>())
                .context("workspace list capacity overflow")?;
            let count = self
                .values
                .capacity()
                .max(2)
                .checked_mul(2)
                .context("workspace list capacity overflow")?;
            let bytes = count
                .checked_mul(size_of::<T>())
                .context("workspace list capacity overflow")?;
            self.reservation.charge(bytes, count)?;
            self.values
                .try_reserve_exact(count - self.values.len())
                .map_err(|_| AllocationError::Allocator)?;
            ensure!(
                self.values.capacity() == count,
                "unsupported workspace list allocator capacity"
            );
            // The replacement is fully charged and the allocator has finished
            // freeing/reallocating the previous buffer before this release.
            self.reservation.release(previous);
        }
        self.values.push(value);
        Ok(())
    }
}

struct Reservation {
    budget: Arc<dyn AllocationBudget>,
    bytes: u64,
}

impl Reservation {
    fn new(budget: &Arc<dyn AllocationBudget>) -> Self {
        Self {
            budget: budget.clone(),
            bytes: 0,
        }
    }

    fn charge(&mut self, bytes: usize, elements: usize) -> Result<()> {
        let bytes = u64::try_from(bytes).context("workspace list capacity overflow")?;
        let total = self
            .bytes
            .checked_add(bytes)
            .context("workspace list capacity overflow")?;
        self.budget.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes,
            elements: u64::try_from(elements).context("workspace list element overflow")?,
            depth: 0,
            work: bytes,
        })?;
        self.bytes = total;
        Ok(())
    }

    fn release(&mut self, bytes: usize) {
        let bytes = bytes as u64;
        self.bytes -= bytes;
        self.budget.release(bytes);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[cfg(test)]
#[path = "original_file_list_tests.rs"]
mod tests;

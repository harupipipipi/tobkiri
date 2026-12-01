//! Guarded descriptor operations for an already pinned original Workspace.

use anyhow::{Context, Result, ensure};
use std::{
    ffi::CStr,
    fmt,
    fs::{File, Metadata},
    io,
    os::fd::{AsRawFd, FromRawFd},
    sync::Arc,
    time::Instant,
};
use tobkiri_canon::{AllocationBudget, AllocationKind, AllocationRequest, CoreBuffer};

/// A physical outcome from reading one original selected Workspace file.
///
/// Authorization, allocation-budget, deadline, cancellation and lexical path
/// failures remain ordinary `anyhow` errors. `component` is the zero-based
/// canonical path component for an `openat` failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginalFileReadFailure {
    /// A filesystem operation failed. `errno` is absent when the OS supplied
    /// no raw errno, and `component` is absent for descriptor metadata or read.
    Io {
        /// Canonical path component associated with an `openat` failure.
        component: Option<usize>,
        /// Raw Unix errno, when supplied by the operating system.
        errno: Option<i32>,
    },
    /// The path resolved, but its final descriptor was not a regular file.
    NonRegularFile,
    /// The initial size or the bounded read exceeded the fixed read limit.
    ReadBudgetExceeded,
}

impl fmt::Display for OriginalFileReadFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { component, errno } => write!(
                formatter,
                "workspace file I/O failed (component {component:?}, errno {errno:?})"
            ),
            Self::NonRegularFile => formatter.write_str("workspace path is not a regular file"),
            Self::ReadBudgetExceeded => formatter.write_str("file exceeds requested read budget"),
        }
    }
}

impl std::error::Error for OriginalFileReadFailure {}

/// The caller supplies the pinned root, validated path, and live effect guard.
/// Outer errors stop the effect. Inner I/O errors can be skipped by listing.
pub(crate) struct WorkspaceFileIo<'a, F> {
    pub(crate) budget: &'a Arc<dyn AllocationBudget>,
    pub(crate) deadline: Instant,
    pub(crate) assert_current: &'a mut F,
}

impl<F: FnMut() -> Result<()>> WorkspaceFileIo<'_, F> {
    pub(crate) fn check(&mut self) -> Result<()> {
        ensure!(
            Instant::now() < self.deadline,
            "file inspection deadline exceeded",
        );
        (self.assert_current)()?;
        ensure!(
            Instant::now() < self.deadline,
            "file inspection deadline exceeded",
        );
        Ok(())
    }

    pub(crate) fn work(&self, work: usize) -> Result<()> {
        self.budget.reserve(AllocationRequest {
            kind: AllocationKind::Temporary,
            bytes: 0,
            elements: 0,
            depth: 0,
            work: u64::try_from(work).context("file inspection work overflow")?,
        })?;
        Ok(())
    }

    pub(crate) fn metadata(&mut self, file: &File) -> Result<io::Result<Metadata>> {
        self.work(1)?;
        self.check()?;
        let metadata = file.metadata();
        self.check()?;
        Ok(metadata)
    }

    /// Walk a validated nonempty relative path without following links.
    pub(crate) fn open_relative(
        &mut self,
        root: &File,
        relative: &[u8],
    ) -> Result<io::Result<File>> {
        let opened = self.open_relative_with_component(root, relative)?;
        Ok(match opened {
            Ok(file) => Ok(file),
            Err((error, _component)) => Err(error),
        })
    }

    /// Open a validated path and preserve the failed zero-based component.
    pub(crate) fn open_relative_with_component(
        &mut self,
        root: &File,
        relative: &[u8],
    ) -> Result<std::result::Result<File, (io::Error, usize)>> {
        let length = relative
            .len()
            .checked_add(1)
            .context("workspace path length overflow")?;
        let path = CoreBuffer::write_exact(length, self.budget, |bytes| {
            bytes[..relative.len()].copy_from_slice(relative);
            for byte in &mut bytes[..relative.len()] {
                if *byte == b'/' {
                    *byte = 0;
                }
            }
            bytes[relative.len()] = 0;
            Ok(())
        })?;
        let mut components = path
            .as_bytes()
            .split_inclusive(|byte| *byte == 0)
            .peekable();
        let mut current = None;
        let mut component_index = 0;
        while let Some(component) = components.next() {
            let name =
                CStr::from_bytes_with_nul(component).context("invalid workspace component")?;
            let parent = current.as_ref().unwrap_or(root);
            match self.open_at(parent, name, components.peek().is_some())? {
                Ok(file) => current = Some(file),
                Err(error) => return Ok(Err((error, component_index))),
            }
            component_index += 1;
        }
        Ok(Ok(current.context("workspace path is empty")?))
    }

    /// Open one name relative to a descriptor. Directory streams also use dot.
    pub(crate) fn open_at(
        &mut self,
        parent: &File,
        name: &CStr,
        directory: bool,
    ) -> Result<io::Result<File>> {
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if directory {
                libc::O_DIRECTORY
            } else {
                libc::O_NONBLOCK | libc::O_NOCTTY
            };
        loop {
            self.work(1)?;
            self.check()?;
            // SAFETY: parent and the NUL-terminated name are live borrows.
            let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
            // SAFETY: a successful openat returns a new owned descriptor.
            let opened = unsafe { own_descriptor(descriptor) };
            self.check()?;
            match opened {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return Ok(result),
            }
        }
    }
}

/// Convert a descriptor syscall's result to its single owning File.
///
/// The caller must pass a fresh descriptor (or an error result).
pub(crate) unsafe fn own_descriptor(descriptor: libc::c_int) -> io::Result<File> {
    if descriptor < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: by contract, this call takes exclusive ownership.
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }
}

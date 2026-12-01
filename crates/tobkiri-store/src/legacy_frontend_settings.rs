//! Native custody of the shared frontend settings document and its Python lock.

use crate::{
    DataRoot, StoreError,
    secure::{
        OwnedEntry, OwnedFileSnapshot, file_identity, has_owned_link, open_dir,
        open_existing_owned_at, read_existing_owned_at, stat_entry, temporary_name,
    },
    validate_relative,
};
use std::{
    ffi::{CStr, CString},
    fs::{File, Permissions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};

const PRIMARY: &CStr = c"frontend_settings.json";
const BACKUP: &CStr = c"frontend_settings.json.bak";
const LOCK: &CStr = c"frontend_settings.json.lock";
const DOCUMENT_LIMIT: usize = 1024 * 1024;

/// Separate failed preparation from an attempted primary replacement.
#[derive(Debug, thiserror::Error)]
pub enum FrontendSettingsCommitError<E> {
    /// The primary document was not replaced.
    #[error("frontend settings failed before replacement")]
    BeforePublish(#[source] StoreError),
    /// The authenticated caller retired before replacement.
    #[error("frontend settings authority changed")]
    Guard(E),
    /// The receipt may already have been saved. Reconcile before repeating.
    #[error("frontend settings replacement outcome is uncertain")]
    Uncertain(#[source] StoreError),
}

struct Observation {
    bytes: Vec<u8>,
    file: OwnedFileSnapshot,
}

/// A pending writer retaining the exact original directory and lock descriptor.
/// Busy attempts never reopen the lock or observe the primary document.
pub struct FrontendSettingsLock {
    root: DataRoot,
    relative: PathBuf,
    directory: Arc<File>,
    file: Option<File>,
}

/// A single settings transaction holding the original persistent lock inode.
/// Only native owner code may stage or publish a document using this handle.
pub struct FrontendSettingsTransaction {
    root: DataRoot,
    relative: PathBuf,
    directory: Arc<File>,
    lock: OwnedFileSnapshot,
    primary: Option<Observation>,
    backup: Option<Observation>,
    retired: bool,
}

impl DataRoot {
    /// Observe the native owner's fixed settings directory without locking or repair.
    /// The trusted adapter selects the relative directory, with no guest input.
    pub fn read_original_frontend_settings(
        &self,
        relative: &Path,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let current = reopen_current_root(self)?;
        let Some(directory) = optional(settings_directory(&current, relative, false))? else {
            let current = reopen_current_root(self)?;
            if optional(settings_directory(&current, relative, false))?.is_some() {
                return Err(binding_changed());
            }
            return Ok(None);
        };
        let snapshot = read_document(&directory, PRIMARY)?;
        verify_current_directory(self, relative, &directory)?;
        verify_observation(&directory, PRIMARY, snapshot.as_ref())?;
        Ok(snapshot.map(|snapshot| snapshot.bytes))
    }

    /// Pin the existing writer's persistent lock without acquiring it.
    /// The caller supplies cancellation, deadline and authority checks on retries.
    pub fn open_original_frontend_settings_lock(
        &self,
        relative: &Path,
    ) -> Result<FrontendSettingsLock, StoreError> {
        let current = reopen_current_root(self)?;
        let directory = Arc::new(settings_directory(&current, relative, true)?);
        verify_current_directory(self, relative, &directory)?;
        let file = open_lock_file(&directory)?;
        let pending = FrontendSettingsLock {
            root: self.clone(),
            relative: relative.to_owned(),
            directory,
            file: Some(file),
        };
        pending.verify_current()?;
        Ok(pending)
    }

    /// Acquire the existing writer's exclusive advisory lock without waiting.
    /// A contended lock returns `None` so the native owner can fence retries.
    pub fn try_lock_original_frontend_settings(
        &self,
        relative: &Path,
    ) -> Result<Option<FrontendSettingsTransaction>, StoreError> {
        self.open_original_frontend_settings_lock(relative)?
            .try_acquire()
    }
}

impl FrontendSettingsLock {
    /// Try the same descriptor again, observing the primary only after success.
    /// A successful attempt disarms this handle; dropping a busy handle closes it.
    pub fn try_acquire(&mut self) -> Result<Option<FrontendSettingsTransaction>, StoreError> {
        self.try_acquire_with(acquire_lock)
    }

    fn verify_current(&self) -> Result<(), StoreError> {
        verify_current_directory(&self.root, &self.relative, &self.directory)?;
        let file = self.file.as_ref().ok_or_else(binding_changed)?;
        if !has_owned_link(&self.directory, LOCK, file)? {
            return Err(binding_changed());
        }
        Ok(())
    }

    fn try_acquire_with(
        &mut self,
        acquire: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<Option<FrontendSettingsTransaction>, StoreError> {
        self.verify_current()
            .inspect_err(|_| drop(self.file.take()))?;
        let acquired = acquire(self.file.as_ref().ok_or_else(binding_changed)?);
        // Even contention cannot hide a replaced lock, directory or data root.
        if let Err(error) = self.verify_current() {
            drop(self.file.take());
            return Err(error);
        }
        if let Err(error) = acquired {
            if error.kind() == io::ErrorKind::WouldBlock
                || error.raw_os_error() == Some(libc::EACCES)
            {
                return Ok(None);
            }
            drop(self.file.take());
            return Err(error.into());
        }
        // Take custody before any fallible observation so failure releases flock.
        let lock = OwnedFileSnapshot::capture(self.file.take().ok_or_else(binding_changed)?)?;
        lock.verify_current(&self.directory, LOCK)?;
        let primary = read_document(&self.directory, PRIMARY)?;
        let owner = FrontendSettingsTransaction {
            root: self.root.clone(),
            relative: self.relative.clone(),
            directory: self.directory.clone(),
            lock,
            primary,
            backup: None,
            retired: false,
        };
        owner.verify_current()?;
        Ok(Some(owner))
    }
}

impl FrontendSettingsTransaction {
    /// Borrow the original primary bytes while the physical lock is held.
    pub fn primary(&self) -> Option<&[u8]> {
        self.primary
            .as_ref()
            .map(|snapshot| snapshot.bytes.as_slice())
    }

    /// Read the backup under the same lock. Call this only when the original
    /// operation supports repair. The native caller must validate the bytes.
    pub fn observe_backup(&mut self) -> Result<Option<&[u8]>, StoreError> {
        self.verify_current()?;
        self.backup = read_document(&self.directory, BACKUP)?;
        self.verify_current()?;
        Ok(self
            .backup
            .as_ref()
            .map(|snapshot| snapshot.bytes.as_slice()))
    }

    /// Restore the exact backup already inspected by the caller. A missing
    /// primary is an empty store and is never restored implicitly.
    pub fn restore_observed_backup<E>(
        &mut self,
        fence: impl FnMut() -> Result<(), E>,
    ) -> Result<(), FrontendSettingsCommitError<E>> {
        self.restore_backup(None, fence)
    }

    /// Restore the same observed backup, serialized by the admitted settings owner.
    /// The owner validates the original bytes and supplies their equivalent encoding.
    pub fn restore_reencoded_backup<E>(
        &mut self,
        document: &[u8],
        fence: impl FnMut() -> Result<(), E>,
    ) -> Result<(), FrontendSettingsCommitError<E>> {
        self.restore_backup(Some(document), fence)
    }

    fn restore_backup<E>(
        &mut self,
        encoding: Option<&[u8]>,
        mut fence: impl FnMut() -> Result<(), E>,
    ) -> Result<(), FrontendSettingsCommitError<E>> {
        use FrontendSettingsCommitError::{BeforePublish, Uncertain};

        self.verify_current().map_err(BeforePublish)?;
        let (Some(primary), Some(backup)) = (self.primary.as_ref(), self.backup.take()) else {
            return Err(BeforePublish(StoreError::NotFound));
        };
        let document = encoding.unwrap_or(&backup.bytes);
        if document.len() > DOCUMENT_LIMIT {
            return Err(BeforePublish(StoreError::Quota));
        }
        let mode = primary.file.permissions();
        let restored = self.replace(
            PRIMARY,
            document,
            mode,
            || backup.file.verify_current(&self.directory, BACKUP),
            &mut fence,
            File::sync_all,
        );
        if matches!(restored, Err(Uncertain(_))) {
            self.retired = true;
        }
        let identity = restored?;
        // Publication occurred. Losing the resulting observation is uncertain,
        // and it must stop the pending mutation instead of replaying it.
        self.retired = true;
        let current = read_document(&self.directory, PRIMARY)
            .map_err(Uncertain)?
            .filter(|current| current.file.identity() == identity && current.bytes == document)
            .ok_or_else(|| Uncertain(binding_changed()))?;
        self.primary = Some(current);
        self.retired = false;
        Ok(())
    }

    /// Commit one replacement and its receipt in a single primary rename.
    /// The native caller provides a live authority fence before each rename.
    pub fn publish<E>(
        self,
        document: &[u8],
        fence: impl FnMut() -> Result<(), E>,
    ) -> Result<(), FrontendSettingsCommitError<E>> {
        self.publish_with_sync(document, fence, File::sync_all)
    }

    fn publish_with_sync<E>(
        self,
        document: &[u8],
        mut fence: impl FnMut() -> Result<(), E>,
        sync_primary: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<(), FrontendSettingsCommitError<E>> {
        use FrontendSettingsCommitError::{BeforePublish, Uncertain};

        if document.len() > DOCUMENT_LIMIT {
            return Err(BeforePublish(StoreError::Quota));
        }
        self.verify_current().map_err(BeforePublish)?;
        if let Some(primary) = &self.primary {
            let backup =
                optional(open_existing_owned_at(&self.directory, BACKUP)).map_err(BeforePublish)?;
            // A successful or uncertain backup swap does not replace the
            // primary. The refreshed backup always contains the same primary
            // observed under this lock and is synchronized before publication.
            self.replace(
                BACKUP,
                &primary.bytes,
                permissions(backup.as_ref()),
                || verify_entry(&self.directory, BACKUP, backup.as_ref()),
                &mut fence,
                File::sync_all,
            )
            .map_err(|error| match error {
                Uncertain(error) => BeforePublish(error),
                error => error,
            })?;
        }
        let primary = self.primary.as_ref().map(|snapshot| &snapshot.file);
        self.replace(
            PRIMARY,
            document,
            permissions(primary),
            || Ok(()),
            &mut fence,
            sync_primary,
        )?;
        Ok(())
    }

    fn verify_binding(&self) -> Result<(), StoreError> {
        if self.retired {
            return Err(StoreError::CommitUnknown);
        }
        verify_current_directory(&self.root, &self.relative, &self.directory)?;
        self.lock.verify_current(&self.directory, LOCK)
    }

    fn verify_current(&self) -> Result<(), StoreError> {
        self.verify_binding()?;
        verify_observation(&self.directory, PRIMARY, self.primary.as_ref())
    }

    fn replace<E>(
        &self,
        name: &CStr,
        bytes: &[u8],
        permissions: Permissions,
        verify: impl Fn() -> Result<(), StoreError>,
        fence: &mut impl FnMut() -> Result<(), E>,
        sync: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<(u64, u64), FrontendSettingsCommitError<E>> {
        use FrontendSettingsCommitError::{BeforePublish, Guard, Uncertain};

        let directory = &self.directory;
        let temporary = CString::new(temporary_name().map_err(BeforePublish)?)
            .expect("native temporary name is NUL-free");
        let mut staged = OwnedEntry::create(directory.clone(), temporary).map_err(BeforePublish)?;
        staged
            .file
            .write_all(bytes)
            .map_err(|error| BeforePublish(error.into()))?;
        staged
            .file
            .set_permissions(permissions)
            .map_err(|error| BeforePublish(error.into()))?;
        staged
            .file
            .sync_all()
            .map_err(|error| BeforePublish(error.into()))?;
        let snapshot = staged
            .file
            .try_clone()
            .map_err(|error| BeforePublish(error.into()))?;
        let snapshot = OwnedFileSnapshot::capture(snapshot).map_err(BeforePublish)?;
        self.verify_current().map_err(BeforePublish)?;
        verify().map_err(BeforePublish)?;
        fence().map_err(Guard)?;
        self.verify_current().map_err(BeforePublish)?;
        verify().map_err(BeforePublish)?;
        snapshot
            .verify_current(directory, &staged.name)
            .map_err(BeforePublish)?;

        let fd = directory.as_raw_fd();
        if unsafe { libc::renameat(fd, staged.name.as_ptr(), fd, name.as_ptr()) } != 0 {
            let error = io::Error::last_os_error();
            return if matches!(
                error.raw_os_error(),
                Some(libc::EIO | libc::EINTR | libc::ESTALE | libc::ETIMEDOUT)
            ) {
                Err(Uncertain(error.into()))
            } else {
                Err(BeforePublish(error.into()))
            };
        }
        sync(directory).map_err(|error| Uncertain(error.into()))?;
        self.verify_binding().map_err(Uncertain)?;
        if !has_owned_link(directory, name, &staged.file).map_err(Uncertain)? {
            return Err(Uncertain(binding_changed()));
        }
        Ok(snapshot.identity())
    }
}

fn permissions(snapshot: Option<&OwnedFileSnapshot>) -> Permissions {
    snapshot.map_or(
        Permissions::from_mode(0o600),
        OwnedFileSnapshot::permissions,
    )
}

fn optional<T>(result: Result<T, StoreError>) -> Result<Option<T>, StoreError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(StoreError::NotFound) => Ok(None),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn settings_directory(root: &DataRoot, relative: &Path, create: bool) -> Result<File, StoreError> {
    let mut directory = root.filesystem_protection_handle()?;
    for name in validate_relative(relative)? {
        directory = open_dir(&directory, &name, create)?;
        let metadata = directory.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(StoreError::Denied(
                "unsafe frontend settings directory".into(),
            ));
        }
    }
    Ok(directory)
}

fn reopen_current_root(root: &DataRoot) -> Result<DataRoot, StoreError> {
    let current = optional(DataRoot::open_existing(root.path()))?.ok_or_else(binding_changed)?;
    if file_identity(&root.filesystem_protection_handle()?)?
        != file_identity(&current.filesystem_protection_handle()?)?
    {
        return Err(binding_changed());
    }
    Ok(current)
}

fn verify_current_directory(
    root: &DataRoot,
    relative: &Path,
    directory: &File,
) -> Result<(), StoreError> {
    let root = reopen_current_root(root)?;
    let current =
        optional(settings_directory(&root, relative, false))?.ok_or_else(binding_changed)?;
    if file_identity(&current)? != file_identity(directory)? {
        return Err(binding_changed());
    }
    Ok(())
}

fn acquire_lock(file: &File) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_lock_file(directory: &File) -> Result<File, StoreError> {
    // Never unlink the lock inode: Python opens the very same pathname for
    // each writer, including updates and backup recovery.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            LOCK.as_ptr(),
            libc::O_RDWR
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK
                | libc::O_NOCTTY,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if !has_owned_link(directory, LOCK, &file)? {
        return Err(StoreError::Denied("unsafe frontend settings lock".into()));
    }
    Ok(file)
}

fn read_document(directory: &File, name: &CStr) -> Result<Option<Observation>, StoreError> {
    Ok(
        optional(read_existing_owned_at(directory, name, DOCUMENT_LIMIT))?
            .map(|(bytes, file)| Observation { bytes, file }),
    )
}

fn verify_observation(
    directory: &File,
    name: &CStr,
    observation: Option<&Observation>,
) -> Result<(), StoreError> {
    verify_entry(directory, name, observation.map(|snapshot| &snapshot.file))
}

fn verify_entry(
    directory: &File,
    name: &CStr,
    snapshot: Option<&OwnedFileSnapshot>,
) -> Result<(), StoreError> {
    if let Some(snapshot) = snapshot {
        return snapshot.verify_current(directory, name);
    }
    if optional(stat_entry(directory, name))?.is_some() {
        return Err(binding_changed());
    }
    Ok(())
}

fn binding_changed() -> StoreError {
    StoreError::Conflict("frontend settings binding changed".into())
}

#[cfg(test)]
#[path = "legacy_frontend_settings_tests.rs"]
mod tests;

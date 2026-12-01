//! The original Host credential document and its cooperative file lock.

use crate::{
    DataRoot, StoreError,
    secure::{
        OwnedEntry, OwnedFileSnapshot, file_identity, open_dir, read_existing_owned_at, stat_entry,
    },
};
use std::{
    ffi::CStr,
    fs::File,
    io::{ErrorKind, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

const DOCUMENT: &CStr = c"credentials.store.json";
const KEY: &CStr = c".credential-store.key";
const LOCK_FILE: &CStr = c"credential-broker.lock";

/// Native read custody over an already prepared original credential store.
/// The document remains tied to the original user-data root and lock.
pub struct LegacyCredentialRead {
    root: DataRoot,
    material: File,
    lock: OwnedEntry,
    lock_snapshot: OwnedFileSnapshot,
}

impl DataRoot {
    /// Try once to acquire the original credential-broker exclusive-create lock.
    /// Missing storage preparation returns `NotFound` and contention returns
    /// `Conflict`. The caller owns any wait deadline. This never prepares or
    /// chmods directories, opens the key, or reaps a pre-existing lock.
    pub fn try_lock_legacy_credential_read(&self) -> Result<LegacyCredentialRead, StoreError> {
        let (material, locks) = verified_directories(self)?;
        let pid = std::process::id();
        let acquired_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| StoreError::Unavailable("credential lock clock is invalid".into()))?
            .as_secs_f64();
        let payload = serde_json::to_vec(&serde_json::json!({
            "acquired_at": acquired_at,
            "owner": format!("pid:{pid}"),
            "pid": pid,
            "stale_after_seconds": null,
        }))
        .map_err(|_| StoreError::Invalid("credential lock payload is invalid".into()))?;
        let mut lock = OwnedEntry::create(Arc::new(locks), LOCK_FILE.to_owned()).map_err(
            |error| match error {
                StoreError::Io(error) if error.kind() == ErrorKind::AlreadyExists => {
                    StoreError::Conflict("credential broker lock is held".into())
                }
                error => error,
            },
        )?;
        lock.file.write_all(&payload)?;
        let lock_snapshot = snapshot_lock(&mut lock, &payload)?;
        let read = LegacyCredentialRead {
            root: self.clone(),
            material,
            lock,
            lock_snapshot,
        };
        read.verify_binding()?;
        Ok(read)
    }
}

impl LegacyCredentialRead {
    /// Capture bounded original bytes under the original lock. The original
    /// owner treats absent and non-file document entries as an empty store.
    /// The document and private key are never created by this read.
    pub fn read_document(&self, max_bytes: usize) -> Result<Option<Vec<u8>>, StoreError> {
        self.verify_binding()?;
        let document = match credential_entry(&self.material, DOCUMENT)? {
            Some(entry) if entry.st_mode & libc::S_IFMT == libc::S_IFREG => {
                if entry.st_mode & 0o077 != 0 {
                    return Err(StoreError::Denied(
                        "credential document is not private".into(),
                    ));
                }
                let (bytes, snapshot) =
                    read_existing_owned_at(&self.material, DOCUMENT, max_bytes)?;
                if snapshot.permissions().mode() & 0o077 != 0 {
                    return Err(StoreError::Denied(
                        "credential document is not private".into(),
                    ));
                }
                Some(bytes)
            }
            _ => None,
        };
        self.verify_binding()?;
        Ok(document)
    }

    fn verify_binding(&self) -> Result<(), StoreError> {
        let (material, locks) = verified_directories(&self.root)?;
        if file_identity(&material)? != file_identity(&self.material)?
            || file_identity(&locks)? != file_identity(&self.lock.directory)?
        {
            return Err(StoreError::Conflict(
                "credential directories changed".into(),
            ));
        }
        self.lock_snapshot
            .verify_current(&self.lock.directory, &self.lock.name)
    }
}

impl Drop for LegacyCredentialRead {
    fn drop(&mut self) {
        // A replacement owner may have changed the record in the same inode.
        if self
            .lock_snapshot
            .verify_current(&self.lock.directory, &self.lock.name)
            .is_err()
        {
            self.lock.preserve();
        }
    }
}

fn snapshot_lock(lock: &mut OwnedEntry, payload: &[u8]) -> Result<OwnedFileSnapshot, StoreError> {
    let identity = file_identity(&lock.file)?;
    match read_existing_owned_at(&lock.directory, &lock.name, payload.len()) {
        Ok((bytes, snapshot)) if bytes == payload && snapshot.identity() == identity => {
            Ok(snapshot)
        }
        _ => {
            lock.preserve();
            Err(StoreError::Conflict(
                "credential broker lock changed".into(),
            ))
        }
    }
}

fn verified_directories(root: &DataRoot) -> Result<(File, File), StoreError> {
    let user_data = root.filesystem_protection_handle()?;
    let owner = unsafe { libc::geteuid() };
    let metadata = user_data.metadata()?;
    if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
        return Err(StoreError::Denied(
            "credential user-data root is unsafe".into(),
        ));
    }
    let credentials = open_prepared_directory(&user_data, "credentials")?;
    let material = open_prepared_directory(&credentials, "material-store")?;
    let metadata = material.metadata()?;
    if metadata.uid() != owner || metadata.mode() & 0o777 != 0o700 {
        return Err(StoreError::Denied(
            "credential material root is unsafe".into(),
        ));
    }
    for entry in [DOCUMENT, KEY, c"locks", c"migration_backups"] {
        credential_entry(&material, entry)?;
    }
    let locks = open_prepared_directory(&material, "locks")?;
    Ok((material, locks))
}

fn open_prepared_directory(parent: &File, name: &str) -> Result<File, StoreError> {
    open_dir(parent, name, false).map_err(|error| match error {
        StoreError::Io(error) if error.kind() == ErrorKind::NotFound => StoreError::NotFound,
        error => error,
    })
}

fn credential_entry(directory: &File, name: &CStr) -> Result<Option<libc::stat>, StoreError> {
    match stat_entry(directory, name) {
        Ok(entry) if entry.st_mode & libc::S_IFMT == libc::S_IFLNK => {
            Err(StoreError::Denied("credential entry is a symlink".into()))
        }
        Ok(entry) => Ok(Some(entry)),
        Err(StoreError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;

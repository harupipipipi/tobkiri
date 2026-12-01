//! The original Host credential document and its cooperative file lock.

use crate::{
    DataRoot, LegacyCredentialCipher, LegacyCredentialCipherError, PreparedLegacyCredentialRecord,
    StoreError,
    secure::{
        OwnedEntry, OwnedFileSnapshot, file_identity, open_dir, read_existing_owned_at,
        read_private_existing_owned_entry_at, stat_entry,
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
use tobkiri_canon::CanonValue;
use zeroize::Zeroizing;

const DOCUMENT: &CStr = c"credentials.store.json";
const KEY: &CStr = c".credential-store.key";
const LOCK_FILE: &CStr = c"credential-broker.lock";

/// Original-owner continuations outside existing-key authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyCredentialReadContinuation {
    /// The original decoder/selector has no prepared record to authenticate.
    Unprepared,
    /// The original owner would need to create its private key.
    MissingKey,
    /// The existing key entry is outside the supported regular-file custody.
    UnsupportedKeyEntry,
}

/// The result of a scope already held by the trusted Host.
pub enum LegacyCredentialAuthentication<T = CanonValue> {
    /// Existing-key authentication and the requested local operation completed.
    Authenticated(T),
    /// No key was opened; the original owner must retain the next operation.
    Continue(LegacyCredentialReadContinuation),
}

/// Keep preparation, physical custody, and use failures independently typed.
#[derive(Debug, thiserror::Error)]
pub enum LegacyCredentialAuthenticationError<E> {
    /// The trusted original decoder/selector rejected its exact borrowed input.
    #[error("credential record preparation failed")]
    Preparation(#[source] E),
    /// The original physical document, key, directories, or lock changed/refused.
    #[error(transparent)]
    Storage(#[from] StoreError),
    /// Existing-key decoding or record authentication failed.
    #[error(transparent)]
    Cipher(#[from] LegacyCredentialCipherError),
    /// The authenticated record failed the caller's captured binding or expiry check.
    #[error("credential record is outside its requested binding")]
    Binding(#[source] E),
    /// The original material decoder rejected authenticated plaintext.
    #[error("credential material could not be consumed")]
    Material(#[source] E),
}

/// Native read custody over an already prepared original credential store.
/// The document remains tied to the original user-data root and lock.
pub struct LegacyCredentialRead {
    root: DataRoot,
    material: File,
    lock: OwnedEntry,
    lock_snapshot: OwnedFileSnapshot,
}

struct LockedCredentialRecord {
    fields: CanonValue,
    cipher: LegacyCredentialCipher,
    document: OwnedFileSnapshot,
    key: OwnedFileSnapshot,
}

impl LockedCredentialRecord {
    fn verify_current(&self, read: &LegacyCredentialRead) -> Result<(), StoreError> {
        self.key.verify_current(&read.material, KEY)?;
        self.document.verify_current(&read.material, DOCUMENT)?;
        read.verify_binding()
    }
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
        Ok(self
            .read_document_snapshot(max_bytes)?
            .map(|(bytes, _)| bytes))
    }

    /// Prepare from this lock's exact document before opening an existing key.
    /// The trusted callback owns original JSON/selection semantics. An absent
    /// or non-file document, or `None` from that callback, continues unprepared.
    /// All retained snapshots are rechecked before and after authentication.
    /// No key is created/chmodded, no material is decrypted, and no authority is
    /// issued. The caller still owns approval, binding, expiry, and one-use use.
    pub fn authenticate_existing_record<E>(
        &self,
        max_document_bytes: usize,
        max_key_bytes: usize,
        prepare: impl FnOnce(&[u8]) -> Result<Option<PreparedLegacyCredentialRecord>, E>,
    ) -> Result<LegacyCredentialAuthentication, LegacyCredentialAuthenticationError<E>> {
        use LegacyCredentialAuthentication::{Authenticated, Continue};
        match self.read_authenticated_record(max_document_bytes, max_key_bytes, prepare)? {
            Authenticated(record) => Ok(Authenticated(record.fields)),
            Continue(reason) => Ok(Continue(reason)),
        }
    }

    /// Borrow a selected record's authenticated plaintext for local preparation.
    ///
    /// `check_binding` checks the caller's captured consumer, provider, budget,
    /// resource, scope, and expiry before the stored token can be decrypted.
    /// `consume` performs synchronous parsing or local request preparation.
    /// The caller retains one-use admission and performs any eventual dispatch
    /// after releasing this Store lock. The key remains inside this method.
    pub fn with_existing_resolved_material<E, T>(
        &self,
        max_document_bytes: usize,
        max_key_bytes: usize,
        prepare: impl FnOnce(&[u8]) -> Result<Option<PreparedLegacyCredentialRecord>, E>,
        check_binding: impl FnOnce(&CanonValue) -> Result<(), E>,
        consume: impl FnOnce(&[u8]) -> Result<T, E>,
    ) -> Result<LegacyCredentialAuthentication<T>, LegacyCredentialAuthenticationError<E>> {
        use LegacyCredentialAuthentication::{Authenticated, Continue};
        use LegacyCredentialAuthenticationError::{Binding, Material};
        use LegacyCredentialCipherError::InvalidToken;

        let record =
            match self.read_authenticated_record(max_document_bytes, max_key_bytes, prepare)? {
                Authenticated(record) => record,
                Continue(reason) => return Ok(Continue(reason)),
            };
        let binding = check_binding(&record.fields);
        record.verify_current(self)?;
        binding.map_err(Binding)?;

        let CanonValue::Obj(fields) = &record.fields else {
            return Err(InvalidToken.into());
        };
        let Some(CanonValue::Str(token)) = fields.get("ciphertext") else {
            return Err(InvalidToken.into());
        };
        if !token.is_ascii() {
            return Err(InvalidToken.into());
        }
        let output = record.cipher.with_material(token.as_bytes(), |plaintext| {
            record.verify_current(self)?;
            consume(plaintext).map_err(Material)
        });
        record.verify_current(self)?;
        Ok(Authenticated(output??))
    }

    fn read_authenticated_record<E>(
        &self,
        max_document_bytes: usize,
        max_key_bytes: usize,
        prepare: impl FnOnce(&[u8]) -> Result<Option<PreparedLegacyCredentialRecord>, E>,
    ) -> Result<
        LegacyCredentialAuthentication<LockedCredentialRecord>,
        LegacyCredentialAuthenticationError<E>,
    > {
        use LegacyCredentialAuthentication::{Authenticated, Continue};
        use LegacyCredentialReadContinuation::{MissingKey, Unprepared, UnsupportedKeyEntry};

        let Some((document, document_snapshot)) =
            self.read_document_snapshot(max_document_bytes)?
        else {
            return Ok(Continue(Unprepared));
        };
        let prepared = prepare(&document);
        document_snapshot.verify_current(&self.material, DOCUMENT)?;
        self.verify_binding()?;
        let Some(prepared) = prepared.map_err(LegacyCredentialAuthenticationError::Preparation)?
        else {
            return Ok(Continue(Unprepared));
        };
        let key_entry = credential_entry(&self.material, KEY)?;
        let Some(key_entry) = key_entry else {
            document_snapshot.verify_current(&self.material, DOCUMENT)?;
            self.verify_binding()?;
            return Ok(Continue(MissingKey));
        };
        if key_entry.st_mode & libc::S_IFMT != libc::S_IFREG || key_entry.st_nlink != 1 {
            document_snapshot.verify_current(&self.material, DOCUMENT)?;
            self.verify_binding()?;
            return Ok(Continue(UnsupportedKeyEntry));
        }
        let (key, key_snapshot) = read_existing_key(&self.material, &key_entry, max_key_bytes)?;
        document_snapshot.verify_current(&self.material, DOCUMENT)?;
        self.verify_binding()?;
        let verified = LegacyCredentialCipher::from_existing_key(trim_original_key(&key))
            .and_then(|cipher| Ok((prepared.authenticate(&cipher)?, cipher)));
        key_snapshot.verify_current(&self.material, KEY)?;
        document_snapshot.verify_current(&self.material, DOCUMENT)?;
        self.verify_binding()?;
        let (fields, cipher) = verified?;
        Ok(Authenticated(LockedCredentialRecord {
            fields,
            cipher,
            document: document_snapshot,
            key: key_snapshot,
        }))
    }

    fn read_document_snapshot(
        &self,
        max_bytes: usize,
    ) -> Result<Option<(Vec<u8>, OwnedFileSnapshot)>, StoreError> {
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
                Some((bytes, snapshot))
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

fn trim_original_key(bytes: &[u8]) -> &[u8] {
    // bytes.strip(), including vertical tab (not Rust's ASCII whitespace set).
    let whitespace = |byte: &u8| matches!(*byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = bytes
        .iter()
        .position(|byte| !whitespace(byte))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !whitespace(byte))
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

fn read_existing_key(
    directory: &File,
    entry: &libc::stat,
    max_bytes: usize,
) -> Result<(Zeroizing<Vec<u8>>, OwnedFileSnapshot), StoreError> {
    read_private_existing_owned_entry_at(directory, KEY, entry, max_bytes)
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

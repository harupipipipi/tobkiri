//! Linux key custody selection. Existing ciphertext is never given a new key.
use super::{MAGIC, key_array};
use crate::{DataRoot, StoreError};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use tobkiri_canon::ids::ProfileId;
use zeroize::Zeroizing;

const BACKEND_FILE: &str = "vault.key-backend";
const KEY_FILE: &str = "vault.key";
const VAULT_FILE: &str = "secrets.vault";

type Key = Zeroizing<[u8; 32]>;

pub(super) trait Keychain {
    /// Inspect only: `None` means the keychain explicitly reported no entry.
    fn read(&self) -> Result<Option<Key>, StoreError>;
    fn store(&self, key: &[u8; 32]) -> Result<(), StoreError>;
}

#[cfg(target_os = "linux")]
pub(super) struct OsKeychain<'a>(pub(super) &'a ProfileId);
#[cfg(target_os = "linux")]
impl Keychain for OsKeychain<'_> {
    fn read(&self) -> Result<Option<Key>, StoreError> {
        let entry = keyring::Entry::new("Tobkiri", self.0.as_str())
            .map_err(|_| StoreError::Unavailable("OS keychain unavailable".into()))?;
        match entry.get_secret() {
            Ok(bytes) => key_array(Zeroizing::new(bytes)).map(|key| Some(Zeroizing::new(key))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(keyring::Error::Ambiguous(_)) => Err(ambiguous_backend()),
            Err(_) => Err(StoreError::Unavailable(
                "OS keychain locked or unavailable; retry after restoring access".into(),
            )),
        }
    }
    fn store(&self, key: &[u8; 32]) -> Result<(), StoreError> {
        let entry = keyring::Entry::new("Tobkiri", self.0.as_str())
            .map_err(|_| StoreError::Unavailable("OS keychain unavailable".into()))?;
        entry.set_secret(key).map_err(|_| {
            StoreError::Unavailable(
                "OS keychain key storage failed; backend remains pinned to keychain".into(),
            )
        })
    }
}

#[derive(Clone, Copy)]
enum Backend {
    Keychain,
    Local,
}
impl Backend {
    fn wire(self) -> &'static [u8] {
        match self {
            Self::Keychain => b"tobkiri.vault-key/1:keychain\n",
            Self::Local => b"tobkiri.vault-key/1:local\n",
        }
    }
    fn parse(bytes: &[u8]) -> Result<Self, StoreError> {
        match bytes {
            b"tobkiri.vault-key/1:keychain\n" => Ok(Self::Keychain),
            b"tobkiri.vault-key/1:local\n" => Ok(Self::Local),
            _ => Err(StoreError::Invalid(
                "invalid vault key backend record".into(),
            )),
        }
    }
}

/// The same Profile inode lock also orders Vault writes and first-open callers.
/// Selection is durable before creating a key, so uncertain creation retries can
/// only inspect or initialize that backend, never fall through to another one.
pub(super) fn key(
    root: &DataRoot,
    profile: &ProfileId,
    keychain: &impl Keychain,
) -> Result<[u8; 32], StoreError> {
    let lock = root.profile_lock(profile, ".vault-key.lock")?;
    let directory = &lock.directory;
    if let Some(bytes) = optional_file(directory, BACKEND_FILE, 64)? {
        let backend = Backend::parse(&bytes)?;
        let existing = match backend {
            Backend::Keychain => keychain.read()?,
            Backend::Local => local_key(directory)?,
        };
        return selected_key(directory, backend, existing, keychain);
    }

    // Discover old installations without a get-or-create operation. In
    // particular, NoEntry does not permit replacing an encrypted Vault's key.
    let vault = optional_file(directory, VAULT_FILE, 4 * 1024 * 1024 + 48)?;
    let local = local_key(directory)?;
    let os = match keychain.read() {
        Err(error) if !matches!(&error, StoreError::Unavailable(_)) => return Err(error),
        result => result,
    };
    let (backend, existing) = if let Some(vault) = &vault {
        if vault.len() < 48 || &vault[..8] != MAGIC {
            return Err(StoreError::Invalid("invalid vault file".into()));
        }
        let os_matches = os
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .is_some_and(|key| authenticates(vault, profile, key));
        let local_matches = local
            .as_ref()
            .is_some_and(|key| authenticates(vault, profile, key));
        let backend = match (os_matches, local_matches) {
            (true, false) => Backend::Keychain,
            (false, true) => Backend::Local,
            (true, true) => return Err(ambiguous_backend()),
            (false, false) => {
                return Err(os.err().unwrap_or_else(|| {
                    StoreError::Unavailable(
                        "existing vault key could not be identified; restore its original key backend"
                            .into(),
                    )
                }));
            }
        };
        let existing = match backend {
            Backend::Keychain => os?,
            Backend::Local => local,
        };
        (backend, existing)
    } else {
        match (os, local) {
            (Ok(Some(_)), Some(_)) => return Err(ambiguous_backend()),
            (Ok(key), None) => (Backend::Keychain, key),
            (Ok(None), Some(key)) | (Err(StoreError::Unavailable(_)), Some(key)) => {
                (Backend::Local, Some(key))
            }
            (Err(StoreError::Unavailable(_)), None) => (Backend::Local, None),
            (Err(error), _) => return Err(error),
        }
    };
    directory.write_atomic(BACKEND_FILE, backend.wire())?;
    selected_key(directory, backend, existing, keychain)
}

fn selected_key(
    directory: &DataRoot,
    backend: Backend,
    existing: Option<Key>,
    keychain: &impl Keychain,
) -> Result<[u8; 32], StoreError> {
    if let Some(key) = existing {
        return Ok(*key);
    }
    if directory.file_len(VAULT_FILE)?.is_some() {
        return Err(StoreError::Unavailable(
            "selected vault key is missing; restore the original key without changing backend"
                .into(),
        ));
    }
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(key.as_mut()).map_err(|e| StoreError::Unavailable(e.to_string()))?;
    match backend {
        Backend::Keychain => keychain.store(&key)?,
        Backend::Local => directory.write_atomic(KEY_FILE, key.as_ref())?,
    }
    Ok(*key)
}

fn optional_file(
    directory: &DataRoot,
    name: &str,
    maximum: usize,
) -> Result<Option<Vec<u8>>, StoreError> {
    match directory.read(name, maximum) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn local_key(directory: &DataRoot) -> Result<Option<Key>, StoreError> {
    optional_file(directory, KEY_FILE, 32)?
        .map(|bytes| key_array(Zeroizing::new(bytes)).map(Zeroizing::new))
        .transpose()
}
fn ambiguous_backend() -> StoreError {
    StoreError::Conflict(
        "vault key backend is ambiguous; preserve both key stores and restore the original backend"
            .into(),
    )
}
fn authenticates(bytes: &[u8], profile: &ProfileId, key: &[u8; 32]) -> bool {
    let cipher = XChaCha20Poly1305::new(key.into());
    let aad = format!("tobkiri.vault/1:{profile}");
    cipher
        .decrypt(
            XNonce::from_slice(&bytes[8..32]),
            Payload {
                msg: &bytes[32..],
                aad: aad.as_bytes(),
            },
        )
        .map(Zeroizing::new)
        .is_ok()
}

#[cfg(test)]
#[path = "vault_key_backend_tests.rs"]
mod tests;

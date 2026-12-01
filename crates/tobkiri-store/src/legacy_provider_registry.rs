//! Native access to original Python Profile stores.

use crate::{DataRoot, StoreError};
use std::path::Path;
use tobkiri_canon::ids::ProfileId;

/// A validated single directory name supplied by the original native adapter.
///
/// This deliberately contains no path separators or traversal components. The
/// Store remains responsible for the fixed per-registry files and lock rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyRegistryDirectory(String);

impl LegacyRegistryDirectory {
    /// Parse one normal filesystem component for an original Registry owner.
    pub fn parse(component: &str) -> Result<Self, StoreError> {
        let mut parts = Path::new(component).components();
        if component.is_empty()
            || component.len() > 255
            || component.contains('/')
            || component.contains('\\')
            || component.contains(':')
            || component.as_bytes().contains(&0)
            || !matches!(parts.next(), Some(std::path::Component::Normal(_)))
            || parts.next().is_some()
        {
            return Err(StoreError::Invalid(
                "legacy Registry directory must be one path component".into(),
            ));
        }
        Ok(Self(component.to_owned()))
    }

    /// Borrow the validated directory component for native identity checks.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Outcomes of attempting a legacy Registry publication.
#[derive(Debug, thiserror::Error)]
pub enum LegacyRegistryPublishError<E> {
    /// The Registry was not replaced by this attempt.
    #[error("Registry publication failed before replacement")]
    BeforePublish(#[source] StoreError),
    /// The caller's final authority check rejected publication.
    #[error("Registry publication authority changed")]
    Guard(E),
    /// The original Conversation Store replacement call reported an error.
    /// This outcome does not establish whether the file was replaced.
    #[error("original Conversation Store replacement reported an error")]
    ReportedConversationReplacement(#[source] StoreError),
    /// The original Provider Registry replacement call reported an error,
    /// which leaves the resulting file contents undetermined.
    #[error("original Provider Registry replacement reported an error")]
    ReportedProviderReplacement(#[source] StoreError),
    /// Replacement may have happened. Only this transaction can check it.
    #[error("Registry publication outcome is uncertain")]
    Uncertain(#[source] StoreError),
}

/// A native-only lock on one Profile's original JSON store.
/// The transaction is tied to the original physical lock and store directory.
pub struct LegacyRegistryTransaction {
    #[cfg(unix)]
    inner: unix::Transaction,
}

impl std::fmt::Debug for LegacyRegistryTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyRegistryTransaction")
            .finish_non_exhaustive()
    }
}

impl DataRoot {
    /// Open the original Host's Registry root. On macOS the system /var and
    /// /tmp links are recognized after checking their ownership and target.
    pub fn open_legacy_registry(path: &Path) -> Result<Self, StoreError> {
        #[cfg(target_os = "macos")]
        let physical = macos_platform_root(path);
        #[cfg(target_os = "macos")]
        let path = physical.as_ref();
        Self::open_existing(path)
    }

    /// Read one bounded observation of the original Profile Registry.
    /// Stable absence returns `None`. This never creates a directory or
    /// acquires the publication lock.
    pub fn read_legacy_provider_registry(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            unix::read_legacy_store(self, profile, max_bytes, &unix::provider(directory).data)
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory, max_bytes);
            Err(unavailable("Provider Registry"))
        }
    }

    /// Read one bounded observation of the Profile's original Model Registry.
    /// Stable absence returns `None`. This never creates a directory or lock.
    pub fn read_legacy_model_registry(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            unix::read_legacy_store(self, profile, max_bytes, &unix::model(directory).data)
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory, max_bytes);
            Err(unavailable("Model Registry"))
        }
    }

    /// Read the original conversation owner document for this Profile.
    /// Stable absence returns `None`. The read does not create state or lock the store.
    pub fn read_legacy_conversation_store(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            unix::read_legacy_store(
                self,
                profile,
                max_bytes,
                &unix::conversations(directory).data,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory, max_bytes);
            Err(unavailable("Conversation Store"))
        }
    }

    /// Read bounded original JobActionBroker `dispatch-ledger.json` bytes.
    /// Stable absence returns `None`. The trusted native caller supplies the
    /// owner directory; this read never creates state or acquires its lock.
    pub fn read_legacy_job_dispatch_ledger(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            unix::read_legacy_store(
                self,
                profile,
                max_bytes,
                &unix::job_dispatch(directory).data,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory, max_bytes);
            Err(unavailable("Job Dispatch Ledger"))
        }
    }

    /// Acquire the original Python Provider Registry lock without waiting or
    /// breaking stale locks.
    /// An existing owned regular lock file returns `Io(AlreadyExists)`.
    pub fn lock_legacy_provider_registry(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
    ) -> Result<LegacyRegistryTransaction, StoreError> {
        #[cfg(unix)]
        {
            Ok(LegacyRegistryTransaction {
                inner: unix::Transaction::lock(self, profile, unix::provider(directory))?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory);
            Err(unavailable("Provider Registry"))
        }
    }

    /// Acquire the original Python Model Registry lock without waiting or
    /// breaking stale locks.
    /// An existing owned regular lock file returns `Io(AlreadyExists)`.
    pub fn lock_legacy_model_registry(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
    ) -> Result<LegacyRegistryTransaction, StoreError> {
        #[cfg(unix)]
        {
            Ok(LegacyRegistryTransaction {
                inner: unix::Transaction::lock(self, profile, unix::model(directory))?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory);
            Err(unavailable("Model Registry"))
        }
    }

    /// Acquire the original Python Conversation Store lock without waiting.
    /// The store and its Profile directory must exist. A held or unverifiable
    /// lock returns `Io(AlreadyExists)`.
    pub fn lock_legacy_conversation_store(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
    ) -> Result<LegacyRegistryTransaction, StoreError> {
        #[cfg(unix)]
        {
            Ok(LegacyRegistryTransaction {
                inner: unix::Transaction::lock(self, profile, unix::conversations(directory))?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory);
            Err(unavailable("Conversation Store"))
        }
    }

    /// Acquire JobActionBroker's Python-compatible `locks/dispatch.lock`.
    /// The ledger and Profile directory must already exist. This never waits,
    /// recovers, or breaks a held lock. Publication rechecks the original file
    /// and final caller guard before replacing it in a private directory.
    pub fn lock_legacy_job_dispatch_ledger(
        &self,
        profile: &ProfileId,
        directory: &LegacyRegistryDirectory,
    ) -> Result<LegacyRegistryTransaction, StoreError> {
        #[cfg(unix)]
        {
            Ok(LegacyRegistryTransaction {
                inner: unix::Transaction::lock(self, profile, unix::job_dispatch(directory))?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (profile, directory);
            Err(unavailable("Job Dispatch Ledger"))
        }
    }
}

// Keep the original Host's platform aliases without resolving other symlinks.
#[cfg(target_os = "macos")]
fn macos_platform_root(root: &Path) -> std::borrow::Cow<'_, Path> {
    use std::{borrow::Cow, fs, os::unix::fs::MetadataExt};

    for (alias, physical, relative) in [
        ("/var", "/private/var", "private/var"),
        ("/tmp", "/private/tmp", "private/tmp"),
    ] {
        if let Ok(suffix) = root.strip_prefix(alias)
            && fs::symlink_metadata(alias)
                .is_ok_and(|metadata| metadata.is_symlink() && metadata.uid() == 0)
            && fs::read_link(alias)
                .is_ok_and(|link| link == Path::new(physical) || link == Path::new(relative))
        {
            return Cow::Owned(Path::new(physical).join(suffix));
        }
    }
    Cow::Borrowed(root)
}

impl LegacyRegistryTransaction {
    /// Return bounded owned bytes from the original Registry, or absence.
    pub fn read(&self, max_bytes: usize) -> Result<Option<Vec<u8>>, StoreError> {
        #[cfg(unix)]
        {
            self.inner.read(max_bytes)
        }
        #[cfg(not(unix))]
        {
            let _ = max_bytes;
            Err(unavailable("Registry"))
        }
    }

    /// Stage and replace the original Registry if its raw content still matches
    /// `prior`. Run `guard` after staging, at the final publication boundary.
    pub fn publish<E>(
        &self,
        prior: Option<&[u8]>,
        next: &[u8],
        max_bytes: usize,
        guard: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), LegacyRegistryPublishError<E>> {
        #[cfg(unix)]
        {
            self.inner.publish(
                prior,
                next,
                max_bytes,
                guard,
                unix::PublicationAcknowledgement::SyncedDirectory(std::fs::File::sync_all),
                unix::replace_store_entry,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (prior, next, max_bytes, guard);
            Err(LegacyRegistryPublishError::BeforePublish(unavailable(
                "Registry",
            )))
        }
    }

    /// Replace the original Conversation Store and preserve the result of its
    /// final replacement call, including an error after a possible write.
    pub fn publish_original_conversation_update<E>(
        &self,
        prior: Option<&[u8]>,
        next: &[u8],
        max_bytes: usize,
        guard: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), LegacyRegistryPublishError<E>> {
        #[cfg(unix)]
        {
            self.inner.publish(
                prior,
                next,
                max_bytes,
                guard,
                unix::PublicationAcknowledgement::OriginalConversationRename,
                unix::replace_store_entry,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (prior, next, max_bytes, guard);
            Err(LegacyRegistryPublishError::BeforePublish(unavailable(
                "Conversation Store",
            )))
        }
    }

    /// Replace the existing policy document under the original Provider
    /// Registry lock. Report the replacement call's actual outcome.
    pub fn publish_original_provider_model_access<E>(
        &self,
        prior: &[u8],
        next: &[u8],
        max_bytes: usize,
        guard: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), LegacyRegistryPublishError<E>> {
        #[cfg(unix)]
        {
            self.inner.publish(
                Some(prior),
                next,
                max_bytes,
                guard,
                unix::PublicationAcknowledgement::OriginalProviderRename,
                unix::replace_store_entry,
            )
        }
        #[cfg(not(unix))]
        {
            let _ = (prior, next, max_bytes, guard);
            Err(LegacyRegistryPublishError::BeforePublish(unavailable(
                "Provider Registry",
            )))
        }
    }

    /// Confirm an uncertain publication only if the currently named file is
    /// this attempt's staged inode and contains the exact intended bytes.
    pub fn confirm_exact(&self, next: &[u8], max_bytes: usize) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            self.inner.confirm_exact(next, max_bytes)
        }
        #[cfg(not(unix))]
        {
            let _ = (next, max_bytes);
            Err(unavailable("Registry"))
        }
    }
}

#[cfg(not(unix))]
fn unavailable(registry: &str) -> StoreError {
    StoreError::Unavailable(format!("nofollow legacy {registry} storage unavailable"))
}

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::secure::{
        OwnedEntry, OwnedFileSnapshot, file_identity, has_owned_link, is_owned_regular, open_dir,
        read_existing_owned_at_with_allocation_error, stat_entry, temporary_name,
    };
    use std::{
        cell::RefCell,
        ffi::{CStr, CString},
        fs::{File, Permissions},
        io::{Error, ErrorKind, Write},
        os::{
            fd::AsRawFd,
            unix::fs::{MetadataExt, PermissionsExt},
        },
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };
    use tobkiri_canon::Digest;

    pub(super) struct StoreLayout {
        pack_directory: String,
        store: &'static CStr,
        label: &'static str,
    }

    pub(super) struct RegistryLayout {
        pub(super) data: StoreLayout,
        lock: &'static CStr,
        private_write_directory: bool,
        requires_existing_store: bool,
        recoverable_lock: bool,
    }

    fn store_layout(
        directory: &LegacyRegistryDirectory,
        store: &'static CStr,
        label: &'static str,
    ) -> StoreLayout {
        StoreLayout {
            pack_directory: directory.as_str().to_owned(),
            store,
            label,
        }
    }

    pub(super) fn provider(directory: &LegacyRegistryDirectory) -> RegistryLayout {
        RegistryLayout {
            data: store_layout(directory, PROVIDER_STORE, "Provider Registry"),
            lock: c"provider-registry.lock",
            private_write_directory: false,
            requires_existing_store: false,
            recoverable_lock: false,
        }
    }

    pub(super) fn model(directory: &LegacyRegistryDirectory) -> RegistryLayout {
        RegistryLayout {
            data: store_layout(directory, c"model_registry.store.json", "Model Registry"),
            lock: c"model-registry.lock",
            private_write_directory: true,
            requires_existing_store: false,
            recoverable_lock: false,
        }
    }

    pub(super) fn conversations(directory: &LegacyRegistryDirectory) -> RegistryLayout {
        RegistryLayout {
            data: store_layout(directory, CONVERSATION_STORE, "Conversation Store"),
            lock: c"conversations.lock",
            private_write_directory: true,
            requires_existing_store: true,
            recoverable_lock: cfg!(any(target_os = "macos", target_os = "linux")),
        }
    }

    pub(super) fn job_dispatch(directory: &LegacyRegistryDirectory) -> RegistryLayout {
        RegistryLayout {
            data: store_layout(directory, c"dispatch-ledger.json", "Job Dispatch Ledger"),
            lock: c"dispatch.lock",
            private_write_directory: true,
            requires_existing_store: true,
            recoverable_lock: false,
        }
    }

    const PROVIDER_STORE: &CStr = c"provider_registry.store.json";
    const CONVERSATION_STORE: &CStr = c"conversations.json";
    const CONVERSATION_LEASE: &str = "directory-flock-v1";

    pub(super) enum PublicationAcknowledgement {
        SyncedDirectory(fn(&File) -> std::io::Result<()>),
        OriginalConversationRename,
        OriginalProviderRename,
    }

    pub(super) fn replace_store_entry(
        directory: &File,
        staged: &CStr,
        store: &CStr,
    ) -> std::io::Result<()> {
        let fd = directory.as_raw_fd();
        let status = unsafe { libc::renameat(fd, staged.as_ptr(), fd, store.as_ptr()) };
        if status == 0 {
            Ok(())
        } else {
            Err(Error::last_os_error())
        }
    }

    // Keeping the staged descriptor open prevents inode reuse during confirmation.
    struct PendingPublication {
        file: OwnedFileSnapshot,
        digest: Digest,
    }

    enum Publication {
        Ready,
        Staging,
        Uncertain(Box<PendingPublication>),
        Published,
    }

    pub(super) struct Transaction {
        root: DataRoot,
        profile: ProfileId,
        layout: RegistryLayout,
        directory: Arc<File>,
        lock: OwnedEntry,
        lock_snapshot: OwnedFileSnapshot,
        publication: RefCell<Publication>,
    }

    impl Transaction {
        pub(super) fn lock(
            root: &DataRoot,
            profile: &ProfileId,
            layout: RegistryLayout,
        ) -> Result<Self, StoreError> {
            let directory = if layout.requires_existing_store {
                verify_read_root(root, &layout.data)?;
                let directory =
                    open_registry(root, profile, false, &layout.data).map_err(normalize_absence)?;
                let entry = stat_entry(&directory, layout.data.store).map_err(normalize_absence)?;
                if !is_owned_regular(&entry) {
                    return Err(StoreError::Denied(format!(
                        "unsafe {} entry",
                        layout.data.label
                    )));
                }
                directory
            } else {
                verify_root(root, &layout.data)?;
                open_registry(root, profile, true, &layout.data)?
            };
            let directory = Arc::new(directory);
            let lock_directory =
                Arc::new(owned_directory(&directory, "locks", true, &layout.data)?);
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if layout.recoverable_lock {
                // OwnedEntry holds this descriptor until after its record is removed.
                acquire_directory_lease(&lock_directory)?;
                verify_lock_directory(root, profile, &layout, &directory, &lock_directory)?;
                reap_conversation_lock(&lock_directory, &layout)?;
            }
            let pid = std::process::id();
            let acquired_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| {
                    StoreError::Unavailable(format!("{} lock clock invalid", layout.data.label))
                })?
                .as_secs_f64();
            let mut payload = serde_json::json!({
                "acquired_at": acquired_at,
                "owner": format!("tobkiri-launcher:pid:{pid}:{}", temporary_name()?),
                "pid": pid,
                "stale_after_seconds": null,
            });
            let name = if layout.recoverable_lock {
                payload["lease"] = CONVERSATION_LEASE.into();
                CString::new(temporary_name()?).expect("generated temporary name is NUL-free")
            } else {
                layout.lock.to_owned()
            };
            let payload = serde_json::to_vec(&payload).map_err(|_| {
                StoreError::Invalid(format!("{} lock payload invalid", layout.data.label))
            })?;
            let mut lock = OwnedEntry::create(lock_directory.clone(), name)
                .map_err(|error| classify_lock_creation(&lock_directory, &layout, error))?;
            lock.file.write_all(&payload)?;
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if layout.recoverable_lock {
                lock.file.sync_all()?;
                OwnedFileSnapshot::capture(lock.file.try_clone()?)?
                    .verify_current(&lock.directory, &lock.name)?;
                publish_conversation_lock(&mut lock, &layout)?;
            }
            let lock_snapshot = OwnedFileSnapshot::capture(lock.file.try_clone()?)?;
            let transaction = Self {
                root: root.clone(),
                profile: profile.clone(),
                layout,
                directory,
                lock,
                lock_snapshot,
                publication: RefCell::new(Publication::Ready),
            };
            transaction.verify_binding()?;
            Ok(transaction)
        }

        fn verify_binding(&self) -> Result<(), StoreError> {
            let layout = &self.layout;
            let locks = verify_lock_directory(
                &self.root,
                &self.profile,
                layout,
                &self.directory,
                &self.lock.directory,
            )?;
            self.lock_snapshot.verify_current(&locks, layout.lock)
        }

        pub(super) fn read(&self, max_bytes: usize) -> Result<Option<Vec<u8>>, StoreError> {
            self.verify_binding()?;
            let snapshot = self.read_store(max_bytes)?;
            self.verify_binding()?;
            verify_store_entry(
                &self.directory,
                snapshot.as_ref().map(|(_, file)| file),
                &self.layout.data,
            )?;
            Ok(snapshot.map(|(bytes, _)| bytes))
        }

        pub(super) fn publish<E>(
            &self,
            prior: Option<&[u8]>,
            next: &[u8],
            max_bytes: usize,
            guard: impl FnOnce() -> Result<(), E>,
            acknowledgement: PublicationAcknowledgement,
            replace: impl FnOnce(&File, &CStr, &CStr) -> std::io::Result<()>,
        ) -> Result<(), LegacyRegistryPublishError<E>> {
            use LegacyRegistryPublishError::{
                BeforePublish, Guard, ReportedConversationReplacement, ReportedProviderReplacement,
                Uncertain,
            };
            let layout = &self.layout;
            let original_provider = matches!(
                acknowledgement,
                PublicationAcknowledgement::OriginalProviderRename
            );
            let required_store = match acknowledgement {
                PublicationAcknowledgement::OriginalConversationRename => Some((
                    CONVERSATION_STORE,
                    "original Conversation Store publication requires its own transaction",
                )),
                PublicationAcknowledgement::OriginalProviderRename => Some((
                    PROVIDER_STORE,
                    "original Provider Registry publication requires its own transaction",
                )),
                PublicationAcknowledgement::SyncedDirectory(_) => None,
            };
            if let Some((_, message)) =
                required_store.filter(|(store, _)| layout.data.store != *store)
            {
                return Err(BeforePublish(StoreError::Denied(message.into())));
            }
            if !matches!(*self.publication.borrow(), Publication::Ready) {
                return Err(BeforePublish(StoreError::Conflict(format!(
                    "{} transaction has already attempted publication",
                    layout.data.label
                ))));
            }
            if next.len() > max_bytes || prior.is_some_and(|bytes| bytes.len() > max_bytes) {
                return Err(BeforePublish(StoreError::Quota));
            }
            if (layout.requires_existing_store || original_provider) && prior.is_none() {
                return Err(BeforePublish(StoreError::NotFound));
            }
            self.verify_binding().map_err(BeforePublish)?;
            let name = CString::new(temporary_name().map_err(BeforePublish)?)
                .expect("generated temporary name is NUL-free");
            let mut staged =
                OwnedEntry::create(self.directory.clone(), name).map_err(BeforePublish)?;
            staged
                .file
                .write_all(next)
                .map_err(|error| BeforePublish(error.into()))?;
            if !original_provider {
                staged
                    .file
                    .sync_all()
                    .map_err(|error| BeforePublish(error.into()))?;
            }
            let pending = Box::new(PendingPublication {
                file: OwnedFileSnapshot::capture(
                    staged
                        .file
                        .try_clone()
                        .map_err(|error| BeforePublish(error.into()))?,
                )
                .map_err(BeforePublish)?,
                digest: Digest::hash(next),
            });

            let observed = self.read_store(max_bytes).map_err(BeforePublish)?;
            if observed.as_ref().map(|(bytes, _)| bytes.as_slice()) != prior {
                return Err(BeforePublish(StoreError::Conflict(format!(
                    "{} bytes changed",
                    layout.data.label
                ))));
            }
            let prior = observed.as_ref().map(|(_, file)| file);
            self.verify_binding().map_err(BeforePublish)?;
            *self.publication.borrow_mut() = Publication::Staging;
            guard().map_err(Guard)?;

            // The guard may cross a process boundary. Check only metadata
            // and pathname identity here, then replace within the pinned dir.
            self.verify_binding().map_err(BeforePublish)?;
            verify_store_entry(&self.directory, prior, &layout.data).map_err(BeforePublish)?;
            pending
                .file
                .verify_current(&self.directory, &staged.name)
                .map_err(BeforePublish)?;
            if layout.private_write_directory || original_provider {
                self.directory
                    .set_permissions(Permissions::from_mode(0o700))
                    .map_err(|error| BeforePublish(error.into()))?;
            }
            if let Err(error) = replace(&self.directory, &staged.name, layout.data.store) {
                let reported = match acknowledgement {
                    PublicationAcknowledgement::OriginalConversationRename => {
                        ReportedConversationReplacement(error.into())
                    }
                    PublicationAcknowledgement::OriginalProviderRename => {
                        ReportedProviderReplacement(error.into())
                    }
                    PublicationAcknowledgement::SyncedDirectory(_) => {
                        if !matches!(
                            error.raw_os_error(),
                            Some(libc::EIO | libc::EINTR | libc::ESTALE | libc::ETIMEDOUT)
                        ) {
                            return Err(BeforePublish(error.into()));
                        }
                        Uncertain(error.into())
                    }
                };
                *self.publication.borrow_mut() = Publication::Uncertain(pending);
                return Err(reported);
            }
            let verified = match acknowledgement {
                PublicationAcknowledgement::SyncedDirectory(sync_directory) => {
                    sync_directory(&self.directory).map_err(StoreError::from)
                }
                PublicationAcknowledgement::OriginalConversationRename
                | PublicationAcknowledgement::OriginalProviderRename => Ok(()),
            }
            .and_then(|()| self.verify_binding())
            .and_then(|()| {
                if has_owned_link(&self.directory, layout.data.store, &staged.file)? {
                    Ok(())
                } else {
                    Err(binding_changed(&layout.data))
                }
            });
            if let Err(error) = verified {
                *self.publication.borrow_mut() = Publication::Uncertain(pending);
                return Err(Uncertain(error));
            }
            *self.publication.borrow_mut() = Publication::Published;
            Ok(())
        }

        pub(super) fn confirm_exact(
            &self,
            next: &[u8],
            max_bytes: usize,
        ) -> Result<bool, StoreError> {
            let publication = self.publication.borrow();
            let Publication::Uncertain(pending) = &*publication else {
                return Ok(false);
            };
            if next.len() > max_bytes || Digest::hash(next) != pending.digest {
                return Ok(false);
            }

            self.verify_binding()?;
            let Some((bytes, snapshot)) = self.read_store(max_bytes)? else {
                return Ok(false);
            };
            self.verify_binding()?;
            snapshot.verify_current(&self.directory, self.layout.data.store)?;
            Ok(bytes == next && snapshot.identity() == pending.file.identity())
        }

        fn read_store(
            &self,
            max_bytes: usize,
        ) -> Result<Option<(Vec<u8>, OwnedFileSnapshot)>, StoreError> {
            read_store(&self.directory, max_bytes, &self.layout.data)
        }
    }

    pub(super) fn read_legacy_store(
        root: &DataRoot,
        profile: &ProfileId,
        max_bytes: usize,
        layout: &StoreLayout,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        verify_read_root(root, layout)?;
        // Keep every prefix descriptor alive so a removed directory's inode
        // cannot be reused while we verify the observed path or its absence.
        let observed = store_directory_prefix(root, profile, layout)?;
        let directory = observed
            .last()
            .filter(|_| observed.len() == STORE_DIRECTORY_COUNT + 1);
        let snapshot = match directory {
            Some(directory) => read_store(directory, max_bytes, layout),
            None => Ok(None),
        };
        let current = store_directory_prefix(root, profile, layout)?;
        verify_read_root(root, layout)?;
        if observed.len() != current.len() {
            return Err(binding_changed(layout));
        }
        for (before, after) in observed.iter().zip(current.iter()) {
            if file_identity(before)? != file_identity(after)? {
                return Err(binding_changed(layout));
            }
        }

        let snapshot = snapshot?;
        if let Some(directory) = directory {
            verify_store_entry(directory, snapshot.as_ref().map(|(_, file)| file), layout)?;
        }
        Ok(snapshot.map(|(bytes, _)| bytes))
    }

    fn read_store(
        directory: &File,
        max_bytes: usize,
        layout: &StoreLayout,
    ) -> Result<Option<(Vec<u8>, OwnedFileSnapshot)>, StoreError> {
        match read_existing_owned_at_with_allocation_error(
            directory,
            layout.store,
            max_bytes,
            || StoreError::Unavailable(format!("could not allocate {} read buffer", layout.label)),
        ) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(StoreError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn verify_store_entry(
        directory: &File,
        prior: Option<&OwnedFileSnapshot>,
        layout: &StoreLayout,
    ) -> Result<(), StoreError> {
        if let Some(prior) = prior {
            return prior.verify_current(directory, layout.store);
        }
        match stat_entry(directory, layout.store) {
            Err(StoreError::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(StoreError::Conflict(format!("{} appeared", layout.label))),
        }
    }

    fn binding_changed(layout: &StoreLayout) -> StoreError {
        StoreError::Conflict(format!("{} filesystem binding changed", layout.label))
    }

    fn normalize_absence(error: StoreError) -> StoreError {
        match error {
            StoreError::Io(error) if error.kind() == ErrorKind::NotFound => StoreError::NotFound,
            error => error,
        }
    }

    fn verify_lock_directory(
        root: &DataRoot,
        profile: &ProfileId,
        layout: &RegistryLayout,
        pinned_directory: &File,
        pinned_locks: &File,
    ) -> Result<File, StoreError> {
        verify_root(root, &layout.data)?;
        let directory = open_registry(root, profile, false, &layout.data)?;
        let locks = owned_directory(&directory, "locks", false, &layout.data)?;
        if file_identity(&directory)? != file_identity(pinned_directory)?
            || file_identity(&locks)? != file_identity(pinned_locks)?
        {
            return Err(binding_changed(&layout.data));
        }
        Ok(locks)
    }

    fn classify_lock_creation(
        directory: &File,
        layout: &RegistryLayout,
        error: StoreError,
    ) -> StoreError {
        if !matches!(&error, StoreError::Io(io) if io.kind() == ErrorKind::AlreadyExists) {
            return error;
        }
        match stat_entry(directory, layout.lock) {
            Ok(entry)
                if !is_owned_regular(&entry)
                    || (layout.recoverable_lock && entry.st_mode & 0o022 != 0) =>
            {
                unsafe_lock_entry(layout)
            }
            Ok(_) => error,
            // The cooperative holder may have just released it.
            Err(StoreError::Io(io)) if io.kind() == ErrorKind::NotFound => error,
            Err(error) => error,
        }
    }

    fn unsafe_lock_entry(layout: &RegistryLayout) -> StoreError {
        StoreError::Denied(format!("unsafe {} lock entry", layout.data.label))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn lock_busy() -> StoreError {
        Error::from_raw_os_error(libc::EEXIST).into()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn acquire_directory_lease(directory: &File) -> Result<(), StoreError> {
        let status = unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if status == 0 {
            return Ok(());
        }
        let error = Error::last_os_error();
        if error.kind() == ErrorKind::WouldBlock {
            return Err(lock_busy());
        }
        Err(error.into())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ConversationLockRecord {
        owner: String,
        pid: libc::pid_t,
        acquired_at: f64,
        #[serde(rename = "stale_after_seconds")]
        _stale_after_seconds: (),
        #[serde(default, deserialize_with = "present_lease")]
        lease: Option<String>,
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn present_lease<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        serde::Deserialize::deserialize(deserializer).map(Some)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn reap_conversation_lock(directory: &File, layout: &RegistryLayout) -> Result<(), StoreError> {
        const MAX_LOCK_BYTES: usize = 4096;
        let name = layout.lock;
        let entry = match stat_entry(directory, name) {
            Ok(entry) => entry,
            Err(StoreError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !is_owned_regular(&entry) || entry.st_mode & 0o022 != 0 {
            return Err(unsafe_lock_entry(layout));
        }
        let (bytes, snapshot) =
            match crate::secure::read_existing_owned_at(directory, name, MAX_LOCK_BYTES) {
                Ok(observed) => observed,
                Err(StoreError::NotFound | StoreError::Quota | StoreError::Conflict(_)) => {
                    return Err(lock_busy());
                }
                Err(error) => return Err(error),
            };
        // The derived Deserialize implementation also accepts positional arrays.
        if bytes
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            != Some(b'{')
        {
            return Err(lock_busy());
        }
        let record: ConversationLockRecord =
            serde_json::from_slice(&bytes).map_err(|_| lock_busy())?;
        if record.owner.is_empty()
            || record.pid <= 0
            || !record.acquired_at.is_finite()
            || record.acquired_at <= 0.0
        {
            return Err(lock_busy());
        }
        match record.lease.as_deref() {
            Some(CONVERSATION_LEASE) => {}
            None if legacy_lock_pid_has_exited(record.pid) => {}
            _ => return Err(lock_busy()),
        }
        // Authenticate the same owned snapshot immediately before unlinking it.
        if stat_entry(directory, name)?.st_mode & 0o022 != 0 {
            return Err(unsafe_lock_entry(layout));
        }
        snapshot.verify_current(directory, name)?;
        if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(Error::last_os_error().into());
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn legacy_lock_pid_has_exited(pid: libc::pid_t) -> bool {
        let status = unsafe { libc::kill(pid, 0) };
        status != 0 && Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn publish_conversation_lock(
        lock: &mut OwnedEntry,
        layout: &RegistryLayout,
    ) -> Result<(), StoreError> {
        let fd = lock.directory.as_raw_fd();
        #[cfg(target_os = "macos")]
        let status = unsafe {
            libc::renameatx_np(
                fd,
                lock.name.as_ptr(),
                fd,
                layout.lock.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        #[cfg(target_os = "linux")]
        let status = unsafe {
            libc::renameat2(
                fd,
                lock.name.as_ptr(),
                fd,
                layout.lock.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if status != 0 {
            return Err(classify_lock_creation(
                &lock.directory,
                layout,
                Error::last_os_error().into(),
            ));
        }
        lock.name = layout.lock.to_owned();
        Ok(())
    }

    fn verify_root(root: &DataRoot, layout: &StoreLayout) -> Result<(), StoreError> {
        let current = DataRoot::open_existing(root.path())?;
        if current.physical_identity_key()? != root.physical_identity_key()? {
            return Err(binding_changed(layout));
        }
        Ok(())
    }

    fn verify_read_root(root: &DataRoot, layout: &StoreLayout) -> Result<(), StoreError> {
        match verify_root(root, layout) {
            Err(StoreError::NotFound) => return Err(binding_changed(layout)),
            result => result?,
        }
        if root.directory_capability().metadata()?.uid() != unsafe { libc::geteuid() } {
            return Err(StoreError::Denied(format!("unsafe {} root", layout.label)));
        }
        Ok(())
    }

    const STORE_DIRECTORY_COUNT: usize = 3;

    fn store_directories<'a>(
        profile: &'a ProfileId,
        layout: &'a StoreLayout,
    ) -> impl Iterator<Item = &'a str> + use<'a> {
        ["packs", layout.pack_directory.as_str(), "profiles"]
            .into_iter()
            .chain([profile.as_str()])
    }

    fn store_directory_prefix(
        root: &DataRoot,
        profile: &ProfileId,
        layout: &StoreLayout,
    ) -> Result<Vec<File>, StoreError> {
        let base = root.directory_capability();
        let mut directories = Vec::with_capacity(STORE_DIRECTORY_COUNT + 1);
        for name in store_directories(profile, layout) {
            let parent = directories.last().unwrap_or(base.as_ref());
            match owned_directory(parent, name, false, layout) {
                Ok(directory) => directories.push(directory),
                Err(StoreError::Io(error)) if error.kind() == ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            }
        }
        Ok(directories)
    }

    fn open_registry(
        root: &DataRoot,
        profile: &ProfileId,
        create: bool,
        layout: &StoreLayout,
    ) -> Result<File, StoreError> {
        let base = root.directory_capability();
        let mut names = store_directories(profile, layout);
        let first = names
            .next()
            .expect("Registry path has a fixed root directory");
        let mut directory = owned_directory(&base, first, create, layout)?;
        for name in names {
            directory = owned_directory(&directory, name, create, layout)?;
        }
        Ok(directory)
    }

    fn owned_directory(
        parent: &File,
        name: &str,
        create: bool,
        layout: &StoreLayout,
    ) -> Result<File, StoreError> {
        let directory = open_dir(parent, name, create)?;
        let metadata = directory.metadata()?;
        // Historical Python-created intermediate directories can be 0755.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(StoreError::Denied(format!(
                "unsafe {} directory",
                layout.label
            )));
        }
        Ok(directory)
    }
}

#[cfg(all(test, unix))]
#[path = "legacy_provider_registry_tests.rs"]
mod tests;

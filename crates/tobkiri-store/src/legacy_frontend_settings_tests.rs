use super::*;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

const DIRECTORY: &str = "application/shared";
const OLD: &[u8] = br#"{"models":{"preferred_model":"old"},"_settings_revision":1}"#;
const NEW: &[u8] = br#"{"models":{"preferred_model":"new"},"_settings_revision":2,"_mutation_receipts":{"request-one":{"result":{"revision":1}}}}"#;

struct Fixture {
    _temporary: tempfile::TempDir,
    root: DataRoot,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = DataRoot::open_existing(temporary.path().canonicalize().unwrap()).unwrap();
        let directory = root.path().join(DIRECTORY);
        Self {
            _temporary: temporary,
            root,
            directory,
        }
    }

    fn entry(&self, name: &CStr) -> PathBuf {
        self.directory.join(name.to_str().unwrap())
    }

    fn lock(&self) -> FrontendSettingsTransaction {
        self.root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .unwrap()
    }

    fn seed(&self, name: &CStr, bytes: &[u8]) {
        fs::create_dir_all(&self.directory).unwrap();
        fs::write(self.entry(name), bytes).unwrap();
    }

    fn assert_no_staging_files(&self) {
        assert!(fs::read_dir(&self.directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-")
        }));
    }
}

fn fence() -> Result<(), ()> {
    Ok(())
}

#[test]
fn snapshot_reads_do_not_create_settings_or_restore_a_backup() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture
            .root
            .read_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap(),
        None
    );
    assert!(!fixture.directory.exists());
    fixture.seed(BACKUP, OLD);
    fixture.seed(PRIMARY, b"{");
    assert_eq!(
        fixture
            .root
            .read_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .as_deref(),
        Some(b"{".as_slice())
    );
    assert!(!fixture.entry(LOCK).exists());
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
}

#[test]
fn interoperates_with_the_persistent_flock_and_rotates_the_previous_document() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, OLD);
    fs::set_permissions(fixture.entry(PRIMARY), Permissions::from_mode(0o640)).unwrap();
    let lock_name = fixture.entry(LOCK);
    fs::write(&lock_name, b"").unwrap();
    // The Python owner opens the lock in append mode and takes flock.
    let external = fs::OpenOptions::new()
        .append(true)
        .open(&lock_name)
        .unwrap();
    let identity = file_identity(&external).unwrap();
    assert_eq!(
        unsafe { libc::flock(external.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    assert!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .is_none()
    );
    drop(external);

    let writer = fixture.lock();
    assert!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .is_none()
    );
    assert_eq!(writer.primary(), Some(OLD));
    writer.publish(NEW, fence).unwrap();
    assert_eq!(
        file_identity(&File::open(lock_name).unwrap()).unwrap(),
        identity
    );
    assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), NEW);
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
    assert_eq!(
        fs::metadata(fixture.entry(PRIMARY)).unwrap().mode() & 0o777,
        0o640
    );
    assert_eq!(fixture.lock().primary(), Some(NEW));
    fixture.assert_no_staging_files();
}

#[test]
fn checked_backup_recovery_can_continue_under_the_same_lock() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, b"{");
    fixture.seed(BACKUP, OLD);
    let mut writer = fixture.lock();
    assert_eq!(writer.observe_backup().unwrap(), Some(OLD));
    writer.restore_observed_backup(fence).unwrap();
    assert_eq!(writer.primary(), Some(OLD));
    assert!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
    writer.publish(NEW, fence).unwrap();
    assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), NEW);
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
}

#[test]
fn reencoded_recovery_requires_the_observed_backup_at_publication() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, b"{");
    fixture.seed(BACKUP, b"{\"revision\":1}");
    let mut writer = fixture.lock();
    assert_eq!(
        writer.observe_backup().unwrap(),
        Some(b"{\"revision\":1}".as_slice())
    );

    let outcome = writer.restore_reencoded_backup(b"{\n  \"revision\": 1\n}\n", || {
        fs::rename(
            fixture.entry(BACKUP),
            fixture.directory.join("retired-backup"),
        )
        .unwrap();
        fixture.seed(BACKUP, NEW);
        fence()
    });
    assert!(matches!(
        outcome,
        Err(FrontendSettingsCommitError::BeforePublish(_))
    ));
    assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), b"{");
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), NEW);
    fixture.assert_no_staging_files();
}

#[test]
fn an_authority_change_after_backup_refresh_does_not_replace_the_primary() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, OLD);
    let mut checks = 0;
    let outcome = fixture.lock().publish(NEW, || {
        checks += 1;
        if checks == 1 { Ok(()) } else { Err("retired") }
    });
    assert!(matches!(
        outcome,
        Err(FrontendSettingsCommitError::Guard("retired"))
    ));
    assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), OLD);
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
    fixture.assert_no_staging_files();
}

#[test]
fn failed_directory_sync_leaves_an_uncertain_replacement_with_its_receipt() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, OLD);
    let outcome = fixture
        .lock()
        .publish_with_sync(NEW, fence, |_| Err(io::Error::from_raw_os_error(libc::EIO)));
    assert!(matches!(
        outcome,
        Err(FrontendSettingsCommitError::Uncertain(_))
    ));
    assert_eq!(fixture.lock().primary(), Some(NEW));
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
    fixture.assert_no_staging_files();
}

#[test]
fn replaced_lock_or_directory_is_rejected_before_publication() {
    for change_lock in [true, false] {
        let fixture = Fixture::new();
        fixture.seed(PRIMARY, OLD);
        let outcome = fixture.lock().publish(NEW, || {
            if change_lock {
                fs::rename(fixture.entry(LOCK), fixture.directory.join("old-lock")).unwrap();
                fs::write(fixture.entry(LOCK), []).unwrap();
            } else {
                fs::rename(&fixture.directory, fixture.directory.with_extension("old")).unwrap();
                fs::create_dir(&fixture.directory).unwrap();
                fs::write(fixture.entry(PRIMARY), OLD).unwrap();
            }
            fence()
        });
        assert!(matches!(
            outcome,
            Err(FrontendSettingsCommitError::BeforePublish(_))
        ));
        assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), OLD);
        assert!(!fixture.entry(BACKUP).exists());
        fixture.assert_no_staging_files();
    }
}

#[test]
fn unsafe_entries_and_excessive_documents_are_rejected_without_repair() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, &vec![b' '; DOCUMENT_LIMIT + 1]);
    assert!(matches!(
        fixture
            .root
            .read_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Quota)
    ));
    assert!(matches!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Quota)
    ));
    fs::remove_file(fixture.entry(PRIMARY)).unwrap();
    fixture.seed(BACKUP, OLD);
    symlink(fixture.entry(BACKUP), fixture.entry(PRIMARY)).unwrap();
    assert!(matches!(
        fixture
            .root
            .read_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Denied(_))
    ));
    let lock = fixture.entry(LOCK);
    fs::remove_file(&lock).unwrap();
    fs::hard_link(fixture.entry(BACKUP), &lock).unwrap();
    assert!(matches!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Denied(_))
    ));
    assert_eq!(fs::read(fixture.entry(BACKUP)).unwrap(), OLD);
}

#[test]
fn a_detached_root_cannot_report_absence_or_create_a_lock() {
    let fixture = Fixture::new();
    let active = fixture.root.path().join("data-root");
    let detached = fixture.root.path().join("old-data-root");
    let root = DataRoot::open(&active).unwrap();
    fs::rename(&active, &detached).unwrap();
    fs::create_dir(&active).unwrap();
    assert!(matches!(
        root.read_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        root.try_lock_original_frontend_settings(Path::new(DIRECTORY)),
        Err(StoreError::Conflict(_))
    ));
    assert!(!active.join("application").exists());
    assert!(!detached.join("application").exists());
}

#[test]
fn contention_on_a_replaced_lock_is_not_reported_as_busy() {
    let fixture = Fixture::new();
    fixture.seed(LOCK, b"");
    let mut pending = fixture
        .root
        .open_original_frontend_settings_lock(Path::new(DIRECTORY))
        .unwrap();
    let external = File::open(fixture.entry(LOCK)).unwrap();
    assert_eq!(
        unsafe { libc::flock(external.as_raw_fd(), libc::LOCK_EX) },
        0
    );

    let outcome = pending.try_acquire_with(|file| {
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            -1
        );
        let error = io::Error::last_os_error();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        fs::rename(fixture.entry(LOCK), fixture.directory.join("previous-lock")).unwrap();
        fs::write(fixture.entry(LOCK), []).unwrap();
        Err(error)
    });

    assert!(matches!(outcome, Err(StoreError::Conflict(_))));
    assert!(!fixture.entry(PRIMARY).exists());
}

#[test]
fn pending_lock_keeps_its_descriptor_and_reads_the_primary_after_acquisition() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, OLD);
    let writer = fixture.lock();
    let mut pending = fixture
        .root
        .open_original_frontend_settings_lock(Path::new(DIRECTORY))
        .unwrap();
    let descriptor = pending.file.as_ref().unwrap().as_raw_fd();
    assert!(pending.try_acquire().unwrap().is_none());
    assert_eq!(pending.file.as_ref().unwrap().as_raw_fd(), descriptor);
    writer.publish(NEW, fence).unwrap();
    let acquired = pending.try_acquire().unwrap().unwrap();
    assert_eq!(acquired.primary(), Some(NEW));
    assert!(pending.file.is_none());
    assert!(matches!(
        pending.try_acquire(),
        Err(StoreError::Conflict(_))
    ));
    assert!(
        fixture
            .root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .is_none()
    );
    drop(acquired);
    assert_eq!(fixture.lock().primary(), Some(NEW));
}

#[test]
fn pending_lock_rejects_a_replaced_lock_between_attempts() {
    let fixture = Fixture::new();
    fixture.seed(PRIMARY, OLD);
    let writer = fixture.lock();
    let mut pending = fixture
        .root
        .open_original_frontend_settings_lock(Path::new(DIRECTORY))
        .unwrap();
    assert!(pending.try_acquire().unwrap().is_none());
    fs::rename(fixture.entry(LOCK), fixture.directory.join("previous-lock")).unwrap();
    fixture.seed(LOCK, b"");
    assert!(matches!(
        pending.try_acquire(),
        Err(StoreError::Conflict(_))
    ));
    drop(writer);
    fs::rename(fixture.directory.join("previous-lock"), fixture.entry(LOCK)).unwrap();
    assert!(matches!(
        pending.try_acquire(),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), OLD);
    assert!(!fixture.entry(BACKUP).exists());
}

#[test]
fn pending_lock_rejects_a_replaced_directory_or_root_between_attempts() {
    for replace_root in [false, true] {
        let fixture = Fixture::new();
        let active = fixture.root.path().join("active");
        let root = DataRoot::open(&active).unwrap();
        let writer = root
            .try_lock_original_frontend_settings(Path::new(DIRECTORY))
            .unwrap()
            .unwrap();
        let mut pending = root
            .open_original_frontend_settings_lock(Path::new(DIRECTORY))
            .unwrap();
        assert!(pending.try_acquire().unwrap().is_none());
        let replaced = if replace_root {
            active.clone()
        } else {
            active.join(DIRECTORY)
        };
        fs::rename(&replaced, replaced.with_extension("retired")).unwrap();
        fs::create_dir(&replaced).unwrap();
        assert!(matches!(
            pending.try_acquire(),
            Err(StoreError::Conflict(_))
        ));
        drop(writer);
        assert!(!replaced.join("frontend_settings.json").exists());
    }
}

#[test]
fn pending_lock_checks_binding_after_contended_and_successful_attempts() {
    for contended in [false, true] {
        let fixture = Fixture::new();
        fixture.seed(PRIMARY, OLD);
        let mut pending = fixture
            .root
            .open_original_frontend_settings_lock(Path::new(DIRECTORY))
            .unwrap();
        let outcome = pending.try_acquire_with(|file| {
            if !contended {
                acquire_lock(file)?;
            }
            fs::rename(fixture.entry(LOCK), fixture.directory.join("previous-lock")).unwrap();
            fixture.seed(LOCK, b"");
            if contended {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                Ok(())
            }
        });
        assert!(matches!(outcome, Err(StoreError::Conflict(_))));
        assert!(pending.file.is_none());
        assert_eq!(fs::read(fixture.entry(PRIMARY)).unwrap(), OLD);
        assert!(!fixture.entry(BACKUP).exists());
    }
}

use super::*;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const LOCK: &str = "locks/credential-broker.lock";

struct Fixture {
    _scratch: tempfile::TempDir,
    root: DataRoot,
    material: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let local = fs::canonicalize(std::env::temp_dir()).unwrap();
        let scratch = tempfile::tempdir_in(local).unwrap();
        let user_data = scratch.path().join("user_data");
        let root = DataRoot::open(&user_data).unwrap();
        let material = user_data.join("credentials/material-store");
        fs::create_dir_all(material.join("locks")).unwrap();
        fs::set_permissions(&material, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _scratch: scratch,
            root,
            material,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.material.join(relative)
    }
}

fn write_private(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn requires_the_record_it_wrote_before_binding_a_new_lock() {
    let fixture = Fixture::new();
    let (_, directory) = verified_directories(&fixture.root).unwrap();
    let payload = br#"{"owner":"pid:321"}"#;
    let foreign = br#"{"owner":"pid:123"}"#;
    let path = fixture.path(LOCK);
    let mut lock = OwnedEntry::create(Arc::new(directory), LOCK_FILE.to_owned()).unwrap();
    lock.file.write_all(payload).unwrap();
    write_private(&path, foreign);
    assert!(matches!(
        snapshot_lock(&mut lock, payload),
        Err(StoreError::Conflict(_))
    ));
    drop(lock);
    assert_eq!(fs::read(&path).unwrap(), foreign);
}

#[test]
fn holds_the_original_lock_and_only_removes_its_own_record() {
    let fixture = Fixture::new();
    let path = fixture.path(LOCK);
    let original = br#"{"acquired_at":1.0,"owner":"pid:123","pid":123,"stale_after_seconds":null}"#;
    write_private(&path, original);
    assert!(matches!(
        fixture.root.try_lock_legacy_credential_read(),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_file(&path).unwrap();

    let native = fixture.root.try_lock_legacy_credential_read().unwrap();
    let record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pid = std::process::id();
    assert_eq!(record["owner"], format!("pid:{pid}"));
    assert_eq!(record["pid"], pid);
    assert!(record["acquired_at"].as_f64().unwrap() > 0.0);
    assert!(record["stale_after_seconds"].is_null());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(matches!(
        fixture.root.try_lock_legacy_credential_read(),
        Err(StoreError::Conflict(_))
    ));

    let displaced = fixture.path("locks/displaced");
    fs::rename(&path, &displaced).unwrap();
    write_private(&path, original);
    assert!(matches!(
        native.read_document(1_024),
        Err(StoreError::Conflict(_))
    ));
    drop(native);
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_file(&path).unwrap();

    let native = fixture.root.try_lock_legacy_credential_read().unwrap();
    write_private(&path, original);
    assert!(matches!(
        native.read_document(1_024),
        Err(StoreError::Conflict(_))
    ));
    drop(native);
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_file(&path).unwrap();

    drop(fixture.root.try_lock_legacy_credential_read().unwrap());
    assert!(!path.exists());
}

#[test]
fn observes_the_original_document_without_creating_or_reading_a_key() {
    let fixture = Fixture::new();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    assert_eq!(read.read_document(1_024).unwrap(), None);
    assert!(!key.exists() && !document.exists());

    fs::create_dir(&document).unwrap();
    assert_eq!(read.read_document(1_024).unwrap(), None);
    fs::remove_dir(&document).unwrap();

    // The original document decoder, rather than this file read, owns malformed JSON.
    let bytes = b"malformed fixture";
    write_private(&document, bytes);
    assert!(matches!(read.read_document(2), Err(StoreError::Quota)));
    assert_eq!(
        read.read_document(1_024).unwrap().as_deref(),
        Some(bytes.as_slice())
    );
    fs::set_permissions(&document, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(matches!(
        read.read_document(1_024),
        Err(StoreError::Denied(_))
    ));
    assert_eq!(fs::read(&document).unwrap(), bytes);
    assert!(!key.exists());
}

#[test]
fn does_not_prepare_or_follow_untrusted_credential_entries() {
    let fixture = Fixture::new();
    let locks = fixture.path("locks");
    fs::remove_dir(&locks).unwrap();
    assert!(matches!(
        fixture.root.try_lock_legacy_credential_read(),
        Err(StoreError::NotFound)
    ));
    assert!(!locks.exists());
    fs::create_dir(&locks).unwrap();

    for relative in [
        "credentials.store.json",
        ".credential-store.key",
        "migration_backups",
    ] {
        let path = fixture.path(relative);
        symlink(fixture.path("unknown"), &path).unwrap();
        assert!(matches!(
            fixture.root.try_lock_legacy_credential_read(),
            Err(StoreError::Denied(_))
        ));
        assert!(path.is_symlink());
        assert!(!fixture.path(LOCK).exists());
        fs::remove_file(path).unwrap();
    }

    fs::set_permissions(fixture.root.path(), fs::Permissions::from_mode(0o720)).unwrap();
    assert!(matches!(
        fixture.root.try_lock_legacy_credential_read(),
        Err(StoreError::Denied(_))
    ));
    assert!(!fixture.path(LOCK).exists());
}

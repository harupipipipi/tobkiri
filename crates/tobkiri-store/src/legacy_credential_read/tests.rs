use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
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

struct AuthenticationFixture {
    document: Vec<u8>,
    key: Vec<u8>,
    unsigned: Vec<u8>,
}

fn authentication_fixture() -> AuthenticationFixture {
    // Frozen, synthetic evidence generated by the original Python owner.
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/legacy-credential-cipher.python.v1.json"
    ))
    .unwrap();
    let record = &fixture["record_mac"];
    let decode = |field: &str| STANDARD.decode(record[field].as_str().unwrap()).unwrap();
    let mut document = br#"{"version":"tobkiri.host-credential-material.store.v1","credentials":{"credential:synthetic": "#.to_vec();
    document.extend(decode("stored_b64"));
    document.extend(b"}}");
    AuthenticationFixture {
        document,
        key: decode("key_input_b64"),
        unsigned: decode("unsigned_b64"),
    }
}

// A deliberately narrow trusted selector for this synthetic fixture, not a
// second implementation of the original Python document/selection semantics.
fn prepare_synthetic_record(
    document: &[u8],
) -> Result<Option<PreparedLegacyCredentialRecord>, LegacyCredentialCipherError> {
    let CanonValue::Obj(mut document) =
        tobkiri_canon::parse(document, tobkiri_canon::Variant::LegacyFloat)
            .map_err(|_| LegacyCredentialCipherError::InvalidRecord)?
    else {
        return Err(LegacyCredentialCipherError::InvalidRecord);
    };
    let Some(CanonValue::Obj(mut credentials)) = document.remove("credentials") else {
        return Err(LegacyCredentialCipherError::InvalidRecord);
    };
    credentials
        .remove("credential:synthetic")
        .map(PreparedLegacyCredentialRecord::prepare)
        .transpose()
}

#[test]
fn authenticates_the_frozen_original_record_under_its_physical_lock() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    // Python's original bytes.strip includes vertical tab and form feed.
    let mut key_bytes = b" \t\r\n\x0b\x0c".to_vec();
    key_bytes.extend(&synthetic.key);
    key_bytes.extend(b"\x0c\x0b\n\r\t ");
    write_private(&key, &key_bytes);
    fs::set_permissions(&key, fs::Permissions::from_mode(0o400)).unwrap();
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    let result = read
        .authenticate_existing_record(16_384, 128, |snapshot| {
            assert_eq!(snapshot, synthetic.document);
            assert!(matches!(
                fixture.root.try_lock_legacy_credential_read(),
                Err(StoreError::Conflict(_))
            ));
            prepare_synthetic_record(snapshot)
        })
        .unwrap();
    let LegacyCredentialAuthentication::Authenticated(unsigned) = result else {
        panic!("expected existing-key authentication");
    };
    // This includes the original fixture's Unicode, big integers and floats.
    assert_eq!(
        tobkiri_canon::encode(&unsigned, tobkiri_canon::Variant::LegacyFloat).unwrap(),
        synthetic.unsigned
    );
    assert_eq!(fs::read(&document).unwrap(), synthetic.document);
    assert_eq!(fs::read(&key).unwrap(), key_bytes);
    assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o400);
    drop(read);
    assert!(!fixture.path(LOCK).exists());
}

#[test]
fn continues_without_creating_a_key_or_preparing_an_absent_document() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    for nonfile in [false, true] {
        if nonfile {
            fs::create_dir(&document).unwrap();
        }
        let result = read
            .authenticate_existing_record::<LegacyCredentialCipherError>(16_384, 128, |_| {
                panic!("absent/non-file document must not be prepared")
            })
            .unwrap();
        assert!(matches!(
            result,
            LegacyCredentialAuthentication::Continue(LegacyCredentialReadContinuation::Unprepared)
        ));
        assert!(!key.exists());
    }
    fs::remove_dir(&document).unwrap();
    write_private(&document, &synthetic.document);
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, prepare_synthetic_record)
            .unwrap(),
        LegacyCredentialAuthentication::Continue(LegacyCredentialReadContinuation::MissingKey)
    ));
    assert!(!key.exists());
    assert_eq!(fs::read(document).unwrap(), synthetic.document);
}

#[test]
fn finishes_preparation_before_considering_key_permissions_or_contents() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    write_private(&key, b"invalid synthetic key");
    fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap();
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    assert!(matches!(
        read.authenticate_existing_record::<LegacyCredentialCipherError>(16_384, 128, |_| Ok(None))
            .unwrap(),
        LegacyCredentialAuthentication::Continue(LegacyCredentialReadContinuation::Unprepared)
    ));
    assert!(matches!(
        read.authenticate_existing_record::<LegacyCredentialCipherError>(16_384, 128, |_| {
            Err(LegacyCredentialCipherError::InvalidRecord)
        }),
        Err(LegacyCredentialAuthenticationError::Preparation(
            LegacyCredentialCipherError::InvalidRecord
        ))
    ));
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, prepare_synthetic_record),
        Err(LegacyCredentialAuthenticationError::Storage(
            StoreError::Denied(_)
        ))
    ));
    assert_eq!(fs::read(&key).unwrap(), b"invalid synthetic key");
    assert_eq!(fs::metadata(key).unwrap().mode() & 0o777, 0o640);
}

#[test]
fn bounds_document_and_key_reads_without_creating_or_rewriting_material() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    assert!(matches!(
        read.authenticate_existing_record::<LegacyCredentialCipherError>(2, 128, |_| {
            panic!("document cap must precede preparation")
        }),
        Err(LegacyCredentialAuthenticationError::Storage(
            StoreError::Quota
        ))
    ));
    assert!(!key.exists());
    write_private(&key, &synthetic.key);
    assert!(matches!(
        read.authenticate_existing_record(
            16_384,
            synthetic.key.len() - 1,
            prepare_synthetic_record
        ),
        Err(LegacyCredentialAuthenticationError::Storage(
            StoreError::Quota
        ))
    ));
    assert!(matches!(
        read.authenticate_existing_record(16_384, synthetic.key.len(), prepare_synthetic_record)
            .unwrap(),
        LegacyCredentialAuthentication::Authenticated(_)
    ));
    assert_eq!(fs::read(&document).unwrap(), synthetic.document);
    assert_eq!(fs::read(key).unwrap(), synthetic.key);
}

#[test]
fn separates_invalid_existing_key_and_record_authentication_failures() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    write_private(&key, b"invalid synthetic key");
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, prepare_synthetic_record),
        Err(LegacyCredentialAuthenticationError::Cipher(
            LegacyCredentialCipherError::InvalidKey
        ))
    ));
    write_private(&key, &synthetic.key);
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, |snapshot| {
            let mut selected = tobkiri_canon::parse(snapshot, tobkiri_canon::Variant::LegacyFloat)
                .map_err(|_| LegacyCredentialCipherError::InvalidRecord)?;
            let CanonValue::Obj(document) = &mut selected else {
                unreachable!()
            };
            let Some(CanonValue::Obj(credentials)) = document.get_mut("credentials") else {
                unreachable!()
            };
            let Some(CanonValue::Obj(record)) = credentials.get_mut("credential:synthetic") else {
                unreachable!()
            };
            record.insert("record_mac".into(), CanonValue::Str("0".repeat(64)));
            PreparedLegacyCredentialRecord::prepare(CanonValue::Obj(record.clone())).map(Some)
        }),
        Err(LegacyCredentialAuthenticationError::Cipher(
            LegacyCredentialCipherError::InvalidRecord
        ))
    ));
    assert_eq!(fs::read(document).unwrap(), synthetic.document);
}

#[test]
fn rechecks_same_inode_and_replaced_documents_after_preparation_before_key_io() {
    for replace in [false, true] {
        let fixture = Fixture::new();
        let synthetic = authentication_fixture();
        let document = fixture.path("credentials.store.json");
        let key = fixture.path(".credential-store.key");
        write_private(&document, &synthetic.document);
        // This would yield InvalidKey if the changed-document check were late.
        write_private(&key, b"invalid synthetic key");
        let read = fixture.root.try_lock_legacy_credential_read().unwrap();
        assert!(matches!(
            read.authenticate_existing_record(16_384, 128, |snapshot| {
                let prepared = prepare_synthetic_record(snapshot)?;
                if replace {
                    fs::rename(&document, fixture.path("displaced-document")).unwrap();
                }
                write_private(&document, b"changed synthetic document");
                Ok::<_, LegacyCredentialCipherError>(prepared)
            }),
            Err(LegacyCredentialAuthenticationError::Storage(
                StoreError::Conflict(_)
            ))
        ));
        assert_eq!(fs::read(&key).unwrap(), b"invalid synthetic key");
    }
}

#[test]
fn rechecks_and_preserves_changed_locks_after_preparation_before_key_io() {
    for replace in [false, true] {
        let fixture = Fixture::new();
        let synthetic = authentication_fixture();
        let document = fixture.path("credentials.store.json");
        let key = fixture.path(".credential-store.key");
        let lock = fixture.path(LOCK);
        write_private(&document, &synthetic.document);
        write_private(&key, b"invalid synthetic key");
        let read = fixture.root.try_lock_legacy_credential_read().unwrap();
        assert!(matches!(
            read.authenticate_existing_record(16_384, 128, |snapshot| {
                let prepared = prepare_synthetic_record(snapshot)?;
                if replace {
                    fs::rename(&lock, fixture.path("locks/displaced-lock")).unwrap();
                }
                write_private(&lock, b"foreign synthetic owner");
                Ok::<_, LegacyCredentialCipherError>(prepared)
            }),
            Err(LegacyCredentialAuthenticationError::Storage(
                StoreError::Conflict(_)
            ))
        ));
        drop(read);
        assert_eq!(fs::read(lock).unwrap(), b"foreign synthetic owner");
        assert_eq!(fs::read(key).unwrap(), b"invalid synthetic key");
    }
}

#[test]
fn continues_for_unsupported_key_entries_and_rejects_a_new_symlink() {
    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    fs::create_dir(&key).unwrap();
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, prepare_synthetic_record)
            .unwrap(),
        LegacyCredentialAuthentication::Continue(
            LegacyCredentialReadContinuation::UnsupportedKeyEntry
        )
    ));
    fs::remove_dir(&key).unwrap();
    let other_key = fixture.path("synthetic-other-key");
    write_private(&other_key, &synthetic.key);
    fs::hard_link(&other_key, &key).unwrap();
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, prepare_synthetic_record)
            .unwrap(),
        LegacyCredentialAuthentication::Continue(
            LegacyCredentialReadContinuation::UnsupportedKeyEntry
        )
    ));
    fs::remove_file(&key).unwrap();
    assert!(matches!(
        read.authenticate_existing_record(16_384, 128, |snapshot| {
            let prepared = prepare_synthetic_record(snapshot)?;
            symlink(&other_key, &key).unwrap();
            Ok::<_, LegacyCredentialCipherError>(prepared)
        }),
        Err(LegacyCredentialAuthenticationError::Storage(
            StoreError::Denied(_)
        ))
    ));
    assert_eq!(fs::read(&other_key).unwrap(), synthetic.key);
    assert!(key.is_symlink());
}

#[test]
fn key_open_rejects_replacement_and_same_inode_changes_since_its_entry_check() {
    for replacement in ["inode", "contents", "mode", "symlink"] {
        let fixture = Fixture::new();
        let synthetic = authentication_fixture();
        let key = fixture.path(".credential-store.key");
        write_private(&key, &synthetic.key);
        let read = fixture.root.try_lock_legacy_credential_read().unwrap();
        let entry = credential_entry(&read.material, KEY).unwrap().unwrap();
        match replacement {
            "inode" => {
                fs::rename(&key, fixture.path("displaced-key")).unwrap();
                write_private(&key, &synthetic.key);
            }
            "contents" => write_private(&key, b"changed synthetic key"),
            "mode" => fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap(),
            "symlink" => {
                fs::rename(&key, fixture.path("displaced-key")).unwrap();
                symlink(fixture.path("displaced-key"), &key).unwrap();
            }
            _ => unreachable!(),
        }
        // The pre-open check may already have passed when the name changes.
        // No result from the stale entry may reach the cipher.
        assert!(read_existing_key(&read.material, &entry, 128).is_err());
    }
}

#[test]
fn lends_the_original_plaintext_only_after_authenticated_binding() {
    use sha2::{Digest, Sha256};
    use std::cell::Cell;

    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    write_private(&key, &synthetic.key);
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    let checked = Cell::new(false);
    let result = read.with_existing_resolved_material(
        synthetic.document.len(),
        synthetic.key.len(),
        prepare_synthetic_record,
        |record| {
            assert_eq!(
                tobkiri_canon::encode(record, tobkiri_canon::Variant::LegacyFloat).unwrap(),
                synthetic.unsigned
            );
            assert!(matches!(
                fixture.root.try_lock_legacy_credential_read(),
                Err(StoreError::Conflict(_))
            ));
            checked.set(true);
            Ok(())
        },
        |plaintext| {
            assert!(checked.get());
            assert_eq!(plaintext.len(), 53);
            assert!(matches!(
                fixture.root.try_lock_legacy_credential_read(),
                Err(StoreError::Conflict(_))
            ));
            Ok(format!("{:x}", Sha256::digest(plaintext)))
        },
    );
    assert!(matches!(
        result,
        Ok(LegacyCredentialAuthentication::Authenticated(digest))
            if digest == "8c97570e0f1a6ffa13b8539b23c16857976dbe1a0915004ee14c99c46336fdec"
    ));
    drop(read);
    assert!(!fixture.path(LOCK).exists());
    assert_eq!(fs::read(&document).unwrap(), synthetic.document);
    assert_eq!(fs::read(&key).unwrap(), synthetic.key);
}

#[test]
fn denied_binding_and_missing_key_do_not_lend_plaintext() {
    use LegacyCredentialAuthentication::Continue;
    use LegacyCredentialAuthenticationError::Binding;
    use LegacyCredentialCipherError::InvalidRecord;
    use LegacyCredentialReadContinuation::MissingKey;

    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    write_private(&fixture.path("credentials.store.json"), &synthetic.document);
    let key = fixture.path(".credential-store.key");
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    let missing = read.with_existing_resolved_material(
        synthetic.document.len(),
        synthetic.key.len(),
        prepare_synthetic_record,
        |_| panic!("binding requires an existing authenticated key"),
        |_| -> Result<(), _> { panic!("missing key cannot lend material") },
    );
    assert!(matches!(missing, Ok(Continue(MissingKey))));
    assert!(!key.exists());
    write_private(&key, &synthetic.key);
    let denied = read.with_existing_resolved_material(
        synthetic.document.len(),
        synthetic.key.len(),
        prepare_synthetic_record,
        |_| Err(InvalidRecord),
        |_| -> Result<(), _> { panic!("denied binding cannot lend material") },
    );
    assert!(matches!(denied, Err(Binding(InvalidRecord))));
}

#[test]
fn held_material_is_rechecked_at_both_trusted_callback_boundaries() {
    use LegacyCredentialAuthenticationError::Storage;

    let fixture = Fixture::new();
    let synthetic = authentication_fixture();
    let document = fixture.path("credentials.store.json");
    let key = fixture.path(".credential-store.key");
    write_private(&document, &synthetic.document);
    write_private(&key, &synthetic.key);
    let read = fixture.root.try_lock_legacy_credential_read().unwrap();
    let replaced_key = read.with_existing_resolved_material(
        synthetic.document.len(),
        synthetic.key.len(),
        prepare_synthetic_record,
        |_| {
            fs::rename(&key, fixture.path("displaced-key")).unwrap();
            write_private(&key, &synthetic.key);
            Ok(())
        },
        |_| -> Result<(), _> { panic!("key replacement cannot lend material") },
    );
    assert!(matches!(
        replaced_key,
        Err(Storage(StoreError::Conflict(_)))
    ));
    let changed_document = read.with_existing_resolved_material(
        synthetic.document.len(),
        synthetic.key.len(),
        prepare_synthetic_record,
        |_| Ok(()),
        |_| {
            write_private(&document, b"changed synthetic credential document");
            Ok(())
        },
    );
    assert!(matches!(
        changed_document,
        Err(Storage(StoreError::Conflict(_)))
    ));
}

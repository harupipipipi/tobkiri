//! Synthetic keychain and temporary Profiles only; never opens the OS keychain.
use super::*;
use crate::{Vault, VaultKeyProvider};
use std::sync::{Arc, Barrier, Mutex};

#[derive(Clone, Copy)]
enum Availability {
    Ready,
    Unavailable,
    Ambiguous,
}
struct State {
    availability: Availability,
    key: Option<[u8; 32]>,
    reads: usize,
    stores: usize,
    store_error_before_write: bool,
    store_error_after_write: bool,
}
struct FakeKeychain(Mutex<State>);
impl FakeKeychain {
    fn new(key: Option<[u8; 32]>, availability: Availability) -> Self {
        Self(Mutex::new(State {
            availability,
            key,
            reads: 0,
            stores: 0,
            store_error_before_write: false,
            store_error_after_write: false,
        }))
    }
    fn available(key: Option<[u8; 32]>) -> Self {
        Self::new(key, Availability::Ready)
    }
    fn unavailable() -> Self {
        Self::new(None, Availability::Unavailable)
    }
}
impl Keychain for FakeKeychain {
    fn read(&self) -> Result<Option<Key>, StoreError> {
        let mut state = self.0.lock().unwrap();
        state.reads += 1;
        match state.availability {
            Availability::Ready => Ok(state.key.map(Zeroizing::new)),
            Availability::Unavailable => Err(StoreError::Unavailable("synthetic outage".into())),
            Availability::Ambiguous => Err(ambiguous_backend()),
        }
    }
    fn store(&self, key: &[u8; 32]) -> Result<(), StoreError> {
        let mut state = self.0.lock().unwrap();
        state.stores += 1;
        if state.store_error_before_write {
            return Err(StoreError::Unavailable("synthetic rejected write".into()));
        }
        assert!(state.key.is_none(), "existing key must never be replaced");
        state.key = Some(*key);
        if state.store_error_after_write {
            Err(StoreError::Unavailable("synthetic uncertain write".into()))
        } else {
            Ok(())
        }
    }
}
struct FixedKey([u8; 32]);
impl VaultKeyProvider for FixedKey {
    fn key(&self, _: &ProfileId) -> Result<[u8; 32], StoreError> {
        Ok(self.0)
    }
}
struct Fixture {
    _temp: tempfile::TempDir,
    root: DataRoot,
    profile: ProfileId,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = DataRoot::open(temp.path().canonicalize().unwrap()).unwrap();
        Self {
            _temp: temp,
            root,
            profile: ProfileId::parse("prof_vault_backend_test").unwrap(),
        }
    }
    fn read(&self, name: &str) -> Option<Vec<u8>> {
        match self.root.read_profile_file(&self.profile, name, 8192) {
            Ok(bytes) => Some(bytes),
            Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("unexpected fixture read failure: {error}"),
        }
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        self.root
            .write_profile_file_atomic(&self.profile, name, bytes)
            .unwrap();
    }
    fn remove(&self, name: &str) {
        std::fs::remove_file(
            self._temp
                .path()
                .join(DataRoot::profile_relative(&self.profile, name).unwrap()),
        )
        .unwrap();
    }
    fn encrypted_vault(&self, key: [u8; 32]) {
        Vault::open(&self.root, &self.profile, Arc::new(FixedKey(key)))
            .unwrap()
            .set("synthetic-secret", b"synthetic fixture value")
            .unwrap();
    }
    fn key(&self, keychain: &FakeKeychain) -> Result<[u8; 32], StoreError> {
        key(&self.root, &self.profile, keychain)
    }
}

#[test]
fn keychain_selection_survives_outage_and_recovery_without_fallback() {
    let f = Fixture::new();
    let chain = FakeKeychain::available(None);
    let original = f.key(&chain).unwrap();
    f.encrypted_vault(original);
    f.write(KEY_FILE, &[29; 32]);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    chain.0.lock().unwrap().availability = Availability::Unavailable;
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert_eq!(f.read(KEY_FILE).unwrap(), [29; 32]);
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    chain.0.lock().unwrap().availability = Availability::Ready;
    assert_eq!(f.key(&chain).unwrap(), original);
    assert_eq!(chain.0.lock().unwrap().stores, 1);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Keychain.wire());
}

#[test]
fn local_selection_ignores_recovered_keychain_and_keeps_original_ciphertext() {
    let f = Fixture::new();
    let chain = FakeKeychain::unavailable();
    let original = f.key(&chain).unwrap();
    f.encrypted_vault(original);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    {
        let mut state = chain.0.lock().unwrap();
        state.availability = Availability::Ready;
        state.key = Some([31; 32]);
    }
    assert_eq!(f.key(&chain).unwrap(), original);
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Local.wire());
    let state = chain.0.lock().unwrap();
    assert_eq!(
        state.reads, 1,
        "pinned local keys must not inspect OS secrets"
    );
    assert_eq!(state.stores, 0);
    assert_eq!(state.key, Some([31; 32]));
    use std::os::unix::fs::PermissionsExt;
    let profile_path = f._temp.path().join("profiles").join(f.profile.as_str());
    for name in [KEY_FILE, BACKEND_FILE] {
        assert_eq!(
            std::fs::metadata(profile_path.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn unmarked_keychain_vault_is_identified_without_creating_any_key() {
    let f = Fixture::new();
    f.encrypted_vault([11; 32]);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    let chain = FakeKeychain::available(Some([11; 32]));
    assert_eq!(f.key(&chain).unwrap(), [11; 32]);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Keychain.wire());
    assert!(f.read(KEY_FILE).is_none());
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn unmarked_local_vault_is_identified_before_keychain_noentry_can_create_a_key() {
    let f = Fixture::new();
    f.encrypted_vault([13; 32]);
    f.write(KEY_FILE, &[13; 32]);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    let chain = FakeKeychain::available(None);
    assert_eq!(f.key(&chain).unwrap(), [13; 32]);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Local.wire());
    assert_eq!(f.read(KEY_FILE).unwrap(), [13; 32]);
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
    assert!(chain.0.lock().unwrap().key.is_none());
}

#[test]
fn unmarked_key_created_before_ciphertext_keeps_its_original_backend() {
    for local in [false, true] {
        let f = Fixture::new();
        let chain = FakeKeychain::available(if local { None } else { Some([15; 32]) });
        if local {
            f.write(KEY_FILE, &[15; 32]);
        }
        assert_eq!(f.key(&chain).unwrap(), [15; 32]);
        let expected = if local {
            Backend::Local
        } else {
            Backend::Keychain
        };
        assert_eq!(f.read(BACKEND_FILE).unwrap(), expected.wire());
        assert!(f.read(VAULT_FILE).is_none());
        assert_eq!(chain.0.lock().unwrap().stores, 0);
        assert_eq!(f.read(KEY_FILE), local.then(|| vec![15; 32]));
    }
}

#[test]
fn unmarked_vault_with_both_keys_selects_only_the_authenticating_backend() {
    for local_matches in [false, true] {
        let f = Fixture::new();
        f.encrypted_vault(if local_matches { [17; 32] } else { [19; 32] });
        f.write(KEY_FILE, &[17; 32]);
        let chain = FakeKeychain::available(Some([19; 32]));
        let expected = if local_matches {
            Backend::Local
        } else {
            Backend::Keychain
        };
        assert_eq!(
            f.key(&chain).unwrap(),
            if local_matches { [17; 32] } else { [19; 32] }
        );
        assert_eq!(f.read(BACKEND_FILE).unwrap(), expected.wire());
        assert_eq!(f.read(KEY_FILE).unwrap(), [17; 32]);
        let state = chain.0.lock().unwrap();
        assert_eq!(state.key, Some([19; 32]));
        assert_eq!(state.stores, 0);
    }
}

#[test]
fn ambiguous_existing_supplies_do_not_choose_or_replace_either_key() {
    for has_vault in [false, true] {
        let f = Fixture::new();
        if has_vault {
            f.encrypted_vault([23; 32]);
        }
        let ciphertext = f.read(VAULT_FILE);
        f.write(KEY_FILE, &[23; 32]);
        let chain = FakeKeychain::available(Some([23; 32]));
        assert!(matches!(f.key(&chain), Err(StoreError::Conflict(_))));
        assert!(f.read(BACKEND_FILE).is_none());
        assert_eq!(f.read(KEY_FILE).unwrap(), [23; 32]);
        assert_eq!(f.read(VAULT_FILE), ciphertext);
        assert_eq!(chain.0.lock().unwrap().stores, 0);
    }
}

#[test]
fn ambiguous_keychain_entries_never_initialize_a_local_fallback() {
    for has_local_vault in [false, true] {
        let f = Fixture::new();
        if has_local_vault {
            f.encrypted_vault([27; 32]);
            f.write(KEY_FILE, &[27; 32]);
        }
        let chain = FakeKeychain::new(None, Availability::Ambiguous);
        assert!(matches!(f.key(&chain), Err(StoreError::Conflict(_))));
        assert!(f.read(BACKEND_FILE).is_none());
        assert_eq!(f.read(KEY_FILE), has_local_vault.then(|| vec![27; 32]));
        assert_eq!(chain.0.lock().unwrap().stores, 0);
    }
}

#[test]
fn unmarked_existing_vault_with_missing_keys_never_generates_a_replacement() {
    let f = Fixture::new();
    f.encrypted_vault([37; 32]);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    let chain = FakeKeychain::available(None);
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert!(f.read(BACKEND_FILE).is_none());
    assert!(f.read(KEY_FILE).is_none());
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn unmarked_keychain_vault_waits_for_recovery_without_initializing_a_fallback() {
    let f = Fixture::new();
    f.encrypted_vault([41; 32]);
    let chain = FakeKeychain::new(Some([41; 32]), Availability::Unavailable);
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert!(f.read(BACKEND_FILE).is_none());
    assert!(f.read(KEY_FILE).is_none());
    chain.0.lock().unwrap().availability = Availability::Ready;
    assert_eq!(f.key(&chain).unwrap(), [41; 32]);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Keychain.wire());
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn unmarked_local_vault_remains_usable_during_keychain_outage() {
    let f = Fixture::new();
    f.encrypted_vault([43; 32]);
    f.write(KEY_FILE, &[43; 32]);
    let chain = FakeKeychain::unavailable();
    assert_eq!(f.key(&chain).unwrap(), [43; 32]);
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Local.wire());
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn failed_authentication_does_not_mutate_ciphertext_keys_or_backend() {
    let f = Fixture::new();
    f.encrypted_vault([47; 32]);
    let ciphertext = f.read(VAULT_FILE).unwrap();
    f.write(KEY_FILE, &[49; 32]);
    let chain = FakeKeychain::available(Some([51; 32]));
    assert!(f.key(&chain).is_err());
    assert!(f.read(BACKEND_FILE).is_none());
    assert_eq!(f.read(KEY_FILE).unwrap(), [49; 32]);
    assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn pinned_backend_missing_key_does_not_replace_an_encrypted_vault_key() {
    for backend in [Backend::Keychain, Backend::Local] {
        let f = Fixture::new();
        f.encrypted_vault([53; 32]);
        let ciphertext = f.read(VAULT_FILE).unwrap();
        f.write(BACKEND_FILE, backend.wire());
        let chain = FakeKeychain::available(None);
        assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
        assert_eq!(f.read(BACKEND_FILE).unwrap(), backend.wire());
        assert!(f.read(KEY_FILE).is_none());
        assert_eq!(f.read(VAULT_FILE).unwrap(), ciphertext);
        assert_eq!(chain.0.lock().unwrap().stores, 0);
    }
}

#[test]
fn partial_initialization_resumes_only_the_durably_selected_backend() {
    for backend in [Backend::Keychain, Backend::Local] {
        let f = Fixture::new();
        f.write(BACKEND_FILE, backend.wire());
        let chain = FakeKeychain::available(None);
        let original = f.key(&chain).unwrap();
        assert_eq!(f.key(&chain).unwrap(), original);
        assert_eq!(f.read(BACKEND_FILE).unwrap(), backend.wire());
        let state = chain.0.lock().unwrap();
        match backend {
            Backend::Keychain => {
                assert_eq!(state.stores, 1);
                assert!(f.read(KEY_FILE).is_none());
            }
            Backend::Local => {
                assert_eq!(state.reads, 0);
                assert_eq!(state.stores, 0);
                assert_eq!(f.read(KEY_FILE).unwrap(), original);
            }
        }
    }
}

#[test]
fn rejected_keychain_creation_retries_its_backend_through_outage_and_recovery() {
    let f = Fixture::new();
    let chain = FakeKeychain::available(None);
    chain.0.lock().unwrap().store_error_before_write = true;
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Keychain.wire());
    assert!(f.read(KEY_FILE).is_none());
    chain.0.lock().unwrap().availability = Availability::Unavailable;
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert!(f.read(KEY_FILE).is_none());
    {
        let mut state = chain.0.lock().unwrap();
        state.availability = Availability::Ready;
        state.store_error_before_write = false;
    }
    let original = f.key(&chain).unwrap();
    assert_eq!(f.key(&chain).unwrap(), original);
    assert!(f.read(KEY_FILE).is_none());
    assert_eq!(chain.0.lock().unwrap().stores, 2);
}

#[test]
fn uncertain_keychain_creation_recovers_existing_key_without_switching_backend() {
    let f = Fixture::new();
    let chain = FakeKeychain::available(None);
    chain.0.lock().unwrap().store_error_after_write = true;
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert_eq!(f.read(BACKEND_FILE).unwrap(), Backend::Keychain.wire());
    assert!(f.read(KEY_FILE).is_none());
    let original = chain.0.lock().unwrap().key.unwrap();
    assert_eq!(f.key(&chain).unwrap(), original);
    assert_eq!(chain.0.lock().unwrap().stores, 1);
}

#[test]
fn removed_local_key_after_initialization_does_not_recreate_or_switch_it() {
    let f = Fixture::new();
    let chain = FakeKeychain::unavailable();
    let original = f.key(&chain).unwrap();
    f.encrypted_vault(original);
    f.remove(KEY_FILE);
    chain.0.lock().unwrap().availability = Availability::Ready;
    assert!(matches!(f.key(&chain), Err(StoreError::Unavailable(_))));
    assert!(f.read(KEY_FILE).is_none());
    assert_eq!(chain.0.lock().unwrap().reads, 1);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn invalid_backend_record_fails_before_inspecting_any_keychain_key() {
    let f = Fixture::new();
    f.write(BACKEND_FILE, b"unrecognized backend");
    let chain = FakeKeychain::available(None);
    assert!(matches!(f.key(&chain), Err(StoreError::Invalid(_))));
    assert_eq!(f.read(BACKEND_FILE).unwrap(), b"unrecognized backend");
    assert!(f.read(KEY_FILE).is_none());
    assert_eq!(chain.0.lock().unwrap().reads, 0);
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn malformed_legacy_local_key_is_preserved_without_creating_an_os_key() {
    let f = Fixture::new();
    f.write(KEY_FILE, b"short synthetic key");
    let chain = FakeKeychain::available(None);
    assert!(matches!(f.key(&chain), Err(StoreError::Invalid(_))));
    assert_eq!(f.read(KEY_FILE).unwrap(), b"short synthetic key");
    assert!(f.read(BACKEND_FILE).is_none());
    assert_eq!(chain.0.lock().unwrap().stores, 0);
}

#[test]
fn concurrent_first_open_callers_create_one_key_in_one_backend() {
    for available in [false, true] {
        let f = Fixture::new();
        let chain = Arc::new(if available {
            FakeKeychain::available(None)
        } else {
            FakeKeychain::unavailable()
        });
        let barrier = Arc::new(Barrier::new(8));
        let callers: Vec<_> = (0..8)
            .map(|_| {
                let root = f.root.clone();
                let profile = f.profile.clone();
                let chain = chain.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    key(&root, &profile, chain.as_ref()).unwrap()
                })
            })
            .collect();
        let keys: Vec<_> = callers
            .into_iter()
            .map(|join| join.join().unwrap())
            .collect();
        assert!(keys.iter().all(|key| key == &keys[0]));
        assert_eq!(chain.0.lock().unwrap().stores, usize::from(available));
        let expected = if available {
            Backend::Keychain
        } else {
            Backend::Local
        };
        assert_eq!(f.read(BACKEND_FILE).unwrap(), expected.wire());
    }
}

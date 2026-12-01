//! Read-only admission for the Core Profile pinned by the native Setup receipt.

use super::setup_component_path::{
    valid_core_pack_file, CORE_PACK_DIR, CORE_PROFILE_RESOURCE, CORE_SETUP_DIR, MAX_CORE_PACKS,
    MAX_CORE_PACK_BYTES, MAX_CORE_PROFILE_BYTES,
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    path::Path,
    time::Instant,
};
use tobkiri_core::{
    ids::ProfileId,
    pack::{verify_tpk_reader_in_catalog, SourceCatalog},
    profile::{compile, parse_published, Profile},
    read_relative_with, CanonError, Digest, NativeSetupArchives, NativeSetupInvocation,
};
use tobkiri_gate::{CapacityKind, CoreCancellation, GateError, NativeSetupReservation};

pub(super) struct CoreSetupProfile<'a> {
    pub(super) sha256: &'a str,
    pub(super) bytes: u64,
    pub(super) packs: &'a [CoreSetupPack<'a>],
}

pub(super) struct CoreSetupPack<'a> {
    pub(super) file: &'a str,
    pub(super) sha256: &'a str,
    pub(super) bytes: u64,
}

/// A compiled, receipt-verified Profile whose Pack sources are relocatable CAS
/// locators. The reservation remains alive while the caller transfers Profile
/// ownership into Core.
pub(super) struct PreparedCoreSetupProfile {
    profile: Profile,
    funding: NativeSetupReservation,
}

impl PreparedCoreSetupProfile {
    pub(super) fn into_parts(self) -> (Profile, NativeSetupReservation) {
        (self.profile, self.funding)
    }
}

impl CoreSetupProfile<'_> {
    /// Exercise the same Pack verifier and Profile compiler used by Core
    /// save. No head, permission or Session is created during Setup preview.
    pub(super) fn verify(
        &self,
        root: &Path,
        invocation: &NativeSetupInvocation,
        cancellation: &CoreCancellation,
    ) -> Result<()> {
        self.validate_and_compile(
            root,
            invocation,
            cancellation,
            ProfileId::parse("bundled-core-setup-validation")?,
        )?;
        Ok(())
    }

    /// Validate and compile the complete sealed bundle before retaining any
    /// Pack bytes. CAS retention reopens each receipt-pinned source and hashes
    /// the exact bytes again as it streams into Store.
    pub(super) fn prepare(
        &self,
        root: &Path,
        invocation: &NativeSetupInvocation,
        cancellation: &CoreCancellation,
        archives: &NativeSetupArchives<'_>,
        id: ProfileId,
    ) -> Result<PreparedCoreSetupProfile> {
        ensure!(
            archives.belongs_to(invocation),
            "bundled Core archive retention belongs to another Setup invocation"
        );
        let mut prepared = self.validate_and_compile(root, invocation, cancellation, id)?;
        let deadline = invocation.deadline()?;
        let mut locators = BTreeMap::new();
        for pack in self.packs {
            check_live(cancellation, deadline)?;
            let expected = Digest::parse(pack.sha256)?;
            let path = format!("{CORE_SETUP_DIR}/{CORE_PACK_DIR}/{}", pack.file);
            let locator = read_pinned(
                root,
                &path,
                pack.bytes,
                pack.sha256,
                cancellation,
                deadline,
                |input, bytes| {
                    archives
                        .retain(input, bytes, &expected, cancellation)
                        .map_err(|error| CanonError::Invalid(error.to_string()))
                },
            )?;
            locators.insert(pack.file, locator);
        }
        for pin in &mut prepared.profile.packs {
            let name = pin
                .source
                .strip_prefix("bundled:packs/")
                .context("Core Profile Pack source must be a bundled archive")?;
            pin.source = locators
                .remove(name)
                .context("Core Profile Pack is absent from the retained closure")?;
        }
        check_live(cancellation, deadline)?;
        Ok(prepared)
    }

    fn validate_and_compile(
        &self,
        root: &Path,
        invocation: &NativeSetupInvocation,
        cancellation: &CoreCancellation,
        id: ProfileId,
    ) -> Result<PreparedCoreSetupProfile> {
        let deadline = invocation.deadline()?;
        check_live(cancellation, deadline)?;
        ensure!(
            (1..=MAX_CORE_PROFILE_BYTES).contains(&self.bytes)
                && (1..=MAX_CORE_PACKS).contains(&self.packs.len()),
            "bundled Core Profile exceeds its receipt bounds",
        );
        // Prepay data parsing, typed projection and the bounded selection
        // tables on the original invocation. Archives are verified via
        // streaming private snapshots, not aggregate in-memory copies.
        let funding = invocation.reserve(CapacityKind::VfsBuffer, self.bytes * 32 + 512 * 1024)?;
        let mut names = BTreeSet::new();
        let mut archive_bytes = 0;
        for pack in self.packs {
            ensure!(
                valid_core_pack_file(pack.file)
                    && names.insert(pack.file.to_ascii_lowercase())
                    && pack.bytes > 0
                    && pack.bytes <= MAX_CORE_PACK_BYTES - archive_bytes,
                "invalid bundled Core Pack receipt",
            );
            archive_bytes += pack.bytes;
        }
        let definition = read_pinned(
            root,
            CORE_PROFILE_RESOURCE,
            self.bytes,
            self.sha256,
            cancellation,
            deadline,
            |input, bytes| {
                let mut document = Vec::new();
                document
                    .try_reserve_exact(bytes as usize)
                    .map_err(|_| CanonError::Limit("bundled Profile allocation"))?;
                input.read_to_end(&mut document).map_err(bundle_io)?;
                Ok(document)
            },
        )?;
        let definition = parse_published(&definition)?;
        ensure!(
            definition.startup.ui.is_some() && definition.packs.len() == self.packs.len(),
            "bundled Core Profile requires a UI and an exact Pack closure",
        );
        let mut used = BTreeSet::new();
        let catalog = SourceCatalog::new(invocation.control())?;
        let mut verified = Vec::with_capacity(self.packs.len());
        for pin in &definition.packs {
            let name = pin
                .source
                .strip_prefix("bundled:packs/")
                .filter(|name| valid_core_pack_file(name))
                .context("Core Profile Pack source must be a bundled archive")?;
            ensure!(used.insert(name), "duplicate bundled Core Profile source");
            let receipt = self
                .packs
                .iter()
                .find(|pack| pack.file == name)
                .context("Core Profile Pack is absent from the receipt")?;
            let path = format!("{CORE_SETUP_DIR}/{CORE_PACK_DIR}/{name}");
            let pack = read_pinned(
                root,
                &path,
                receipt.bytes,
                receipt.sha256,
                cancellation,
                deadline,
                |input, bytes| {
                    verify_tpk_reader_in_catalog(input, bytes, &definition.publishers, &catalog)
                        .map_err(|error| CanonError::Invalid(error.to_string()))
                },
            )?;
            ensure!(
                pack.manifest.id == pin.id
                    && pack.manifest.version == pin.version
                    && pack.hash == pin.sha256,
                "bundled Core Pack differs from the Profile pin",
            );
            verified.push(pack);
        }
        let profile = definition.to_profile(id, "Tobkiri Harness");
        compile(&profile, &verified)
            .map_err(|errors| tobkiri_core::CoreError::Conflicts(errors))?;
        check_live(cancellation, deadline)?;
        Ok(PreparedCoreSetupProfile { profile, funding })
    }
}

fn check_live(cancellation: &CoreCancellation, deadline: Instant) -> Result<()> {
    if cancellation.is_cancelled() {
        return Err(GateError::Cancelled.into());
    }
    if Instant::now() >= deadline {
        return Err(GateError::Deadline.into());
    }
    Ok(())
}

fn bundle_io(error: io::Error) -> CanonError {
    CanonError::Invalid(format!("bundled Core input: {error}"))
}

fn read_pinned<T>(
    root: &Path,
    path: &str,
    expected_bytes: u64,
    expected_digest: &str,
    cancellation: &CoreCancellation,
    deadline: Instant,
    read: impl FnOnce(&mut dyn Read, u64) -> Result<T, CanonError>,
) -> Result<T> {
    let expected = Digest::parse(expected_digest)?;
    let data = read_relative_with(root, path, expected_bytes, |input, bytes| {
        if bytes != expected_bytes {
            return Err(CanonError::Invalid(
                "bundled Core resource differs from its receipt length".into(),
            ));
        }
        let mut reader = ReceiptRead {
            input,
            cancellation,
            deadline,
            sha256: Sha256::new(),
        };
        let value = read(&mut reader, bytes)?;
        io::copy(&mut reader, &mut io::sink()).map_err(bundle_io)?;
        if Digest::from_sha256(reader.sha256.finalize().into()) != expected {
            return Err(CanonError::Invalid(
                "bundled Core resource changed from its receipt digest".into(),
            ));
        }
        Ok(value)
    })?;
    check_live(cancellation, deadline)?;
    Ok(data)
}

struct ReceiptRead<'a> {
    input: &'a mut dyn Read,
    cancellation: &'a CoreCancellation,
    deadline: Instant,
    sha256: Sha256,
}

impl Read for ReceiptRead<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        // Use a terminal IO error because the Pack parser retries Interrupted.
        if self.cancellation.is_cancelled() || Instant::now() >= self.deadline {
            return Err(io::Error::other("bundled Core resource read retired"));
        }
        let count = self.input.read(output)?;
        self.sha256.update(&output[..count]);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::PathBuf};
    use tobkiri_core::{
        pack::{build_tpk, parse_manifest, verify_tpk},
        RuntimeOwner,
    };
    use tobkiri_gate::{LoopLimits, PermissionSet, ResourceLimits};

    const PACK_FILE: &str = "shell.tpk";
    const PACK_ID: &str = "local.core-setup-test-ui";

    struct BundleFixture {
        root: PathBuf,
        profile: Value,
        archive: Vec<u8>,
    }

    impl BundleFixture {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("tobkiri-core-setup-{:016x}", rand::random::<u64>()));
            fs::create_dir(&root).unwrap();
            fs::create_dir_all(root.join(CORE_SETUP_DIR).join(CORE_PACK_DIR)).unwrap();
            let ui = b"<title>Bundled Setup test</title>".to_vec();
            let permissions = PermissionSet {
                loops: LoopLimits {
                    max_iterations: 16,
                    max_wall_ms: 10_000,
                    max_cost_units: 10_000,
                },
                wasm: ResourceLimits {
                    fuel_per_call: 100_000,
                    memory_mib: 8,
                    wall_ms: 10_000,
                    table_elements: 128,
                    output_bytes: 1024,
                },
                ..PermissionSet::default()
            };
            let manifest = parse_manifest(
                &serde_json::to_vec(&json!({
                    "format": "tobkiri.pack/1", "id": PACK_ID, "version": "1.0.0",
                    "publisher_key": null, "runtime": {"kind":"data"},
                    "shapes": [], "ports": {"consumes": [], "provides": [], "untyped": []},
                    "flows": [], "overlays": [], "stores": [], "permissions": permissions,
                    "ui": {"entry":"index.html", "ports_used":[]},
                    "files": [{"path":"index.html","size":ui.len(),"sha256":Digest::hash(&ui)}]
                }))
                .unwrap(),
            )
            .unwrap();
            let archive = build_tpk(
                &manifest,
                &BTreeMap::from([("index.html".into(), ui)]),
                None,
            )
            .unwrap();
            let pin = verify_tpk(&archive, &BTreeMap::new()).unwrap().hash.clone();
            let profile = json!({
                "format": "tobkiri.published-profile/1",
                "packs": [{
                    "id": PACK_ID, "version": "1.0.0", "sha256": pin,
                    "source": format!("bundled:packs/{PACK_FILE}"),
                }],
                "publishers": {}, "ceiling": permissions,
                "pack_limits": {(PACK_ID): permissions}, "bindings": {},
                "overlay_order": [], "user_overlays": [],
                "startup": {"inputs": [], "ui": PACK_ID},
            });
            let fixture = Self {
                root,
                profile,
                archive,
            };
            fs::write(fixture.pack_path(), &fixture.archive).unwrap();
            fixture
        }

        fn pack_path(&self) -> PathBuf {
            self.root
                .join(CORE_SETUP_DIR)
                .join(CORE_PACK_DIR)
                .join(PACK_FILE)
        }

        fn verify(&self) -> Result<()> {
            let bytes = serde_json::to_vec(&self.profile).unwrap();
            fs::write(self.root.join(CORE_PROFILE_RESOURCE), &bytes).unwrap();
            let manifest_hash = Digest::hash(&bytes);
            let archive_hash = Digest::hash(&self.archive);
            let spec = CoreSetupProfile {
                bytes: bytes.len() as u64,
                sha256: manifest_hash.as_str(),
                packs: &[CoreSetupPack {
                    file: PACK_FILE,
                    bytes: self.archive.len() as u64,
                    sha256: archive_hash.as_str(),
                }],
            };
            let runtime = RuntimeOwner::open(self.root.join("core-data")).unwrap();
            let invocation = runtime.begin_native_setup().unwrap();
            let cancellation = CoreCancellation::new_with_control(runtime.control()).unwrap();
            spec.verify(&self.root, &invocation, &cancellation)
        }

        fn prepare(&self, id: &str) -> Result<PreparedCoreSetupProfile> {
            let bytes = serde_json::to_vec(&self.profile).unwrap();
            fs::write(self.root.join(CORE_PROFILE_RESOURCE), &bytes).unwrap();
            let manifest_hash = Digest::hash(&bytes);
            let archive_hash = Digest::hash(&self.archive);
            let spec = CoreSetupProfile {
                bytes: bytes.len() as u64,
                sha256: manifest_hash.as_str(),
                packs: &[CoreSetupPack {
                    file: PACK_FILE,
                    bytes: self.archive.len() as u64,
                    sha256: archive_hash.as_str(),
                }],
            };
            let runtime = RuntimeOwner::open(self.root.join("core-data"))?;
            let invocation = runtime.begin_native_setup()?;
            let cancellation = CoreCancellation::new_with_control(runtime.control())?;
            let archives = runtime.native_setup_archives(&invocation)?;
            spec.prepare(
                &self.root,
                &invocation,
                &cancellation,
                &archives,
                ProfileId::parse(id)?,
            )
        }
    }

    impl Drop for BundleFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn admits_the_exact_bundled_ui_closure_without_saving_a_profile() {
        let fixture = BundleFixture::new();
        fixture.verify().unwrap();
        assert!(!fixture.root.join("core-data/profiles").exists());
    }

    #[test]
    fn prepare_retains_the_verified_closure_as_relocatable_sources_without_saving() {
        let fixture = BundleFixture::new();
        let expected_id = ProfileId::parse("core-setup-retry-profile").unwrap();
        let prepared = fixture.prepare(expected_id.as_str()).unwrap();
        let (profile, funding) = prepared.into_parts();
        let archive_hash = Digest::hash(&fixture.archive);
        assert_eq!(profile.id, expected_id);
        assert_eq!(profile.name, "Tobkiri Harness");
        assert_eq!(profile.packs.len(), 1);
        assert_eq!(profile.packs[0].source, format!("cas:{archive_hash}"));
        assert!(fixture
            .root
            .join("core-data/cas/sha256")
            .join(archive_hash.hex())
            .is_file());
        assert!(!fixture.root.join("core-data/profiles").exists());

        // The prepared Profile no longer names the installation bundle, so it
        // remains valid when that application-path snapshot goes away.
        fs::remove_dir_all(fixture.root.join(CORE_SETUP_DIR)).unwrap();
        assert_eq!(profile.packs[0].source, format!("cas:{archive_hash}"));
        drop(funding);
    }

    #[test]
    fn failed_bundle_verification_does_not_retain_any_archive_in_cas() {
        let fixture = BundleFixture::new();
        let mut changed = fixture.archive.clone();
        // The final tar padding byte is not covered by the manifest file pin,
        // but it is covered by the receipt-qualified archive digest.
        *changed.last_mut().unwrap() = 1;
        fs::write(fixture.pack_path(), changed).unwrap();

        assert!(fixture.prepare("core-setup-retry-profile").is_err());
        let archive_hash = Digest::hash(&fixture.archive);
        assert!(!fixture
            .root
            .join("core-data/cas/sha256")
            .join(archive_hash.hex())
            .exists());
        assert!(!fixture.root.join("core-data/profiles").exists());
    }

    #[test]
    fn refuses_unbundled_sources_mismatched_pins_and_missing_startup_ui() {
        let mut fixture = BundleFixture::new();
        let verified_profile = fixture.profile.clone();
        fixture.profile["packs"][0]["source"] = json!("bundled:packs/../shell.tpk");
        assert!(fixture.verify().is_err());
        fixture.profile = verified_profile.clone();
        fixture.profile["packs"][0]["sha256"] = json!(Digest::hash(b"another pack"));
        assert!(fixture.verify().is_err());
        fixture.profile = verified_profile;
        fixture.profile["startup"]["ui"] = json!("local.some-other-ui");
        assert!(fixture.verify().is_err());
    }

    #[test]
    #[ignore = "requires the generated installer Core Setup resources and receipt"]
    fn generated_installer_setup_profile_prepares_exact_model_list_closure() -> Result<()> {
        #[derive(serde::Deserialize)]
        struct Receipt {
            core_profile: ReceiptProfile,
        }

        #[derive(serde::Deserialize)]
        struct ReceiptProfile {
            sha256: String,
            bytes: u64,
            packs: Vec<ReceiptPack>,
        }

        #[derive(serde::Deserialize)]
        struct ReceiptPack {
            file: String,
            sha256: String,
            bytes: u64,
        }

        let bundle = PathBuf::from(
            std::env::var_os("TOBKIRI_TEST_CORE_SETUP_STAGE")
                .context("missing installer resource tree")?,
        );
        let receipt = PathBuf::from(
            std::env::var_os("TOBKIRI_TEST_CORE_SETUP_RECEIPT")
                .context("missing installer resource receipt")?,
        );
        let Receipt { core_profile } = serde_json::from_slice(&fs::read(receipt)?)?;
        let profile_digest = format!("sha256:{}", core_profile.sha256);
        let archive_digests: Vec<_> = core_profile
            .packs
            .iter()
            .map(|pack| format!("sha256:{}", pack.sha256))
            .collect();
        let packs: Vec<_> = core_profile
            .packs
            .iter()
            .zip(&archive_digests)
            .map(|(pack, digest)| CoreSetupPack {
                file: &pack.file,
                bytes: pack.bytes,
                sha256: digest,
            })
            .collect();
        let spec = CoreSetupProfile {
            sha256: &profile_digest,
            bytes: core_profile.bytes,
            packs: &packs,
        };

        let isolated = BundleFixture::new();
        let core_data = isolated.root.join("core-data");
        let owner = RuntimeOwner::open(&core_data)?;
        let invocation = owner.begin_native_setup()?;
        let cancellation = CoreCancellation::new_with_control(owner.control())?;
        let archives = owner.native_setup_archives(&invocation)?;
        let prepared = spec.prepare(
            &bundle,
            &invocation,
            &cancellation,
            &archives,
            ProfileId::parse("installer-setup-test")?,
        )?;
        let (profile, _funding) = prepared.into_parts();
        assert_eq!(profile.name, "Tobkiri Harness");
        assert_eq!(
            profile.startup.ui.as_ref().map(|id| id.as_str()),
            Some("local.tobkiri-harness-ui")
        );
        assert!(profile.startup.inputs.is_empty());
        assert!(profile.user_permissions.is_none());
        let ui = profile.startup.ui.as_ref().context("missing Core UI")?;
        let ui_policy = &profile.pack_limits[ui];
        assert_eq!(
            ui_policy.ports,
            [
                "local.model-registry.legacy-source-settings@1.0".to_owned(),
                "local.provider-registry.legacy-source-settings@1.0".to_owned(),
                "local.saved-conversation.legacy-source-list-presentation@1.0".to_owned(),
                "local.saved-conversation.legacy-source-read@1.0".to_owned(),
            ]
            .into()
        );
        assert!(ui_policy.is_subset_of(&profile.ceiling));
        let retained: BTreeMap<_, _> = profile
            .packs
            .iter()
            .map(|pin| (pin.id.as_str(), pin.source.as_str()))
            .collect();
        assert_eq!(retained.len(), 4);
        for id in [
            "local.tobkiri-harness-ui",
            "local.model-registry",
            "local.provider-registry",
            "local.saved-conversation",
        ] {
            let file = format!("{id}.tpk");
            let receipt_pin = packs
                .iter()
                .find(|pack| pack.file == file)
                .context("pack absent from receipt")?;
            let digest = Digest::parse(receipt_pin.sha256)?;
            assert_eq!(retained[id], format!("cas:{digest}"));
            assert!(core_data.join("cas/sha256").join(digest.hex()).is_file());
        }
        assert!(!core_data.join("profiles").exists());
        Ok(())
    }

    #[test]
    fn refuses_a_replaced_archive_or_a_symlink_to_exact_bytes() {
        let fixture = BundleFixture::new();
        let path = fixture.pack_path();
        let mut changed = fixture.archive.clone();
        // The last tar padding byte is outside the UI file's manifest digest.
        *changed.last_mut().unwrap() = 1;
        fs::write(&path, changed).unwrap();
        assert!(fixture.verify().is_err());

        let original = fixture.root.join("elsewhere.tpk");
        fs::write(&original, &fixture.archive).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(original, path).unwrap();
        assert!(fixture.verify().is_err());
    }
}

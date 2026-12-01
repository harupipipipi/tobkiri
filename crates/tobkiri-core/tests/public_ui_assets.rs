//! Integration checks for Launcher-scoped, size-bounded verified UI assets.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use tobkiri_core::{
    CoreBuffer, Digest, MAX_BYTES, NativeArtifactDeclaration, NativeArtifactError,
    NativeArtifactInspection, NativeDeclaredArtifactSource, RuntimeOwner,
};
use tobkiri_gate::CoreCancellation;

struct Pin(Digest);

impl NativeArtifactDeclaration for Pin {
    fn digest(&self) -> &str {
        self.0.as_str()
    }
}

struct Source {
    root: PathBuf,
    declarations: BTreeMap<String, Pin>,
}

impl NativeDeclaredArtifactSource for Source {
    type Declaration = Pin;

    fn root(&self) -> &Path {
        &self.root
    }

    fn declarations(&self) -> &BTreeMap<String, Pin> {
        &self.declarations
    }
}

fn fixture() -> (tempfile::TempDir, RuntimeOwner, Source) {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();
    let root = base.join("source");
    fs::create_dir_all(root.join("ui")).unwrap();
    let owner = RuntimeOwner::open(base.join("data")).unwrap();
    (
        temp,
        owner,
        Source {
            root,
            declarations: BTreeMap::new(),
        },
    )
}

fn inspect(owner: &RuntimeOwner, source: Source) -> NativeArtifactInspection<Source> {
    let invocation = owner.begin_native_setup().unwrap();
    let cancellation = CoreCancellation::new_with_control(owner.control()).unwrap();
    NativeArtifactInspection::from_invocation(source, invocation, &cancellation).unwrap()
}

#[tokio::test]
async fn public_ui_read_accepts_declared_assets_above_the_ordinary_envelope() {
    let (_temp, owner, mut source) = fixture();
    let payload = vec![b'u'; MAX_BYTES + 1];
    fs::write(source.root.join("ui/runtime.wasm"), &payload).unwrap();
    source
        .declarations
        .insert("ui/runtime.wasm".into(), Pin(Digest::hash(&payload)));
    let root_metadata = fs::metadata(&source.root).unwrap();
    let root_identity = (root_metadata.dev(), root_metadata.ino());

    let mut inspection = inspect(&owner, source);
    let graph = inspection.allocation_budget().unwrap().clone();
    assert!(matches!(
        inspection.read("ui/runtime.wasm").await,
        Err(NativeArtifactError::TooLarge)
    ));
    let output = inspection
        .read_public_ui_asset("ui/runtime.wasm", root_identity)
        .await
        .unwrap();
    assert_eq!(output.as_bytes().len(), payload.len());
    assert_eq!(output.as_bytes(), payload.as_slice());
    assert!(Arc::ptr_eq(&graph, inspection.allocation_budget().unwrap()));

    inspection.finish().await.unwrap();
    assert!(CoreBuffer::copy_from(b"late DATA", &graph).is_err());
}

#[tokio::test]
async fn public_ui_read_rejects_unlisted_noncanonical_wrong_root_linked_and_large_assets() {
    let (_temp, owner, mut source) = fixture();
    let small = b"public JavaScript";
    fs::write(source.root.join("ui/small.js"), small).unwrap();
    fs::write(source.root.join("ui/valid.js"), small).unwrap();
    fs::hard_link(
        source.root.join("ui/small.js"),
        source.root.join("ui/linked.js"),
    )
    .unwrap();
    fs::File::create(source.root.join("ui/large.js"))
        .unwrap()
        .set_len((tobkiri_wasm::NativeDataIo::MAX_PUBLIC_UI_ASSET_BYTES + 1) as u64)
        .unwrap();
    source
        .declarations
        .insert("ui/small.js".into(), Pin(Digest::hash(small)));
    source
        .declarations
        .insert("ui/linked.js".into(), Pin(Digest::hash(small)));
    source
        .declarations
        .insert("ui/valid.js".into(), Pin(Digest::hash(small)));
    source
        .declarations
        .insert("ui/large.js".into(), Pin(Digest::hash(b"")));
    source
        .declarations
        .insert("assets/app.js".into(), Pin(Digest::hash(b"private")));
    let root_metadata = fs::metadata(&source.root).unwrap();
    let root_identity = (root_metadata.dev(), root_metadata.ino());

    let mut inspection = inspect(&owner, source);
    for invalid in [
        "assets/app.js",
        "ui/missing.js",
        "ui//small.js",
        "ui/../small.js",
        "ui/.hidden.js",
    ] {
        assert!(matches!(
            inspection
                .read_public_ui_asset(invalid, root_identity)
                .await,
            Err(NativeArtifactError::Denied)
        ));
    }
    assert!(matches!(
        inspection
            .read_public_ui_asset("ui/valid.js", (root_identity.0, root_identity.1 + 1))
            .await,
        Err(NativeArtifactError::Denied)
    ));
    assert!(matches!(
        inspection
            .read_public_ui_asset("ui/linked.js", root_identity)
            .await,
        Err(NativeArtifactError::Denied)
    ));
    assert!(matches!(
        inspection
            .read_public_ui_asset("ui/large.js", root_identity)
            .await,
        Err(NativeArtifactError::TooLarge)
    ));
    let valid = inspection
        .read_public_ui_asset("ui/valid.js", root_identity)
        .await
        .unwrap();
    assert_eq!(valid.as_bytes(), small);
    inspection.finish().await.unwrap();
}

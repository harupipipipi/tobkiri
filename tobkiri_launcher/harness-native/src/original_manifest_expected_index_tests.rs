//! Borrowed manifest indexing preserves original semantic guard order and reads.
use super::*;

fn entry(path: &str, payload: &[u8]) -> Value {
    json!({"path": path, "size": payload.len(), "sha256": format_digest(payload)})
}

fn manifest(entries: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema": "io.tobkiri.runtime-resource-manifest.v1",
        "entries": entries,
    }))
    .unwrap()
}

fn select_bundle(source: &Source, io: &mut CatalogIo) -> PathBuf {
    let bundle = source.root.join("ecosystem/defaultspack/v4");
    fs::create_dir_all(&bundle).unwrap();
    fs::create_dir_all(bundle.parent().unwrap().join("platform-artifacts")).unwrap();
    io.select_packaged(&bundle).unwrap();
    bundle
}

#[tokio::test(flavor = "current_thread")]
async fn borrowed_manifest_index_reports_the_original_first_entry_failure() {
    with_source(false, |source, invocation, _, io, _| {
        select_bundle(source, io);
        let repeated = entry("ignored/same", b"");
        for (entries, expected) in [
            (
                vec![repeated.clone(), repeated.clone(), json!(null)],
                "packaged runtime resource entry is unsafe",
            ),
            (
                vec![repeated.clone(), json!(null), repeated.clone()],
                "packaged runtime resource entry is invalid",
            ),
            (
                vec![json!(null), repeated.clone(), repeated.clone()],
                "packaged runtime resource entry is invalid",
            ),
            (
                vec![
                    entry("ignored/z", b""),
                    entry("ignored/a", b""),
                    entry("ignored/z", b""),
                    json!(null),
                    entry("ignored/a", b""),
                ],
                "packaged runtime resource entry is unsafe",
            ),
        ] {
            assert!(matches!(
                io.verify_binding(source, invocation, &manifest(entries)),
                Err(BindingFailure::Denied(message)) if message == expected
            ));
        }
    });
}

#[tokio::test(flavor = "current_thread")]
async fn borrowed_manifest_index_tracks_unsorted_resources_and_missing_entries() {
    with_source(false, |source, invocation, _, io, _| {
        let bundle = select_bundle(source, io);
        fs::write(bundle.join("z.json"), b"z").unwrap();
        fs::write(bundle.join("a.json"), b"a").unwrap();
        let mut entries = vec![
            entry("ecosystem/defaultspack/v4/z.json", b"z"),
            entry("ignored/resource", b"not a reached resource"),
            entry("ecosystem/defaultspack/v4/a.json", b"a"),
        ];
        assert!(
            io.verify_binding(source, invocation, &manifest(entries.clone()))
                .is_ok()
        );
        entries.push(entry("ecosystem/defaultspack/v4/missing.json", b""));
        assert!(matches!(
            io.verify_binding(source, invocation, &manifest(entries)),
            Err(BindingFailure::Denied(
                "packaged Profile resource inventory is incomplete"
            ))
        ));
        fs::write(bundle.join("a.json"), b"changed").unwrap();
        assert!(matches!(
            io.verify_binding(source, invocation, &manifest(vec![
                entry("ecosystem/defaultspack/v4/z.json", b"z"),
                entry("ecosystem/defaultspack/v4/a.json", b"a"),
            ])),
            Err(BindingFailure::Original(error))
                if error.message.contains("not launcher-bound")
        ));
    });
}

#[tokio::test(flavor = "current_thread")]
async fn borrowed_manifest_index_releases_its_same_account_capacity() {
    with_source(false, |source, invocation, _, io, _| {
        select_bundle(source, io);
        let entries = (0..512)
            .rev()
            .map(|index| entry(&format!("ignored/resource-{index:04}"), b""))
            .collect();
        let before = invocation.capacity_snapshot().unwrap();
        assert!(
            io.verify_binding(source, invocation, &manifest(entries))
                .is_ok()
        );
        let after = invocation.capacity_snapshot().unwrap();
        assert_eq!(after.account_generation, before.account_generation);
        assert_eq!(after.charged_bytes, before.charged_bytes);
        assert_eq!(after.reservations, before.reservations);
    });
}

/// Physically rehashes the retained installer roots using a portable test owner.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the authenticated 1886 installer resource and its retained app"]
async fn authenticated_packaged_manifest_verifies_its_physical_resources() {
    let resource = PathBuf::from(
        std::env::var_os("TOBKIRI_CATALOG_MANIFEST_ACCOUNTING_FIXTURE")
            .expect("explicit installer fixture path"),
    );
    assert_eq!(
        resource.file_name().and_then(|name| name.to_str()),
        Some("runtime-resource-manifest.v1.json")
    );
    let source = Source {
        root: resource.parent().unwrap().to_path_buf(),
        development: false,
    };
    with_catalog_source(&source, |source, invocation, _, io, _| {
        io.select_packaged(&source.root.join("ecosystem/defaultspack/v4"))
            .unwrap();
        assert!(
            io.prepare_manifest(source, invocation)
                .unwrap_or_else(|error| {
                    panic!(
                        "unable to retain the exact manifest: {}",
                        binding_code(error)
                    );
                })
        );
        let raw = io.manifest_slice().unwrap();
        assert_eq!(raw.len(), 3_637_178);
        assert_eq!(
            format_digest(raw),
            "9b3bdf51e4771005832af6269fd6e0ee3c0fc49c9ef02816ee7e1e4906ac357a"
        );
        let started = Instant::now();
        let before = invocation.capacity_snapshot().unwrap();
        io.verify_binding(source, invocation, raw)
            .unwrap_or_else(|error| {
                panic!("physical resource verification: {}", binding_code(error))
            });
        let after = invocation.capacity_snapshot().unwrap();
        assert_eq!(
            (after.charged_bytes, after.reservations),
            (before.charged_bytes, before.reservations)
        );
        io.clear_manifest();
        eprintln!(
            "physical packaged resource closure matched in {:?}",
            started.elapsed()
        );
    });
}

fn binding_code(failure: BindingFailure) -> String {
    match failure {
        BindingFailure::Denied(message) => message.to_owned(),
        BindingFailure::Original(error) => format!("{:?} {}", error.stage, error.class),
    }
}

//! Actual finite resource mechanics with a controlled portable source. Not
//! AppHandle permission, Pack validation, Guest execution or full Setup proof.
use super::*;
use serde_json::{Value, json};
use tobkiri_canon::Digest;
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};

#[path = "original_grouped_catalog_fixture_tests.rs"]
mod grouped_fixture;
#[path = "original_manifest_expected_index_tests.rs"]
mod manifest_expected_index;
#[path = "original_native_bundled_catalog_tests.rs"]
mod native_owned_fixture;
use native_bundled_catalog::NativeBundleError;

struct Portable;
impl NativeSetupLease for Portable {
    fn validate(&self) -> std::result::Result<(), GateError> {
        Ok(())
    }
    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"catalog-reader-test-not-app-admission")
    }
}
struct Source {
    root: PathBuf,
    development: bool,
}
impl OriginalAuthorityOwner for Source {
    fn with_original_user_data<R>(&self, operation: impl FnOnce(&Path) -> R) -> Result<R> {
        Ok(operation(&self.root))
    }
    fn check_original_owner(&self) -> Result<()> {
        Ok(())
    }
}
impl crate::BootstrapReviewOwner for Source {
    fn with_original_review_user_data<R>(&self, operation: impl FnOnce(&Path) -> R) -> Result<R> {
        Ok(operation(&self.root))
    }
    fn with_original_catalog_source<R>(
        &self,
        operation: impl for<'a> FnOnce(crate::BootstrapCatalogSource<'a>) -> R,
    ) -> Result<R> {
        Ok(operation(crate::BootstrapCatalogSource {
            runtime: &self.root,
            environment: if self.development {
                "development"
            } else {
                "production"
            },
            configured_app: self.development.then_some(self.root.as_path()),
        }))
    }
}
fn with_source(
    development: bool,
    run: impl FnOnce(
        &Source,
        &NativeSetupInvocation,
        &Arc<dyn AllocationBudget>,
        &mut CatalogIo,
        &Arc<CleanupState>,
    ),
) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("runtime");
    fs::create_dir_all(&root).unwrap();
    let source = Source { root, development };
    with_catalog_source(&source, run);
    assert!(!source.root.join("profiles").exists());
}

fn with_catalog_source(
    source: &Source,
    run: impl FnOnce(
        &Source,
        &NativeSetupInvocation,
        &Arc<dyn AllocationBudget>,
        &mut CatalogIo,
        &Arc<CleanupState>,
    ),
) {
    let control = CoreControl::default();
    let account = CapacityLedger::new()
        .native_setup_account(&control, || Ok(Arc::new(Portable)))
        .unwrap();
    let invocation = account.begin().unwrap();
    let engine = tobkiri_wasm::WasmEngine::new_with_control(&control).unwrap();
    let store = engine.native_setup_store(invocation.clone(), ()).unwrap();
    let budget = store.allocation_owners().graph().clone();
    let cancellation = store.cancellation().clone();
    let cleanup = Arc::new(CleanupState::new(
        control
            .reserve(tobkiri_gate::ControlKind::Context, 4096)
            .unwrap(),
    ));
    let mut io = CatalogIo::new(
        source,
        &invocation,
        &cancellation,
        cleanup.clone(),
        &source.root,
        &budget,
    )
    .unwrap();
    run(source, &invocation, &budget, &mut io, &cleanup);
    assert!(cleanup.receipt().verified());
    drop((io, cleanup, budget, store, cancellation, invocation, engine));
    tobkiri_wasm::reap_allocation_owners().unwrap();
    let remaining = account.snapshot().unwrap();
    assert_eq!((remaining.charged_bytes, remaining.reservations), (0, 0));
}
fn packet(
    invocation: &NativeSetupInvocation,
    budget: &Arc<dyn AllocationBudget>,
    operation: &str,
    steps: Value,
    args: Value,
) -> CoreValue {
    let scope = invocation.provenance();
    let bytes = serde_json::to_vec(&json!({"format":"io.tobkiri.native-catalog-request.v1", "scope":[format!("{:x}",scope.account_generation),format!("{:x}",scope.invocation),"1","1"], "target":{"binding":"resolved_module_fixture","steps":steps}, "operation":operation,"args":args})).unwrap();
    CoreValue::parse_guest(&bytes, budget).unwrap()
}
fn call(
    io: &mut CatalogIo,
    source: &Source,
    invocation: &NativeSetupInvocation,
    budget: &Arc<dyn AllocationBudget>,
    operation: &str,
    steps: Value,
    args: Value,
) -> Value {
    let output = io
        .inspect(
            source,
            invocation,
            &packet(invocation, budget, operation, steps, args),
            budget,
        )
        .unwrap();
    assert!(io.cleanup.receipt().verified());
    serde_json::from_slice::<Value>(output.as_bytes()).unwrap()["result"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn resolver_hashes_the_second_physical_lock_after_a_new_bundle_selection() {
    for development in [false, true] {
        with_source(development, |source, invocation, _, io, cleanup| {
            let bundle = if development {
                let root = source.root.join("bundled/dev-defaults");
                fs::create_dir_all(root.join("platform-artifacts")).unwrap();
                root.join("v4")
            } else {
                source.root.join("ecosystem/defaultspack/v4")
            };
            fs::create_dir_all(&bundle).unwrap();
            if development {
                assert!(io.select_development(source, invocation).unwrap());
            } else {
                assert!(!io.select_development(source, invocation).unwrap());
                io.select_packaged(&bundle).unwrap();
            }
            let path = bundle.join("bundle.lock.json");
            assert!(matches!(
                io.resolver_lock_digest(source, invocation).unwrap_err().cause,
                Some(OriginalAuthorityCause::Io(error))
                    if error.errno == Some(libc::ENOENT) && error.filename.as_deref() == path.to_str()
            ));
            let first = br#"{"entries":[]}"#;
            fs::write(&path, first).unwrap();
            assert_eq!(
                io.resolver_lock_digest(source, invocation).unwrap(),
                Digest::hash(first)
            );
            let second = b"{\"entries\":[]}\n";
            fs::write(&path, second).unwrap();
            assert_eq!(
                io.resolver_lock_digest(source, invocation).unwrap(),
                Digest::hash(second)
            );
            assert!(cleanup.receipt().verified());
        });
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pack_resolver_lock_only_rereads_the_completed_loaders_fixed_occurrence() {
    for case in ["reread", "symlink", "missing", "read-error"] {
        with_source(false, |source, invocation, budget, io, cleanup| {
            let bundle = source.root.join("ecosystem/defaultspack/v4");
            fs::create_dir_all(&bundle).unwrap();
            let path = bundle.join("bundle.lock.json");
            fs::write(&path, br#"{"entries":[]}"#).unwrap();
            io.select_packaged(&bundle).unwrap();
            io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
                .unwrap();
            let lock = json!([["join", "bundle.lock.json"]]);
            let inspect = |io: &mut CatalogIo, operation: &str, steps: Value, args: Value| {
                io.inspect_pack_resolve(
                    source,
                    invocation,
                    &packet(invocation, budget, operation, steps, args),
                    budget,
                )
            };
            let result = |io: &mut CatalogIo, operation: &str| {
                let output = inspect(io, operation, lock.clone(), json!([])).unwrap();
                assert!(cleanup.receipt().verified());
                serde_json::from_slice::<Value>(output.as_bytes()).unwrap()["result"].clone()
            };
            assert!(io.begin_pack_resolve("fixture-profile").is_err());
            assert!(inspect(io, "is-symlink", lock.clone(), json!([])).is_err());
            for (operation, steps, args) in [
                (
                    "root",
                    json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
                    json!([]),
                ),
                ("is-symlink", json!([]), json!([])),
                ("resolve", json!([]), json!([true])),
                ("is-symlink", lock.clone(), json!([])),
                ("read-bytes", lock.clone(), json!([])),
                (
                    "is-dir",
                    json!([["parent", ""], ["join", "platform-artifacts"]]),
                    json!([]),
                ),
            ] {
                call(io, source, invocation, budget, operation, steps, args);
            }
            assert!(io.completed());
            assert!(io.select_packaged(&source.root).is_err());
            if case == "reread" {
                fs::write(&path, b"new resolver bytes").unwrap();
            } else if matches!(case, "symlink" | "missing") {
                let moved = bundle.join("old-lock.json");
                fs::rename(&path, &moved).unwrap();
                if case == "symlink" {
                    std::os::unix::fs::symlink(&moved, &path).unwrap();
                }
            }
            io.begin_pack_resolve("fixture-profile").unwrap();
            assert!(io.begin_pack_resolve("fixture-profile").is_err());
            assert!(inspect(io, "read-bytes", lock.clone(), json!([])).is_err());
            assert!(inspect(io, "is-symlink", lock.clone(), json!([false])).is_err());
            let request = packet(invocation, budget, "is-symlink", lock.clone(), json!([]));
            let request: Value =
                serde_json::from_slice(request.encode_guest(budget).unwrap().as_bytes()).unwrap();
            for (field, replacement) in [
                ("scope", json!(["0", "0", "1", "1"])),
                (
                    "target",
                    json!({"binding": "different_loader", "steps": lock.clone()}),
                ),
            ] {
                let mut forged = request.clone();
                forged[field] = replacement;
                let forged =
                    CoreValue::parse_guest(&serde_json::to_vec(&forged).unwrap(), budget).unwrap();
                assert!(
                    io.inspect_pack_resolve(source, invocation, &forged, budget)
                        .is_err()
                );
            }
            assert!(
                inspect(io, "is-symlink", json!([["join", "other.json"]]), json!([]),).is_err()
            );
            assert!(
                inspect(
                    io,
                    "is-symlink",
                    json!([["join", "./bundle.lock.json"]]),
                    json!([]),
                )
                .is_err()
            );
            assert!(
                inspect(
                    io,
                    "is-symlink",
                    json!([["join", "."], ["join", "bundle.lock.json"]]),
                    json!([]),
                )
                .is_err()
            );
            assert_eq!(result(io, "is-symlink")["value"], case == "symlink");
            assert!(inspect(io, "is-symlink", lock.clone(), json!([])).is_err());
            if case == "symlink" {
                assert!(inspect(io, "is-file", lock.clone(), json!([])).is_err());
            } else {
                assert_eq!(result(io, "is-file")["value"], case != "missing");
            }
            assert!(inspect(io, "is-file", lock.clone(), json!([])).is_err());
            assert!(!io.pack_resolve_lock_completed());
            if case == "reread" {
                assert_eq!(
                    result(io, "read-bytes")["value"],
                    "bmV3IHJlc29sdmVyIGJ5dGVz"
                );
            } else if case == "read-error" {
                let moved = bundle.join("old-lock.json");
                fs::rename(&path, &moved).unwrap();
                let error = inspect(io, "read-bytes", lock.clone(), json!([])).unwrap_err();
                let error = error.downcast_ref::<OriginalAuthorityError>().unwrap();
                assert!(matches!(
                    &error.cause,
                    Some(OriginalAuthorityCause::Io(error))
                        if error.errno == Some(libc::ENOENT)
                            && error.filename.as_deref() == io.selected.join("bundle.lock.json").to_str()
                ));
                assert_eq!(
                    io.error_graph(error, budget)
                        .unwrap()
                        .code()
                        .as_str()
                        .unwrap(),
                    "file-not-found-error",
                );
                fs::rename(moved, &path).unwrap();
            }
            assert!(inspect(io, "read-bytes", lock.clone(), json!([])).is_err());
            assert!(io.begin_pack_resolve("fixture-profile").is_err());
            assert_eq!(io.pack_resolve_lock_completed(), case == "reread");
            assert!(cleanup.receipt().verified());
        });
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pack_resolver_checks_selected_shell_path_then_tree_type() {
    for case in [
        "present",
        "missing",
        "sibling-link",
        "outside-link",
        "file",
        "parent-replaced",
        "leaf-symlink",
        "leaf-missing",
        "regular-leaf",
        "entrypoint-missing",
        "entrypoint-symlink",
        "entrypoint-parent-replaced",
        "directory-replaced-before-list",
        "directory-missing-before-list",
        "listed-directory-replaced",
        "listed-child-missing",
        "listed-child-symlink",
        "symlink-at-tree-entry",
        "missing-at-tree-entry",
        "symlink-before-type",
        "nested-variant",
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        "search-only-root",
        "root-replaced-before-leaf",
        "root-symlink-after-leaf",
    ] {
        with_source(false, |source, invocation, budget, io, cleanup| {
            let parent = source.root.join("ecosystem/defaultspack");
            let bundle = parent.join("v4");
            fs::create_dir_all(&bundle).unwrap();
            let parent = parent.canonicalize().unwrap();
            let artifact = parent.join("platform-artifacts");
            fs::create_dir(&artifact).unwrap();
            let selected_path = if case == "nested-variant" {
                "nested/Tobkiri.app"
            } else {
                "Tobkiri.app"
            };
            let leaf = artifact.join(selected_path);
            let platform = if case == "regular-leaf" {
                "linux"
            } else {
                "macos"
            };
            let entry_relative = if case == "regular-leaf" {
                selected_path.to_owned()
            } else {
                format!("{selected_path}/Contents/Info.plist")
            };
            if case == "leaf-symlink" {
                std::os::unix::fs::symlink("../different-leaf", &leaf).unwrap();
            } else if case == "regular-leaf" {
                fs::write(&leaf, b"Shell fixture").unwrap();
            } else if case != "leaf-missing" {
                fs::create_dir_all(&leaf).unwrap();
            }
            let inputs = [
                (
                    "profile.json",
                    "profile",
                    json!({"profile_id":"fixture-profile","shell":{
                        "provider_id":"fixture-shell","pack_id":"fixture-pack","contract_id":"fixture-contract",
                        "platform":platform,"architecture":"arm64"
                    }}),
                ),
                (
                    "shell.json",
                    "shell",
                    json!({
                        "provider_id":"fixture-shell","pack_id":"fixture-pack","contract_id":"fixture-contract",
                        "availability":"verified","launch":{"variants":[
                            {"platform":"macos","architecture":"x86_64","relative_path":"Different.app"},
                            {"platform":platform,"architecture":"arm64","relative_path":selected_path,"entrypoint":entry_relative}
                        ]}
                    }),
                ),
            ];
            let entries = inputs.each_ref().map(|(name, kind, data)| {
                let bytes = serde_json::to_vec(data).unwrap();
                fs::write(bundle.join(name), &bytes).unwrap();
                json!({"path":name,"kind":kind,"digest":Digest::hash(&bytes).as_str()})
            });
            fs::write(
                bundle.join("bundle.lock.json"),
                serde_json::to_vec(&json!({"entries":entries})).unwrap(),
            )
            .unwrap();
            io.select_packaged(&bundle).unwrap();
            io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
                .unwrap();
            let original = json!([["parent", ""], ["join", "platform-artifacts"]]);
            let resolved = json!([["shell-resolved-root", ""]]);
            let lock = json!([["join", "bundle.lock.json"]]);
            let sequence = [
                ("is-symlink", lock.clone(), json!([])),
                ("is-file", lock.clone(), json!([])),
                ("read-bytes", lock.clone(), json!([])),
            ];
            for (operation, steps, args) in [
                (
                    "root",
                    json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
                    json!([]),
                ),
                ("is-symlink", json!([]), json!([])),
                ("resolve", json!([]), json!([true])),
                ("is-symlink", lock.clone(), json!([])),
                ("read-bytes", lock, json!([])),
            ] {
                call(io, source, invocation, budget, operation, steps, args);
            }
            for (name, _, _) in inputs {
                let path = json!([["join", name]]);
                call(
                    io,
                    source,
                    invocation,
                    budget,
                    "resolve",
                    path.clone(),
                    json!([true]),
                );
                call(
                    io,
                    source,
                    invocation,
                    budget,
                    "is-symlink",
                    path.clone(),
                    json!([]),
                );
                call(
                    io,
                    source,
                    invocation,
                    budget,
                    "read-bytes",
                    path,
                    json!([]),
                );
            }
            call(
                io,
                source,
                invocation,
                budget,
                "is-dir",
                original.clone(),
                json!([]),
            );
            call(
                io,
                source,
                invocation,
                budget,
                "resolve",
                original.clone(),
                json!([true]),
            );
            let inspect = |io: &mut CatalogIo, operation: &str, steps: Value, args: Value| {
                io.inspect_pack_resolve(
                    source,
                    invocation,
                    &packet(invocation, budget, operation, steps, args),
                    budget,
                )
                .map(|value| {
                    let receipt = cleanup.receipt();
                    assert_eq!(receipt.open_files, usize::from(io.shell_file.is_some()));
                    assert_eq!(receipt.open_connections, 0);
                    assert!(!receipt.uncertain);
                    serde_json::from_slice::<Value>(value.as_bytes()).unwrap()["result"].clone()
                })
            };
            if matches!(
                case,
                "missing" | "sibling-link" | "outside-link" | "file" | "parent-replaced"
            ) {
                fs::rename(&artifact, parent.join("parked")).unwrap();
                match case {
                    "sibling-link" => std::os::unix::fs::symlink("parked", &artifact).unwrap(),
                    "outside-link" => {
                        std::os::unix::fs::symlink("../out-of-scope", &artifact).unwrap()
                    }
                    "file" => fs::write(&artifact, b"replaced directory").unwrap(),
                    _ => {}
                }
            }
            io.begin_pack_resolve("fixture-profile").unwrap();
            assert!(inspect(io, "resolve", original.clone(), json!([true])).is_err());
            for (operation, steps, args) in sequence {
                inspect(io, operation, steps, args).unwrap();
            }
            if case == "parent-replaced" {
                fs::rename(&parent, parent.with_file_name("replaced-parent")).unwrap();
                fs::create_dir_all(&artifact).unwrap();
            }
            assert!(inspect(io, "resolve", original.clone(), json!([false])).is_err());
            assert!(inspect(io, "resolve", resolved.clone(), json!([true])).is_err());
            assert!(inspect(io, "is-symlink", original.clone(), json!([])).is_err());
            let path = inspect(io, "resolve", original.clone(), json!([true]));
            if matches!(case, "missing" | "outside-link" | "parent-replaced") {
                let error = path.unwrap_err();
                let error = error.downcast_ref::<OriginalAuthorityError>().unwrap();
                if case == "missing" {
                    assert!(
                        matches!(&error.cause, Some(OriginalAuthorityCause::Io(error))
                        if error.errno == Some(libc::ENOENT)
                        && error.filename.as_deref() == artifact.to_str())
                    );
                } else {
                    assert!(matches!(
                        &error.cause,
                        Some(OriginalAuthorityCause::SourceUnavailable)
                    ));
                }
                assert!(inspect(io, "resolve", original, json!([true])).is_err());
                assert!(!io.pack_resolve_shell_tree_completed());
                return;
            }
            let expected = if case == "sibling-link" {
                parent.join("parked")
            } else {
                artifact.clone()
            };
            let path = path.unwrap();
            assert_eq!(path["steps"], resolved);
            assert_eq!(path["value"], expected.to_str().unwrap());
            assert!(inspect(io, "is-dir", resolved.clone(), json!([])).is_err());
            let directory_cases = [
                "present",
                "search-only-root",
                "directory-replaced-before-list",
                "directory-missing-before-list",
                "listed-directory-replaced",
                "listed-child-missing",
                "listed-child-symlink",
                "entrypoint-missing",
                "entrypoint-symlink",
                "entrypoint-parent-replaced",
            ];
            assert_eq!(
                inspect(io, "is-symlink", original, json!([])).unwrap()["value"],
                case == "sibling-link",
            );
            if case == "sibling-link" {
                assert!(inspect(io, "is-dir", resolved, json!([])).is_err());
                return;
            }
            assert_eq!(
                inspect(io, "is-dir", resolved.clone(), json!([])).unwrap()["value"],
                case != "file",
            );
            assert!(inspect(io, "is-dir", resolved.clone(), json!([])).is_err());
            let selected = json!([["shell-resolved-root", ""], ["join", selected_path]]);
            let selected_parent = json!([
                ["shell-resolved-root", ""],
                ["join", selected_path],
                ["parent", ""],
            ]);
            assert!(inspect(io, "is-symlink", resolved.clone(), json!([])).is_err());
            assert!(inspect(io, "is-symlink", selected_parent.clone(), json!([])).is_err());
            for wrong in ["Different.app", "./Tobkiri.app", "../Tobkiri.app"] {
                assert!(
                    inspect(
                        io,
                        "is-symlink",
                        json!([["shell-resolved-root", ""], ["join", wrong]]),
                        json!([]),
                    )
                    .is_err()
                );
            }
            if case == "root-replaced-before-leaf" {
                fs::rename(&artifact, parent.join("parked")).unwrap();
                fs::create_dir(&artifact).unwrap();
                assert!(inspect(io, "is-symlink", selected.clone(), json!([])).is_err());
            } else if matches!(case, "file" | "nested-variant") {
                assert!(inspect(io, "is-symlink", selected.clone(), json!([])).is_err());
            } else {
                // Mutating a source document after the loader returned does not
                // change the authorized occurrence or trigger another read.
                fs::write(bundle.join("shell.json"), br#"{}"#).unwrap();
                let permissions = fs::metadata(&artifact).unwrap().permissions();
                if case == "search-only-root" {
                    fs::set_permissions(&artifact, fs::Permissions::from_mode(0o111)).unwrap();
                    assert!(fs::symlink_metadata(&leaf).is_ok());
                }
                let result = inspect(io, "is-symlink", selected.clone(), json!([]));
                if case == "search-only-root" {
                    fs::set_permissions(&artifact, permissions).unwrap();
                }
                assert_eq!(result.unwrap()["value"], case == "leaf-symlink");
                if case == "leaf-symlink" {
                    assert!(inspect(io, "is-symlink", selected_parent, json!([])).is_err());
                } else {
                    if case == "root-symlink-after-leaf" {
                        fs::rename(&artifact, parent.join("parked")).unwrap();
                        std::os::unix::fs::symlink("parked", &artifact).unwrap();
                    }
                    assert!(inspect(io, "is-symlink", resolved.clone(), json!([])).is_err());
                    assert_eq!(
                        inspect(io, "is-symlink", selected_parent, json!([])).unwrap()["value"],
                        case == "root-symlink-after-leaf",
                    );
                    assert!(!io.pack_resolve_shell_tree_completed());
                    assert!(inspect(io, "is-file", selected.clone(), json!([])).is_err());
                    if matches!(case, "symlink-at-tree-entry" | "missing-at-tree-entry") {
                        fs::rename(&leaf, artifact.join("parked-leaf")).unwrap();
                        if case == "symlink-at-tree-entry" {
                            std::os::unix::fs::symlink("parked-leaf", &leaf).unwrap();
                        }
                    }
                    if case == "root-symlink-after-leaf" {
                        assert!(inspect(io, "is-symlink", selected.clone(), json!([])).is_err());
                    } else {
                        assert_eq!(
                            inspect(io, "is-symlink", selected.clone(), json!([])).unwrap()["value"],
                            case == "symlink-at-tree-entry",
                        );
                    }
                    if case == "symlink-before-type" {
                        fs::rename(&leaf, artifact.join("parked-leaf")).unwrap();
                        std::os::unix::fs::symlink("parked-leaf", &leaf).unwrap();
                    }
                    let file = inspect(io, "is-file", selected.clone(), json!([]));
                    if matches!(
                        case,
                        "root-symlink-after-leaf" | "symlink-at-tree-entry" | "symlink-before-type"
                    ) {
                        assert!(file.is_err());
                    } else {
                        assert_eq!(file.unwrap()["value"], case == "regular-leaf");
                    }
                    let directory = inspect(io, "is-dir", selected.clone(), json!([]));
                    if directory_cases.contains(&case)
                        || matches!(case, "leaf-missing" | "missing-at-tree-entry")
                    {
                        assert_eq!(directory.unwrap()["value"], directory_cases.contains(&case),);
                    } else {
                        assert!(directory.is_err());
                    }
                }
            }
            if directory_cases.contains(&case) {
                assert!(!io.pack_resolve_shell_tree_completed());
                assert!(inspect(io, "iterdir", resolved.clone(), json!([])).is_err());
                for name in ["z.txt", "ä.txt", "a.txt"] {
                    fs::write(leaf.join(name), name.as_bytes()).unwrap();
                }
                fs::create_dir_all(leaf.join("Contents/Empty")).unwrap();
                fs::write(leaf.join("Contents/Info.plist"), b"plist bytes").unwrap();
                let names: Vec<_> = fs::read_dir(&leaf)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                if matches!(
                    case,
                    "directory-replaced-before-list" | "directory-missing-before-list"
                ) {
                    fs::rename(&leaf, artifact.join("old-leaf")).unwrap();
                    if case == "directory-replaced-before-list" {
                        fs::create_dir(&leaf).unwrap();
                    }
                }
                let result = inspect(io, "iterdir", selected.clone(), json!([]));
                match case {
                    "directory-replaced-before-list" => assert!(result.is_err()),
                    "directory-missing-before-list" => {
                        let error = result.unwrap_err();
                        let error = error.downcast_ref::<OriginalAuthorityError>().unwrap();
                        assert!(
                            matches!(&error.cause, Some(OriginalAuthorityCause::Io(error))
                            if error.errno == Some(libc::ENOENT)
                            && error.filename.as_deref() == leaf.to_str())
                        );
                    }
                    _ => assert_eq!(
                        result.unwrap(),
                        json!({"kind":"shell-directory","value":names})
                    ),
                }
                assert!(inspect(io, "iterdir", selected.clone(), json!([])).is_err());
                let nested = |parts: &[&str]| {
                    let mut steps = selected.as_array().unwrap().clone();
                    steps.extend(parts.iter().map(|part| json!(["join", part])));
                    Value::Array(steps)
                };
                let contents = nested(&["Contents"]);
                let flag = |io: &mut CatalogIo, operation: &str, target: Value| {
                    inspect(io, operation, target, json!([])).unwrap()["value"]
                        .as_bool()
                        .unwrap()
                };
                if matches!(
                    case,
                    "present"
                        | "search-only-root"
                        | "listed-directory-replaced"
                        | "listed-child-missing"
                        | "listed-child-symlink"
                        | "entrypoint-missing"
                        | "entrypoint-symlink"
                        | "entrypoint-parent-replaced"
                ) {
                    assert!(!io.pack_resolve_shell_tree_completed());
                    assert!(inspect(io, "is-symlink", nested(&["a.txt"]), json!([])).is_err());
                    assert!(inspect(io, "is-symlink", nested(&["unlisted"]), json!([])).is_err());
                    assert!(
                        inspect(
                            io,
                            "is-symlink",
                            nested(&["Contents", "Info.plist"]),
                            json!([])
                        )
                        .is_err()
                    );
                    assert!(!flag(io, "is-symlink", contents.clone()));
                    assert!(!flag(io, "is-file", contents.clone()));
                    assert!(flag(io, "is-dir", contents.clone()));
                    let listed = inspect(io, "iterdir", contents.clone(), json!([])).unwrap();
                    assert_eq!(listed["value"].as_array().unwrap().len(), 2);
                    let empty = nested(&["Contents", "Empty"]);
                    if case == "listed-directory-replaced" {
                        fs::rename(leaf.join("Contents"), leaf.join("Prior")).unwrap();
                        fs::create_dir_all(leaf.join("Contents/Empty")).unwrap();
                        assert!(inspect(io, "is-symlink", empty, json!([])).is_err());
                    } else if case == "listed-child-missing" {
                        fs::remove_dir(leaf.join("Contents/Empty")).unwrap();
                        assert!(!flag(io, "is-symlink", empty.clone()));
                        assert!(!flag(io, "is-file", empty.clone()));
                        assert!(!flag(io, "is-dir", empty));
                    } else if case == "listed-child-symlink" {
                        fs::remove_dir(leaf.join("Contents/Empty")).unwrap();
                        std::os::unix::fs::symlink("Info.plist", leaf.join("Contents/Empty"))
                            .unwrap();
                        assert!(flag(io, "is-symlink", empty));
                    } else {
                        assert!(!flag(io, "is-symlink", empty.clone()));
                        assert!(!flag(io, "is-file", empty.clone()));
                        assert!(flag(io, "is-dir", empty.clone()));
                        assert_eq!(
                            inspect(io, "iterdir", empty, json!([])).unwrap()["value"],
                            json!([])
                        );
                        let mut prior_fd = None;
                        for (parts, bytes) in [
                            (&["Contents", "Info.plist"][..], b"plist bytes".as_slice()),
                            (&["a.txt"][..], b"a.txt".as_slice()),
                            (&["z.txt"][..], b"z.txt".as_slice()),
                            (&["ä.txt"][..], "ä.txt".as_bytes()),
                        ] {
                            let path = nested(parts);
                            assert!(!flag(io, "is-symlink", path.clone()));
                            assert!(flag(io, "is-file", path.clone()));
                            let fd = shell_fd_steps(&path);
                            inspect(io, "open", path, json!([libc::O_RDONLY | libc::O_NOFOLLOW]))
                                .unwrap();
                            if let Some(previous) = prior_fd {
                                assert!(inspect(io, "close", previous, json!([])).is_err());
                            }
                            inspect(io, "seek", fd.clone(), json!([0, libc::SEEK_CUR])).unwrap();
                            let before = inspect(io, "fstat", fd.clone(), json!([])).unwrap();
                            let read = inspect(io, "read", fd.clone(), json!([8192])).unwrap();
                            assert_eq!(
                                read["value"],
                                base64::engine::general_purpose::STANDARD.encode(bytes)
                            );
                            assert_eq!(
                                inspect(io, "read", fd.clone(), json!([8192])).unwrap()["value"],
                                ""
                            );
                            assert_eq!(
                                inspect(io, "fstat", fd.clone(), json!([])).unwrap(),
                                before
                            );
                            inspect(io, "close", fd.clone(), json!([])).unwrap();
                            prior_fd = Some(fd);
                        }
                    }
                }
            }
            if case == "regular-leaf" {
                let fd = shell_fd_steps(&selected);
                let flags = json!([libc::O_RDONLY | libc::O_NOFOLLOW]);
                assert!(!io.pack_resolve_shell_tree_completed());
                assert!(inspect(io, "open", fd.clone(), flags.clone()).is_err());
                assert!(inspect(io, "open", selected.clone(), json!([libc::O_WRONLY])).is_err());
                let result = inspect(io, "open", selected.clone(), flags.clone()).unwrap();
                assert_eq!(result["kind"], "fd");
                assert!(inspect(io, "open", selected.clone(), flags).is_err());
                assert!(inspect(io, "fstat", fd.clone(), json!([])).is_err());
                assert!(inspect(io, "seek", fd.clone(), json!([1, libc::SEEK_CUR])).is_err());
                assert_eq!(
                    inspect(io, "seek", fd.clone(), json!([0, libc::SEEK_CUR])).unwrap(),
                    json!({"kind":"int","value":0})
                );
                let before = inspect(io, "fstat", fd.clone(), json!([])).unwrap();
                assert_eq!(before["st_size"], fs::metadata(&leaf).unwrap().len());
                assert!(inspect(io, "read", fd.clone(), json!([1_048_577])).is_err());
                let bytes = fs::read(&leaf).unwrap();
                // A rename followed by replacement must leave the held file's
                // contents, identity and eventual close on the original inode.
                fs::rename(&leaf, artifact.join("old-leaf")).unwrap();
                fs::write(&leaf, b"replacement").unwrap();
                assert_eq!(
                    inspect(io, "read", fd.clone(), json!([1_048_576])).unwrap(),
                    json!({"kind":"bytes","value":base64::engine::general_purpose::STANDARD.encode(bytes)})
                );
                assert_eq!(
                    inspect(io, "read", fd.clone(), json!([8192])).unwrap(),
                    json!({"kind":"bytes","value":""})
                );
                let after = inspect(io, "fstat", fd.clone(), json!([])).unwrap();
                assert_eq!(before, after);
                assert_eq!(
                    inspect(io, "close", fd.clone(), json!([])).unwrap(),
                    json!({"kind":"unit"})
                );
                assert!(inspect(io, "close", fd, json!([])).is_err());
                assert!(cleanup.receipt().verified());
            }
            assert_eq!(
                io.pack_resolve_shell_tree_completed(),
                matches!(
                    case,
                    "present"
                        | "regular-leaf"
                        | "search-only-root"
                        | "entrypoint-missing"
                        | "entrypoint-symlink"
                        | "entrypoint-parent-replaced"
                )
            );
            assert!(inspect(io, "is-symlink", selected.clone(), json!([])).is_err());
            if !io.pack_resolve_shell_tree_completed() {
                return;
            }
            let entry = json!([["shell-resolved-root", ""], ["join", entry_relative]]);
            let entry_path = artifact.join(&entry_relative);
            assert!(inspect(io, "resolve", entry.clone(), json!([false])).is_err());
            assert!(
                inspect(
                    io,
                    "resolve",
                    json!([["shell-resolved-root", ""], ["join", "other"]]),
                    json!([true])
                )
                .is_err()
            );
            if case == "entrypoint-missing" {
                fs::remove_file(&entry_path).unwrap();
                let error = inspect(io, "resolve", entry.clone(), json!([true])).unwrap_err();
                let original = error.downcast_ref::<OriginalAuthorityError>().unwrap();
                assert!(
                    matches!(&original.cause, Some(OriginalAuthorityCause::Io(error))
                    if error.errno == Some(libc::ENOENT)
                    && error.filename.as_deref() == entry_path.to_str())
                );
                assert!(inspect(io, "resolve", entry, json!([true])).is_err());
                return;
            }
            let mut pe = [0_u8; 152];
            pe[..2].copy_from_slice(b"MZ");
            pe[60..64].copy_from_slice(&128_u32.to_le_bytes());
            pe[128..132].copy_from_slice(b"PE\0\0");
            let payload = if case == "regular-leaf" {
                pe.as_slice()
            } else {
                b"fresh bytes after tree close"
            };
            let expected_path = if case == "entrypoint-symlink" {
                let target = entry_path.with_file_name("Prior.plist");
                fs::rename(&entry_path, &target).unwrap();
                std::os::unix::fs::symlink("Prior.plist", &entry_path).unwrap();
                target
            } else {
                if case == "regular-leaf" {
                    fs::rename(artifact.join("old-leaf"), &entry_path).unwrap();
                }
                fs::write(&entry_path, payload).unwrap();
                entry_path.clone()
            };
            let resolved_entry = inspect(io, "resolve", entry.clone(), json!([true])).unwrap();
            assert_eq!(resolved_entry["value"], expected_path.to_str().unwrap());
            assert_eq!(resolved_entry["steps"], entry);
            assert!(inspect(io, "is-symlink", entry.clone(), json!([])).is_err());
            let resolved_artifact =
                inspect(io, "resolve", selected.clone(), json!([true])).unwrap();
            assert_eq!(resolved_artifact["value"], leaf.to_str().unwrap());
            assert_eq!(resolved_artifact["steps"], selected);
            if case == "entrypoint-parent-replaced" {
                fs::rename(leaf.join("Contents"), leaf.join("Prior")).unwrap();
                fs::create_dir(leaf.join("Contents")).unwrap();
                fs::write(&entry_path, payload).unwrap();
                assert!(inspect(io, "is-symlink", entry, json!([])).is_err());
                return;
            }
            assert_eq!(
                inspect(io, "is-symlink", entry.clone(), json!([])).unwrap()["value"],
                case == "entrypoint-symlink"
            );
            if case == "entrypoint-symlink" {
                assert!(inspect(io, "is-file", entry, json!([])).is_err());
                return;
            }
            assert_eq!(
                inspect(io, "is-file", entry.clone(), json!([])).unwrap()["value"],
                true
            );
            let mut fd = shell_fd_steps(&entry);
            fd[0][0] = json!("shell-entrypoint-file");
            inspect(
                io,
                "open",
                entry.clone(),
                json!([libc::O_RDONLY | libc::O_NOFOLLOW]),
            )
            .unwrap();
            let mut tree_fd = fd.clone();
            tree_fd[0][0] = json!("shell-file");
            assert!(inspect(io, "close", tree_fd, json!([])).is_err());
            inspect(io, "seek", fd.clone(), json!([0, libc::SEEK_CUR])).unwrap();
            let before = inspect(io, "fstat", fd.clone(), json!([])).unwrap();
            let read = inspect(io, "read", fd.clone(), json!([8192])).unwrap();
            assert_eq!(
                read["value"],
                base64::engine::general_purpose::STANDARD.encode(payload)
            );
            assert_eq!(
                inspect(io, "read", fd.clone(), json!([8192])).unwrap()["value"],
                ""
            );
            assert_eq!(inspect(io, "fstat", fd.clone(), json!([])).unwrap(), before);
            inspect(io, "close", fd, json!([])).unwrap();
            assert!(!io.pack_resolve_shell_artifact_completed());
            let flags = json!([libc::O_RDONLY | libc::O_NOFOLLOW]);
            if platform == "macos" {
                let plist = json!([
                    ["shell-resolved-root", ""],
                    ["join", selected_path],
                    ["join", "Contents"],
                    ["join", "Info.plist"]
                ]);
                assert!(inspect(io, "open", entry.clone(), flags.clone()).is_err());
                assert!(inspect(io, "read-bytes", plist.clone(), json!([])).is_err());
                assert_eq!(
                    inspect(io, "is-symlink", plist.clone(), json!([])).unwrap()["value"],
                    false
                );
                assert_eq!(
                    inspect(io, "is-file", plist.clone(), json!([])).unwrap()["value"],
                    true
                );
                assert_eq!(
                    inspect(io, "read-bytes", plist, json!([])).unwrap()["value"],
                    base64::engine::general_purpose::STANDARD.encode(payload)
                );
            }
            inspect(io, "open", entry.clone(), flags).unwrap();
            let mut header = shell_fd_steps(&entry);
            header[0][0] = json!("shell-header-file");
            let mut wrong = header.clone();
            wrong[0][0] = json!("shell-entrypoint-file");
            assert!(inspect(io, "close", wrong, json!([])).is_err());
            let before = inspect(io, "fstat", header.clone(), json!([])).unwrap();
            assert!(inspect(io, "read", header.clone(), json!([65])).is_err());
            let prefix = inspect(io, "read", header.clone(), json!([64])).unwrap();
            assert_eq!(
                prefix["value"],
                base64::engine::general_purpose::STANDARD.encode(&payload[..payload.len().min(64)])
            );
            if case == "regular-leaf" {
                assert!(inspect(io, "seek", header.clone(), json!([64, libc::SEEK_SET])).is_err());
                assert!(inspect(io, "seek", header.clone(), json!([128, libc::SEEK_CUR])).is_err());
                assert_eq!(
                    inspect(io, "seek", header.clone(), json!([128, libc::SEEK_SET])).unwrap()["value"],
                    128
                );
                assert_eq!(
                    inspect(io, "read", header.clone(), json!([24])).unwrap()["value"],
                    base64::engine::general_purpose::STANDARD.encode(&payload[128..])
                );
            }
            assert_eq!(
                inspect(io, "fstat", header.clone(), json!([])).unwrap(),
                before
            );
            inspect(io, "close", header, json!([])).unwrap();
            assert!(io.pack_resolve_shell_artifact_completed());
            assert!(cleanup.receipt().verified());
        });
    }
}

fn shell_fd_steps(path: &Value) -> Value {
    let mut steps = vec![json!(["shell-file", ""])];
    steps.extend_from_slice(path.as_array().unwrap());
    Value::Array(steps)
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_pack_resolve_uses_replacement_profiles_and_releases_each_verified_occurrence() {
    enum Scenario {
        LegacyAndBundled,
        LegacyMissingLock,
        BundledReview,
        RegisteredSameId,
        RegisteredDifferentId,
        RegisteredMissingShell,
    }

    for scenario in [
        Scenario::LegacyAndBundled,
        Scenario::LegacyMissingLock,
        Scenario::BundledReview,
        Scenario::RegisteredSameId,
        Scenario::RegisteredDifferentId,
        Scenario::RegisteredMissingShell,
    ] {
        with_source(false, |source, invocation, budget, io, cleanup| {
            let parent = source.root.join("ecosystem/defaultspack");
            let bundle = parent.join("v4");
            let artifacts = parent.join("platform-artifacts");
            fs::create_dir_all(&bundle).unwrap();
            fs::create_dir(&artifacts).unwrap();
            let profile = |id, provider, architecture| {
                json!({
                    "profile_id":id,
                    "shell":{
                        "provider_id":provider, "pack_id":"shell", "contract_id":"fixture-contract",
                        "platform":"linux", "architecture":architecture,
                    },
                })
            };
            let variant = |architecture, name| {
                fs::write(artifacts.join(name), b"\x7fELF Shell fixture").unwrap();
                json!({"platform":"linux", "architecture":architecture, "relative_path":name, "entrypoint":name})
            };
            let definition = |provider, variants| {
                json!({
                    "provider_id":provider, "pack_id":"shell", "contract_id":"fixture-contract",
                    "availability":"verified", "launch":{"variants":variants},
                })
            };
            let projection_root = "profile_projections/fixture";
            let content = source.root.join(projection_root);
            fs::create_dir_all(&content).unwrap();
            fs::write(content.join("model.json"), b"{}").unwrap();
            let mut candidate = profile("fixture-profile", "fixture-shell", "x86_64");
            candidate["base"] = json!({"pack_id": "fixture-base"});
            candidate["packs"] = json!([]);
            candidate["content_projections"] = json!([{
                "projection_id": "fixture.model",
                "kind": "ui_projection",
                "artifact_root": projection_root,
            }]);
            let pinned_digest = Digest::hash(b"test artifact pin");
            let pack = |id, kind| {
                json!({
                    "pack": {"id": id, "kind": kind, "artifact_digest": pinned_digest.as_str()},
                    "requirements": {"pack_dependencies": {}},
                })
            };
            // The other ID has its own leaf so accidentally using either Profile
            // version from the first getter fails the physical path check.
            let documents = [
                (
                    "profile.json",
                    "profile",
                    profile("fixture-profile", "fixture-shell", "arm64"),
                ),
                (
                    "shell.json",
                    "shell",
                    definition(
                        "fixture-shell",
                        json!([
                            variant("arm64", "bundled"),
                            variant("x86_64", "replacement")
                        ]),
                    ),
                ),
                (
                    "other-profile.json",
                    "profile",
                    profile("other-profile", "other-shell", "arm64"),
                ),
                (
                    "other-shell.json",
                    "shell",
                    definition("other-shell", json!([variant("arm64", "other")])),
                ),
                ("sandbox.json", "pack", pack("sandbox", "normal_sandbox")),
                (
                    "extension.json",
                    "pack",
                    pack("extension", "host_extension"),
                ),
                (
                    "application.json",
                    "pack",
                    pack("application", "application"),
                ),
                ("shell-pack.json", "pack", pack("shell", "shell")),
                ("base-pack.json", "pack", pack("fixture-base", "base")),
                (
                    "base.json",
                    "base",
                    json!({"pack_id": "fixture-base", "dependencies": []}),
                ),
            ];
            let entries = documents.each_ref().map(|&(name, kind, ref document)| {
                let bytes = serde_json::to_vec(document).unwrap();
                fs::write(bundle.join(name), &bytes).unwrap();
                json!({"path":name, "kind":kind, "digest":Digest::hash(&bytes).as_str()})
            });
            let lock_path = bundle.join("bundle.lock.json");
            fs::write(
                &lock_path,
                serde_json::to_vec(&json!({"entries":entries})).unwrap(),
            )
            .unwrap();
            let profiles = CoreValue::parse_guest(
                &serde_json::to_vec(&json!([
                    ["fixture-profile", &candidate],
                    [
                        "recovery-only",
                        profile("recovery-only", "fixture-shell", "arm64")
                    ],
                ]))
                .unwrap(),
                budget,
            )
            .unwrap();
            let candidate = if matches!(scenario, Scenario::RegisteredMissingShell) {
                json!({"profile_id":"fixture-profile"})
            } else {
                candidate
            };
            let candidate =
                CoreValue::parse_guest(&serde_json::to_vec(&candidate).unwrap(), budget).unwrap();
            io.select_packaged(&bundle).unwrap();
            io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
                .unwrap();
            let legacy_scenario = matches!(
                scenario,
                Scenario::LegacyAndBundled | Scenario::LegacyMissingLock
            );
            if legacy_scenario {
                io.retain_recovery_pack_pins();
            } else {
                io.retain_review_pack_dependencies();
            }
            assert!(
                io.begin_legacy_pack_resolve("fixture-profile", &profiles)
                    .is_err()
            );
            assert!(
                io.begin_registered_pack_resolve("fixture-profile", &candidate)
                    .is_err()
            );
            let lock = json!([["join", "bundle.lock.json"]]);
            let original = json!([["parent", ""], ["join", "platform-artifacts"]]);
            let resolved = json!([["shell-resolved-root", ""]]);
            let load = |io: &mut CatalogIo, operation, steps, args| {
                call(io, source, invocation, budget, operation, steps, args)
            };
            load(
                io,
                "root",
                json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
                json!([]),
            );
            load(io, "is-symlink", json!([]), json!([]));
            load(io, "resolve", json!([]), json!([true]));
            load(io, "is-symlink", lock.clone(), json!([]));
            load(io, "read-bytes", lock.clone(), json!([]));
            for (name, _, _) in documents {
                let steps = json!([["join", name]]);
                load(io, "resolve", steps.clone(), json!([true]));
                load(io, "is-symlink", steps.clone(), json!([]));
                load(io, "read-bytes", steps, json!([]));
            }
            load(io, "is-dir", original.clone(), json!([]));
            load(io, "resolve", original.clone(), json!([true]));
            let op = io.operation(source, invocation, &io.cancellation).unwrap();
            assert!(io.resolved_review_profile(&op, "fixture-profile").is_err());
            for (id, is_provider) in [
                ("sandbox", true),
                ("extension", true),
                ("application", false),
                ("shell", false),
                ("missing", false),
            ] {
                assert_eq!(
                    io.bundled_review_provider_pin_matches(id, pinned_digest.as_str())
                        .unwrap(),
                    is_provider,
                );
            }
            assert!(
                !io.bundled_review_provider_pin_matches("sandbox", Digest::hash(b"wrong").as_str())
                    .unwrap()
            );
            let cancellation = io.cancellation.clone();
            let op = io.operation(source, invocation, &cancellation).unwrap();
            let parse_rows = |value: Value| {
                CoreValue::parse_guest(&serde_json::to_vec(&value).unwrap(), budget).unwrap()
            };
            if legacy_scenario {
                assert!(
                    io.record_registered_review_packs(&op, &parse_rows(json!([])))
                        .is_err()
                );
            }
            if matches!(scenario, Scenario::RegisteredSameId) {
                let row = |id, kind, digest: &Digest, dependency: &str| {
                    json!([id, {
                        "pack": {"id": id, "kind": kind, "artifact_digest": digest.as_str()},
                        "requirements": {"pack_dependencies": {(dependency): "*"}},
                    }, {}])
                };
                let first = Digest::hash(b"first signed revision");
                let second = Digest::hash(b"second signed revision");
                let delta = parse_rows(json!([
                    row("sandbox", "normal_sandbox", &first, "new-pack"),
                    row("new-pack", "normal_sandbox", &first, "shell"),
                ]));
                io.record_registered_review_packs(&op, &delta).unwrap();
                drop(delta);
                assert_eq!(
                    io.review_pack_digest("sandbox").unwrap(),
                    Some(first.as_str())
                );
                assert!(
                    io.bundled_review_provider_pin_matches("sandbox", first.as_str())
                        .unwrap()
                );
                assert!(
                    !io.bundled_review_provider_pin_matches("sandbox", pinned_digest.as_str())
                        .unwrap()
                );

                let changed = row("sandbox", "application", &second, "extension");
                let malformed = parse_rows(json!([&changed, ["invalid", {}, {}]]));
                assert!(io.record_registered_review_packs(&op, &malformed).is_err());
                assert_eq!(
                    io.review_pack_digest("sandbox").unwrap(),
                    Some(first.as_str())
                );

                io.record_registered_review_packs(&op, &parse_rows(json!([changed])))
                    .unwrap();
                assert_eq!(
                    io.review_pack_digest("sandbox").unwrap(),
                    Some(second.as_str())
                );
                assert_eq!(
                    io.review_pack_dependencies("sandbox")
                        .unwrap()
                        .get_index(0)
                        .unwrap()
                        .as_str(),
                    Some("extension")
                );
                assert!(
                    !io.bundled_review_provider_pin_matches("sandbox", second.as_str())
                        .unwrap()
                );
                assert_eq!(
                    io.review_pack_digest("new-pack").unwrap(),
                    Some(first.as_str())
                );
                assert_eq!(
                    io.review_pack_digest("shell").unwrap(),
                    Some(pinned_digest.as_str())
                );
                assert_eq!(
                    io.bundled_review_pack_digest("sandbox").unwrap(),
                    Some(pinned_digest.as_str())
                );
            }
            let inspect = |io: &mut CatalogIo, operation, steps, args| {
                io.inspect_pack_resolve(
                    source,
                    invocation,
                    &packet(invocation, budget, operation, steps, args),
                    budget,
                )
            };
            if matches!(scenario, Scenario::LegacyMissingLock) {
                io.begin_legacy_pack_resolve("fixture-profile", &profiles)
                    .unwrap();
                inspect(io, "is-symlink", lock.clone(), json!([])).unwrap();
                inspect(io, "is-file", lock.clone(), json!([])).unwrap();
                fs::remove_file(&lock_path).unwrap();
                assert!(inspect(io, "read-bytes", lock, json!([])).is_err());
                assert!(io.finish_legacy_pack_resolve().is_err());
                assert!(
                    io.begin_legacy_pack_resolve("fixture-profile", &profiles)
                        .is_err()
                );
                assert!(io.begin_pack_resolve("fixture-profile").is_err());
                return;
            }
            let occurrences: &[(&str, Option<&str>, bool)] = match scenario {
                Scenario::LegacyAndBundled => &[
                    ("fixture-profile", Some("replacement"), true),
                    ("recovery-only", Some("bundled"), true),
                    ("fixture-profile", Some("bundled"), false),
                ],
                Scenario::BundledReview => &[("fixture-profile", Some("bundled"), false)],
                Scenario::RegisteredSameId => &[("fixture-profile", Some("replacement"), false)],
                Scenario::RegisteredDifferentId => &[("other-profile", Some("other"), false)],
                Scenario::RegisteredMissingShell => &[("fixture-profile", None, false)],
                Scenario::LegacyMissingLock => unreachable!(),
            };
            for &(id, name, legacy) in occurrences {
                if matches!(scenario, Scenario::BundledReview) {
                    io.begin_pack_resolve(id).unwrap();
                } else if !legacy_scenario {
                    io.begin_registered_pack_resolve(id, &candidate).unwrap();
                } else if legacy {
                    io.begin_legacy_pack_resolve(id, &profiles).unwrap();
                } else {
                    io.begin_pack_resolve(id).unwrap();
                }
                let armed = matches!(scenario, Scenario::RegisteredSameId);
                let no_optional = parse_rows(json!([]));
                assert_eq!(
                    io.bind_setup_projections(&no_optional, &source.root)
                        .is_ok(),
                    armed
                );
                assert!(io.finish_legacy_pack_resolve().is_err());
                assert!(io.begin_legacy_pack_resolve(id, &profiles).is_err());
                assert!(io.begin_registered_pack_resolve(id, &candidate).is_err());
                assert!(inspect(io, "resolve-setup-projections", json!([]), json!([])).is_err());
                let step = |io: &mut CatalogIo, operation, steps, args| {
                    inspect(io, operation, steps, args).unwrap();
                };
                for operation in ["is-symlink", "is-file", "read-bytes"] {
                    step(io, operation, lock.clone(), json!([]));
                }
                step(io, "resolve", original.clone(), json!([true]));
                step(io, "is-symlink", original.clone(), json!([]));
                step(io, "is-dir", resolved.clone(), json!([]));
                for other in ["bundled", "replacement", "other"] {
                    if name != Some(other) {
                        assert!(
                            inspect(
                                io,
                                "is-symlink",
                                json!([["shell-resolved-root", ""], ["join", other]]),
                                json!([])
                            )
                            .is_err()
                        );
                    }
                }
                let Some(name) = name else {
                    assert!(!io.pack_resolve_shell_artifact_completed());
                    assert!(io.finish_legacy_pack_resolve().is_err());
                    assert!(io.begin_pack_resolve(id).is_err());
                    assert!(io.begin_registered_pack_resolve(id, &candidate).is_err());
                    assert!(cleanup.receipt().verified());
                    continue;
                };
                let leaf = json!([["shell-resolved-root", ""], ["join", name]]);
                step(io, "is-symlink", leaf.clone(), json!([]));
                step(
                    io,
                    "is-symlink",
                    json!([["shell-resolved-root", ""], ["join", name], ["parent", ""]]),
                    json!([]),
                );
                step(io, "is-symlink", leaf.clone(), json!([]));
                step(io, "is-file", leaf.clone(), json!([]));
                let flags = json!([libc::O_RDONLY | libc::O_NOFOLLOW]);
                step(io, "open", leaf.clone(), flags.clone());
                let digest_file = |io: &mut CatalogIo, fd: &Value| {
                    step(io, "seek", fd.clone(), json!([0, libc::SEEK_CUR]));
                    step(io, "fstat", fd.clone(), json!([]));
                    step(io, "read", fd.clone(), json!([8192]));
                    step(io, "read", fd.clone(), json!([8192]));
                    step(io, "fstat", fd.clone(), json!([]));
                    step(io, "close", fd.clone(), json!([]));
                };
                digest_file(io, &shell_fd_steps(&leaf));
                step(io, "resolve", leaf.clone(), json!([true]));
                step(io, "resolve", leaf.clone(), json!([true]));
                step(io, "is-symlink", leaf.clone(), json!([]));
                step(io, "is-file", leaf.clone(), json!([]));
                step(io, "open", leaf.clone(), flags.clone());
                let mut fd = shell_fd_steps(&leaf);
                fd[0][0] = json!("shell-entrypoint-file");
                digest_file(io, &fd);
                step(io, "open", leaf, flags);
                fd[0][0] = json!("shell-header-file");
                step(io, "fstat", fd.clone(), json!([]));
                step(io, "read", fd.clone(), json!([64]));
                step(io, "fstat", fd.clone(), json!([]));
                step(io, "close", fd, json!([]));
                assert!(io.pack_resolve_shell_artifact_completed());
                if armed {
                    assert!(
                        inspect(io, "resolve-setup-projections", json!([]), json!(["other"]))
                            .is_err()
                    );
                    assert!(
                        inspect(io, "resolve-setup-projections", lock.clone(), json!([])).is_err()
                    );
                    let response =
                        inspect(io, "resolve-setup-projections", json!([]), json!([])).unwrap();
                    let result = CoreValue::parse_guest(response.as_bytes(), budget)
                        .unwrap()
                        .get_key("result")
                        .unwrap();
                    assert_eq!(
                        result.get_key("kind").unwrap().as_str(),
                        Some("setup-projections")
                    );
                    let rows = result.get_key("rows").unwrap();
                    let row = rows.get_index(0).unwrap();
                    assert_eq!(
                        row.get_key("projection_id").unwrap().as_str(),
                        Some("fixture.model")
                    );
                    assert_eq!(row.get_key("file_count").unwrap().as_i64(), Some(1));
                    assert!(
                        inspect(io, "resolve-setup-projections", json!([]), json!([])).is_err()
                    );
                    let observed = io.take_setup_projection_observation().unwrap().unwrap();
                    assert!(rows.eq_guest(&observed, budget).unwrap());
                }
                assert!(inspect(io, "resolve-setup-projections", json!([]), json!([])).is_err());
                assert!(io.take_setup_projection_observation().is_none());
                assert!(cleanup.receipt().verified());
                let op = io.operation(source, invocation, &io.cancellation).unwrap();
                if legacy_scenario {
                    assert!(io.resolved_review_profile(&op, id).is_err());
                } else {
                    fs::write(bundle.join("profile.json"), b"{}").unwrap();
                    fs::write(bundle.join("other-profile.json"), b"{}").unwrap();
                    let expected = match scenario {
                        Scenario::BundledReview => {
                            parse_rows(profile(id, "fixture-shell", "arm64"))
                        }
                        Scenario::RegisteredSameId => candidate.share(),
                        Scenario::RegisteredDifferentId => {
                            parse_rows(profile(id, "other-shell", "arm64"))
                        }
                        _ => unreachable!(),
                    };
                    let retained = io.resolved_review_profile(&op, id).unwrap();
                    assert_eq!(
                        retained.digest_guest(budget).unwrap(),
                        expected.digest_guest(budget).unwrap(),
                    );
                    let wrong_id = if id == "fixture-profile" {
                        "other-profile"
                    } else {
                        "fixture-profile"
                    };
                    assert!(io.resolved_review_profile(&op, wrong_id).is_err());
                }
                if legacy {
                    io.finish_legacy_pack_resolve().unwrap();
                    assert!(!io.pack_resolve_shell_artifact_completed());
                    assert!(inspect(io, "is-symlink", lock.clone(), json!([])).is_err());
                } else {
                    assert!(io.finish_legacy_pack_resolve().is_err());
                    assert!(io.begin_legacy_pack_resolve(id, &profiles).is_err());
                    assert!(io.begin_pack_resolve(id).is_err());
                    assert!(io.begin_registered_pack_resolve(id, &candidate).is_err());
                }
            }
        });
    }
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_document_is_bound_to_the_digest_checked_first_physical_read() {
    const VALID: &[u8] = include_bytes!(
        "../../../tobkiri_runtime/tests/fixtures/conformance_minimal_echo_pack/executables.v4.json"
    );
    for (bytes, expected, checked) in [
        (VALID, Digest::hash(VALID), true),
        (b"{}".as_slice(), Digest::hash(b"{}"), false),
        (b"{}".as_slice(), Digest::hash(VALID), false),
    ] {
        with_source(false, |source, invocation, budget, io, _| {
            let bundle = source.root.join("ecosystem/defaultspack/v4");
            fs::create_dir_all(bundle.join("nested")).unwrap();
            let relative = "nested//./catalog.json/";
            let member = bundle.join("nested/catalog.json");
            fs::write(&member, bytes).unwrap();
            let lock = json!({
                "schema": "io.tobkiri.defaultspack-bundle-lock.v1",
                "entries": [{"path": relative, "kind": "executable_catalog",
                             "digest": expected.as_str()}],
            });
            fs::write(
                bundle.join("bundle.lock.json"),
                serde_json::to_vec(&lock).unwrap(),
            )
            .unwrap();
            io.select_packaged(&bundle).unwrap();
            io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
                .unwrap();
            let lock = json!([["join", "bundle.lock.json"]]);
            let entry = json!([["join", relative]]);
            let inspect = |io: &mut CatalogIo, operation, steps: Value, args: Value| {
                let request = packet(invocation, budget, operation, steps, args);
                io.inspect(source, invocation, &request, budget)
            };
            assert!(inspect(io, "read-entry", entry.clone(), json!([0])).is_err());
            for (operation, steps, args) in [
                (
                    "root",
                    json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
                    json!([]),
                ),
                ("is-symlink", json!([]), json!([])),
                ("resolve", json!([]), json!([true])),
                ("is-symlink", lock.clone(), json!([])),
                ("read-bytes", lock, json!([])),
            ] {
                call(io, source, invocation, budget, operation, steps, args);
            }
            assert!(inspect(io, "read-entry", entry.clone(), json!([0])).is_err());
            io.enable_document_shapes();
            assert!(inspect(io, "read-pin-digest", entry.clone(), json!([0])).is_err());
            assert!(inspect(io, "read-entry", entry.clone(), json!([1])).is_err());
            assert!(
                inspect(
                    io,
                    "read-entry",
                    json!([["join", "nested/catalog.json"]]),
                    json!([0])
                )
                .is_err()
            );
            let first = call(
                io,
                source,
                invocation,
                budget,
                "read-entry",
                entry.clone(),
                json!([0]),
            );
            let value = first["value"].as_str().unwrap();
            if checked {
                assert_eq!(first["kind"], "document");
                assert_eq!(value.as_bytes(), bytes);
            } else {
                assert_eq!(first["kind"], "bytes");
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(value)
                        .unwrap(),
                    bytes
                );
            }
            if checked {
                fs::File::create(&member)
                    .unwrap()
                    .set_len((MAX_BYTES * 3 / 4) as u64)
                    .unwrap();
                let error = inspect(io, "read-pin-digest", entry.clone(), json!([0])).unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<tobkiri_canon::AllocationError>(),
                    Some(tobkiri_canon::AllocationError::Limit)
                ));
                assert_eq!(io.pins, 0);
            }
            let replacement = bundle.join("replacement.json");
            fs::write(&replacement, b"changed after first read").unwrap();
            fs::remove_file(&member).unwrap();
            std::os::unix::fs::symlink(&replacement, &member).unwrap();
            assert!(inspect(io, "read-entry", entry.clone(), json!([0])).is_err());
            assert!(inspect(io, "read-pin-digest", entry.clone(), json!([1])).is_err());
            let pin = call(
                io,
                source,
                invocation,
                budget,
                "read-pin-digest",
                entry.clone(),
                json!([0]),
            );
            assert_eq!(pin["kind"], "catalog-pin-digest");
            assert_eq!(
                pin["value"],
                Digest::hash(b"changed after first read").as_str()
            );
            assert!(inspect(io, "read-pin-digest", entry, json!([0])).is_err());
        });
    }
}

#[tokio::test(flavor = "current_thread")]
async fn grouped_catalog_reports_original_path_failures_in_order() {
    use std::os::unix::fs::symlink;

    enum Expected {
        Rejected(&'static str),
        Io(i32, &'static str),
        Capacity,
    }
    use Expected::*;
    let overlong = "./".repeat(4090) + "plain";
    for (relative, expected) in [
        (".", Rejected("escape")),
        ("inside-link", Rejected("symlink")),
        ("outside-link", Rejected("escape")),
        ("missing/component", Io(libc::ENOENT, "missing")),
        ("missing/\0", Io(libc::ENOENT, "missing")),
        (
            "未作成💬\u{a0}'/member",
            Io(libc::ENOENT, "未作成💬\u{a0}'"),
        ),
        ("plain/component", Io(libc::ENOTDIR, "plain")),
        ("tail-link", Io(libc::ENOTDIR, "plain")),
        ("loop", Io(libc::ELOOP, "loop")),
        ("nested/\0", Rejected("null-byte")),
        (&overlong, Capacity),
    ] {
        with_source(false, |source, invocation, budget, io, _| {
            let bundle = source.root.join("ecosystem/defaultspack/v4");
            fs::create_dir_all(bundle.join("nested")).unwrap();
            fs::write(bundle.join("plain"), b"{}").unwrap();
            let outside = source.root.join("outside");
            fs::write(&outside, b"{}").unwrap();
            symlink("plain", bundle.join("inside-link")).unwrap();
            symlink("plain/", bundle.join("tail-link")).unwrap();
            symlink("loop", bundle.join("loop")).unwrap();
            symlink(outside, bundle.join("outside-link")).unwrap();
            let lock = json!({
                "schema": "io.tobkiri.defaultspack-bundle-lock.v1",
                "entries": [{"path": relative, "kind": "pack",
                             "digest": Digest::hash(b"{}").as_str()}],
            });
            fs::write(
                bundle.join("bundle.lock.json"),
                serde_json::to_vec(&lock).unwrap(),
            )
            .unwrap();
            io.select_packaged(&bundle).unwrap();
            io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
                .unwrap();
            io.enable_document_shapes();
            let lock = json!([["join", "bundle.lock.json"]]);
            for (operation, steps, args) in [
                (
                    "root",
                    json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
                    json!([]),
                ),
                ("is-symlink", json!([]), json!([])),
                ("resolve", json!([]), json!([true])),
                ("is-symlink", lock.clone(), json!([])),
                ("read-bytes", lock, json!([])),
            ] {
                call(io, source, invocation, budget, operation, steps, args);
            }
            let request = packet(
                invocation,
                budget,
                "read-entry",
                json!([["join", relative]]),
                json!([0]),
            );
            let result = io.inspect(source, invocation, &request, budget);
            assert_eq!(io.entry, 0);
            match expected {
                Rejected(rejection) => {
                    let response: Value =
                        serde_json::from_slice(result.unwrap().as_bytes()).unwrap();
                    assert_eq!(
                        response["result"],
                        json!({
                            "kind": "catalog-path-rejection", "value": rejection
                        })
                    );
                    assert!(io.inspect(source, invocation, &request, budget).is_err());
                }
                Io(errno, prefix) => {
                    let expected = fs::canonicalize(&bundle).unwrap().join(prefix);
                    let error = result
                        .unwrap_err()
                        .downcast::<OriginalAuthorityError>()
                        .unwrap();
                    assert!(
                        matches!(&error.cause, Some(OriginalAuthorityCause::Io(error))
                        if error.errno == Some(errno) && error.filename.as_deref() == expected.to_str()),
                        "{relative:?}"
                    );
                    if !prefix.is_ascii() {
                        let graph = io.error_graph(&error, budget).unwrap();
                        assert_eq!(graph.code().as_str().unwrap(), "file-not-found-error");
                        let details: Value =
                            serde_json::from_slice(graph.details().as_bytes()).unwrap();
                        assert_eq!(
                            details["nodes"][0]["fields"]["filename"],
                            expected.to_str().unwrap()
                        );
                        assert!(
                            graph
                                .message()
                                .as_str()
                                .unwrap()
                                .ends_with("/未作成💬\\xa0'\"")
                        );
                    }
                }
                Capacity => {
                    let error = result
                        .unwrap_err()
                        .downcast::<OriginalAuthorityError>()
                        .unwrap();
                    assert!(matches!(
                        error.cause,
                        Some(OriginalAuthorityCause::Capacity)
                    ));
                    assert!(matches!(error.stage, OriginalAuthorityStage::Path));
                }
            }
        });
    }
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_reader_preserves_pin_reread_and_closes_each_actual_file() {
    with_source(false, |source, invocation, budget, io, _| {
        let bundle = source.root.join("ecosystem/defaultspack/v4");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("catalog.json"), b"first").unwrap();
        fs::write(bundle.join("bundle.lock.json"), br#"{"schema":"test-resource-index-only","entries":[{"path":"catalog.json","kind":"executable_catalog","digest":"not-a-Pack-validation-test"}]}"#).unwrap();
        #[cfg(unix)]
        let selected = {
            let parent_alias = source.root.join("selected-bundle-parent");
            std::os::unix::fs::symlink(bundle.parent().unwrap(), &parent_alias).unwrap();
            parent_alias.join("v4")
        };
        #[cfg(not(unix))]
        let selected = bundle.clone();
        io.select_packaged(&selected).unwrap();
        io.bind_loader(CoreValue::string("resolved_module_fixture", budget).unwrap())
            .unwrap();
        io.retain_publication_inputs();
        #[cfg(unix)]
        assert!(io.recovery_pack_pins.is_some());
        assert!(io.publication_lock_digest(source, invocation).is_err());
        call(
            io,
            source,
            invocation,
            budget,
            "root",
            json!([["parent", ""], ["parent", ""], ["join", "v4"]]),
            json!([]),
        );
        call(
            io,
            source,
            invocation,
            budget,
            "is-symlink",
            json!([]),
            json!([]),
        );
        call(
            io,
            source,
            invocation,
            budget,
            "resolve",
            json!([]),
            json!([true]),
        );
        let lock = json!([["join", "bundle.lock.json"]]);
        call(
            io,
            source,
            invocation,
            budget,
            "is-symlink",
            lock.clone(),
            json!([]),
        );
        call(
            io,
            source,
            invocation,
            budget,
            "read-bytes",
            lock,
            json!([]),
        );
        let entry = json!([["join", "catalog.json"]]);
        call(
            io,
            source,
            invocation,
            budget,
            "resolve",
            entry.clone(),
            json!([true]),
        );
        call(
            io,
            source,
            invocation,
            budget,
            "is-symlink",
            entry.clone(),
            json!([]),
        );
        assert_eq!(
            call(
                io,
                source,
                invocation,
                budget,
                "read-bytes",
                entry.clone(),
                json!([])
            )["value"],
            "Zmlyc3Q="
        );
        fs::write(bundle.join("catalog.json"), b"second").unwrap();
        assert_eq!(
            call(
                io,
                source,
                invocation,
                budget,
                "read-bytes",
                entry,
                json!([])
            )["value"],
            "c2Vjb25k"
        );
        call(
            io,
            source,
            invocation,
            budget,
            "is-dir",
            json!([["parent", ""], ["join", "platform-artifacts"]]),
            json!([]),
        );
        assert!(io.completed());
        // The loader already read and verified its own lock occurrence. A
        // subsequent capture uses the original lexical path, even when its
        // parent now points away from the resolved loader root.
        let changed = b"changed after the source Profile lookup";
        #[cfg(unix)]
        {
            let replacement_parent = source.root.join("replacement-bundle-parent");
            fs::create_dir_all(replacement_parent.join("v4")).unwrap();
            let parent_alias = selected.parent().unwrap();
            fs::remove_file(parent_alias).unwrap();
            std::os::unix::fs::symlink(replacement_parent, parent_alias).unwrap();
        }
        fs::write(selected.join("bundle.lock.json"), changed).unwrap();
        assert_eq!(
            io.publication_lock_digest(source, invocation).unwrap(),
            Digest::hash(changed)
        );
        assert!(io.publication_lock_digest(source, invocation).is_err());
        assert!(
            io.inspect(
                source,
                invocation,
                &packet(
                    invocation,
                    budget,
                    "read-bytes",
                    json!([["join", "catalog.json"]]),
                    json!([])
                ),
                budget
            )
            .is_err()
        );
        let oversized = io
            .inspect(
                source,
                invocation,
                &packet(
                    invocation,
                    budget,
                    "read-bytes",
                    json!([["join", "x".repeat(8192)]]),
                    json!([]),
                ),
                budget,
            )
            .err()
            .unwrap();
        assert!(matches!(
            oversized
                .downcast_ref::<OriginalAuthorityError>()
                .unwrap()
                .cause,
            Some(OriginalAuthorityCause::Capacity)
        ));
        assert!(io.cleanup.receipt().verified());
    });
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_development_selection_uses_original_inputs_and_skips_manifest() {
    with_source(true, |source, invocation, _, io, _| {
        let generated = source.root.join("bundled/dev-defaults");
        fs::create_dir_all(generated.join("v4")).unwrap();
        fs::create_dir_all(generated.join("platform-artifacts")).unwrap();
        assert!(io.select_development(source, invocation).unwrap());
        assert!(io.manifest(source, invocation).unwrap().is_none());
        assert_eq!(io.selected, generated.join("v4"));
    });
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_cancelled_read_refuses_before_open_and_leaves_no_descriptor() {
    with_source(false, |source, invocation, budget, io, cleanup| {
        let cancellation = io.cancellation.clone();
        let op = io.operation(source, invocation, &cancellation).unwrap();
        io.cancellation.cancel();
        let failure = read_file(&op, &source.root.join("unopened-catalog.json"), budget)
            .err()
            .unwrap();
        assert!(matches!(
            failure.cause,
            Some(OriginalAuthorityCause::Cancelled)
        ));
        // The cancelled operation never opens even this missing resource;
        // this is cancellation priority, not a synthesized ENOENT result.
        assert!(!source.root.join("unopened-catalog.json").exists());
        assert!(cleanup.receipt().verified());
        assert!(Arc::ptr_eq(&io.budget, budget));
    });
}

#[tokio::test(flavor = "current_thread")]
async fn catalog_binding_walk_uses_actual_hashes_preserves_ignored_surrogates_and_detects_change() {
    with_source(false, |source, invocation, _, io, _| {
        let bundle = source.root.join("ecosystem/defaultspack/v4");
        fs::create_dir_all(&bundle).unwrap();
        fs::create_dir_all(bundle.parent().unwrap().join("platform-artifacts")).unwrap();
        fs::write(bundle.join("catalog.json"), b"abc").unwrap();
        io.select_packaged(&bundle).unwrap();
        let manifest = br#"{"schema":"io.tobkiri.runtime-resource-manifest.v1","ignored":NaN,"entries":[{"path":"ecosystem/defaultspack/v4/catalog.json","size":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"},{"path":"\ud800","size":0,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#;
        assert!(io.verify_binding(source, invocation, manifest).is_ok());
        fs::write(bundle.join("catalog.json"), b"bad").unwrap();
        let failure = io.verify_binding(source, invocation, manifest);
        assert!(
            matches!(failure, Err(BindingFailure::Original(error)) if error.class == crate::bootstrap_review::DENIED && error.message.contains("not launcher-bound"))
        );
    });
}

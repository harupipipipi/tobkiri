use super::*;
use crate::OriginalFileReadFailure;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use tempfile::TempDir;
use tobkiri_canon::AllocationError;

#[derive(Default)]
struct Budget(AtomicU64);

impl AllocationBudget for Budget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        self.0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |bytes| {
                bytes
                    .checked_add(request.bytes)
                    .filter(|next| *next <= 64 * 1024 * 1024)
            })
            .map(|_| ())
            .map_err(|_| AllocationError::Limit)
    }

    fn release(&self, bytes: u64) {
        assert!(self.0.fetch_sub(bytes, Ordering::SeqCst) >= bytes);
    }
}

struct ReadCheckpointBudget {
    storage: Budget,
    read_capacity: u64,
    read_ready: AtomicBool,
}

impl AllocationBudget for ReadCheckpointBudget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        let is_read_storage = request.bytes == self.read_capacity;
        self.storage.reserve(request)?;
        if is_read_storage {
            self.read_ready.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn release(&self, bytes: u64) {
        self.storage.release(bytes);
    }
}

struct OutputCheckpointBudget {
    storage: Budget,
    output_capacity: u64,
    output_ready: AtomicBool,
}

impl AllocationBudget for OutputCheckpointBudget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        let is_output = request.bytes == self.output_capacity;
        self.storage.reserve(request)?;
        if is_output {
            self.output_ready.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn release(&self, bytes: u64) {
        self.storage.release(bytes);
    }
}

struct Fixture {
    _temp: TempDir,
    data: DataRoot,
    profile: ProfileId,
    path: PathBuf,
    root: PathBuf,
    identity: (u64, u64),
    digest: String,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Workspace \"日本語\"");
        fs::create_dir(&root)?;
        let identity = identity(&root.metadata()?);
        let data_path = base.join("user-data");
        fs::create_dir(&data_path)?;
        let data = DataRoot::open_existing(&data_path)?;
        let path = data_path.join("packs/rumi_workspace_mount_pack/profiles/defaults/mounts.json");
        fs::create_dir_all(path.parent().unwrap())?;
        // Build the original Python field order and compact wire format
        // independently of the reader's IdentityMaterial struct.
        let digest = Digest::hash(&serde_json::to_vec(&json!({
            "workspace_id": "project:one",
            "access": "read_only",
            "mount_revision": 3,
            "canonical_root": root.to_str().unwrap(),
            "root_st_dev": identity.0,
            "root_st_ino": identity.1,
        }))?)
        .hex()
        .to_owned();
        let fixture = Self {
            _temp: temp,
            data,
            profile: ProfileId::parse("defaults")?,
            path,
            root,
            identity,
            digest,
        };
        fixture.write(&fixture.document())?;
        Ok(fixture)
    }

    fn document(&self) -> Value {
        json!({
            "version": "rumi.workspace-mounts.v1",
            "profile_id": "defaults",
            "revision": 7,
            "selected_workspace_id": "project:one",
            "mounts": {
                "project:one": {
                    "id": "project:one",
                    "root_path": self.root,
                    "mount_revision": 3,
                    "metadata": {"label": "owned by the GUI"},
                    "created_at": 1750000000000u64,
                    "updated_at": 1750000000001u64,
                },
            }
        })
    }

    fn write(&self, document: &Value) -> Result<()> {
        let next = self.path.with_extension("next");
        fs::write(&next, serde_json::to_vec(document)?)?;
        fs::rename(next, &self.path)?;
        Ok(())
    }

    fn binding(&self) -> OriginalMediaWorkspaceBinding<'_> {
        OriginalMediaWorkspaceBinding {
            workspace_id: "project:one",
            mount_revision: 3,
            canonical_root: self.root.to_str().unwrap(),
            root_st_dev: self.identity.0,
            root_st_ino: self.identity.1,
            root_identity: &self.digest,
        }
    }

    fn run<T>(
        &self,
        deadline: Instant,
        guard: impl FnMut() -> Result<()>,
        read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        let budget = Arc::new(Budget::default());
        let result = with_original_media_workspace(
            &self.data,
            &self.profile,
            &self.binding(),
            &(budget.clone() as Arc<dyn AllocationBudget>),
            deadline,
            guard,
            read,
        );
        assert_eq!(budget.0.load(Ordering::SeqCst), 0);
        result
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[test]
fn verifies_the_same_host_binding_across_media_phases() -> Result<()> {
    let fixture = Fixture::new()?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let binding = fixture.binding();
    let verify = || {
        verify_original_media_workspace(
            &fixture.data,
            &fixture.profile,
            &binding,
            &budget,
            deadline(),
            || Ok(()),
        )
    };
    verify()?;
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    let mut document = fixture.document();
    document["mounts"]["project:one"]["mount_revision"] = json!(4);
    fixture.write(&document)?;
    assert_eq!(
        verify().unwrap_err().to_string(),
        "selected Workspace mount revision changed",
    );
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn opens_original_mount_with_spaces_unicode_and_escaped_quotes_without_writing() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = fs::read(&fixture.path)?;
    let mut checks = 0;
    fixture.run(
        deadline(),
        || {
            checks += 1;
            Ok(())
        },
        |root| {
            assert_eq!(identity(&root.metadata()?), fixture.identity);
            Ok(())
        },
    )?;
    assert_eq!(checks, 4);
    assert_eq!(fs::read(&fixture.path)?, original);
    assert!(!fixture.path.parent().unwrap().join("locks").exists());
    Ok(())
}

#[test]
fn reads_binary_document_through_the_bound_workspace_with_funded_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = b"\xff\xfe\0\r\n";
    fs::write(fixture.root.join("document.txt"), original)?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let result = read_original_media_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        ("document.txt", 4 * 1024 * 1024),
        &budget,
        deadline(),
        || Ok(()),
    )?;
    assert_eq!(result.size, original.len() as u64);
    assert_eq!(result.bytes.as_bytes(), original);
    assert!(counter.0.load(Ordering::SeqCst) >= result.size);
    drop(result);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn reads_unix_backslash_path_from_selected_workspace() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = b"back\\slash.txt";
    let expected = b"selected raw path";
    fs::write(fixture.root.join(OsStr::from_bytes(path)), expected)?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let result = read_original_selected_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        path,
        &budget,
        deadline(),
        || Ok(()),
    )?;
    assert_eq!(result.bytes.as_bytes(), expected);
    assert_eq!(result.size, expected.len() as u64);
    drop(result);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn carries_raw_non_utf8_path_to_selected_workspace_open() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = b"raw-\xff";
    let expected = b"selected raw path";
    let physical_path = fixture.root.join(OsStr::from_bytes(path));
    let created = fs::write(&physical_path, expected);
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    match created {
        Ok(()) => {
            let result = read_original_selected_workspace_file(
                &fixture.data,
                &fixture.profile,
                &fixture.binding(),
                path,
                &budget,
                deadline(),
                || Ok(()),
            )?;
            assert_eq!(result.bytes.as_bytes(), expected);
            drop(result);
        }
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => {
            let expected_errno = File::open(physical_path).unwrap_err().raw_os_error();
            let error = read_original_selected_workspace_file(
                &fixture.data,
                &fixture.profile,
                &fixture.binding(),
                path,
                &budget,
                deadline(),
                || Ok(()),
            )
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<OriginalFileReadFailure>(),
                Some(&OriginalFileReadFailure::Io {
                    component: Some(0),
                    errno: expected_errno,
                })
            );
        }
        Err(error) => return Err(error.into()),
    }
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_nonregular_failure_is_distinct_from_revoked_workspace_scope() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.root.join("folder"))?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let root_path = read_original_selected_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        b".",
        &budget,
        deadline(),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(
        root_path.downcast_ref::<OriginalFileReadFailure>(),
        Some(&OriginalFileReadFailure::NonRegularFile),
    );

    let physical = read_original_selected_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        b"folder",
        &budget,
        deadline(),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(
        physical.downcast_ref::<OriginalFileReadFailure>(),
        Some(&OriginalFileReadFailure::NonRegularFile),
    );

    fs::File::create(fixture.root.join("oversized"))?.set_len(4 * 1024 * 1024 + 1)?;
    let over_budget = read_original_selected_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        b"oversized",
        &budget,
        deadline(),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(
        over_budget.downcast_ref::<OriginalFileReadFailure>(),
        Some(&OriginalFileReadFailure::ReadBudgetExceeded),
    );

    let mut document = fixture.document();
    document["selected_workspace_id"] = json!("project:two");
    fixture.write(&document)?;
    let revoked = read_original_selected_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        b"folder",
        &budget,
        deadline(),
        || Ok(()),
    )
    .unwrap_err();
    assert!(revoked.downcast_ref::<OriginalFileReadFailure>().is_none());
    assert_eq!(revoked.to_string(), "selected Workspace changed");
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn lists_original_files_through_the_selected_workspace_wrapper() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("document.txt"), b"list candidate")?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let result = list_original_selected_workspace_files(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        (&b"."[..], false),
        &budget,
        deadline(),
        || Ok(()),
    )?;
    let bytes = result.as_bytes();
    assert_eq!(&bytes[..4], &1_u32.to_be_bytes());
    let path_len = u32::from_be_bytes(bytes[4..8].try_into()?) as usize;
    assert_eq!(&bytes[8..8 + path_len], b"document.txt");
    assert_eq!(bytes[8 + path_len], 1);
    assert_eq!(
        i64::from_be_bytes(bytes[9 + path_len..17 + path_len].try_into()?),
        b"list candidate".len() as i64,
    );
    assert!(counter.0.load(Ordering::SeqCst) >= result.len() as u64);
    drop(result);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn selected_workspace_wrapper_rechecks_mount_after_native_list_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let list_path = b"selected-proof-0007.dat";
    fs::write(fixture.root.join(std::str::from_utf8(list_path)?), b"proof")?;
    let output_capacity = (4 + 4 + list_path.len() + 1 + 8) as u64;
    let counter = Arc::new(OutputCheckpointBudget {
        storage: Budget::default(),
        output_capacity,
        output_ready: AtomicBool::new(false),
    });
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let previous = fixture.root.with_extension("previous-list-root");
    let replaced = Cell::new(false);
    let result = list_original_selected_workspace_files(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        (&b"."[..], false),
        &budget,
        deadline(),
        || {
            if counter.output_ready.load(Ordering::SeqCst) && !replaced.replace(true) {
                fs::rename(&fixture.root, &previous)?;
                fs::create_dir(&fixture.root)?;
            }
            Ok(())
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace identity changed",
    );
    assert!(counter.output_ready.load(Ordering::SeqCst));
    assert_eq!(counter.storage.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn search_rechecks_workspace_after_result_allocation() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = "selected-search-proof-0007.dat";
    fs::write(fixture.root.join(path), b"proof")?;
    let counter = Arc::new(OutputCheckpointBudget {
        storage: Budget::default(),
        output_capacity: (9 + path.len()) as u64,
        output_ready: AtomicBool::new(false),
    });
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let previous = fixture.root.with_extension("previous-search-root");
    let replaced = Cell::new(false);
    let result = search_original_selected_workspace_files(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        (b".", "*.dat"),
        &budget,
        deadline(),
        || {
            if counter.output_ready.load(Ordering::SeqCst) && !replaced.replace(true) {
                fs::rename(&fixture.root, &previous)?;
                fs::create_dir(&fixture.root)?;
            }
            Ok(())
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace identity changed",
    );
    assert!(replaced.get());
    assert_eq!(counter.storage.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn selected_workspace_wrapper_stops_when_invocation_is_revoked() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("document.txt"), b"list candidate")?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let checks = Cell::new(0);
    let result = list_original_selected_workspace_files(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        (&b"."[..], false),
        &budget,
        deadline(),
        || {
            checks.set(checks.get() + 1);
            ensure!(checks.get() < 3, "File invocation was revoked");
            Ok(())
        },
    );
    assert_eq!(checks.get(), 3);
    assert_eq!(
        result.unwrap_err().to_string(),
        "File invocation was revoked"
    );
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn refuses_same_path_root_replacement_after_native_read_and_releases_output() -> Result<()> {
    let fixture = Fixture::new()?;
    let original = b"original Workspace bytes\0\xff";
    let replacement = b"replacement Workspace bytes";
    fs::write(fixture.root.join("document.txt"), original)?;
    let original_root = File::open(&fixture.root)?;
    let previous_root = fixture.root.with_extension("previous");
    let original_mount = fs::read(&fixture.path)?;
    let read_limit = 256;
    let counter = Arc::new(ReadCheckpointBudget {
        storage: Budget::default(),
        read_capacity: (read_limit + 1) as u64,
        read_ready: AtomicBool::new(false),
    });
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let read_checks = Cell::new(0);
    let result = read_original_media_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        ("document.txt", read_limit),
        &budget,
        deadline(),
        || {
            if counter.read_ready.load(Ordering::SeqCst) {
                read_checks.set(read_checks.get() + 1);
                assert!(counter.storage.0.load(Ordering::SeqCst) >= counter.read_capacity);
                if read_checks.get() == 2 {
                    // Output storage is reserved after open/fstat. Its first
                    // guard precedes libc::read; this second guard immediately
                    // follows that physical read, before the result can escape.
                    fs::rename(&fixture.root, &previous_root)?;
                    fs::create_dir(&fixture.root)?;
                    fs::write(fixture.root.join("document.txt"), replacement)?;
                    assert_eq!(identity(&original_root.metadata()?), fixture.identity);
                    assert_eq!(identity(&previous_root.metadata()?), fixture.identity);
                    assert_ne!(identity(&fixture.root.metadata()?), fixture.identity);
                    assert_eq!(fs::read(previous_root.join("document.txt"))?, original);
                }
            }
            Ok(())
        },
    );
    // Both the completed File read and the Workspace post-effect guard run
    // before the physical mount recheck refuses the already funded result.
    assert_eq!(read_checks.get(), 4);
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace identity changed",
    );
    assert_eq!(counter.storage.0.load(Ordering::SeqCst), 0);
    assert_eq!(identity(&original_root.metadata()?), fixture.identity);
    assert_eq!(fs::read(previous_root.join("document.txt"))?, original);
    assert_eq!(fs::read(fixture.root.join("document.txt"))?, replacement);
    assert_eq!(fs::read(&fixture.path)?, original_mount);
    Ok(())
}

#[test]
fn stats_file_and_directory_through_the_current_bound_workspace() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("日本語.txt"), b"ordinary text")?;
    fs::create_dir(fixture.root.join("directory"))?;
    let original_mount = fs::read(&fixture.path)?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    for (relative, kind) in [("日本語.txt", 1), ("directory", 2)] {
        let stat = stat_original_media_workspace_file(
            &fixture.data,
            &fixture.profile,
            &fixture.binding(),
            relative,
            &budget,
            deadline(),
            || Ok(()),
        )?;
        let metadata = fixture.root.join(relative).metadata()?;
        assert_eq!(stat.kind, kind);
        assert_eq!(stat.size, metadata.len());
        assert_eq!(
            stat.modified_ns,
            i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
        );
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    }
    assert_eq!(fs::read(&fixture.path)?, original_mount);
    Ok(())
}

#[test]
fn stat_refuses_changed_mount_before_entry_and_selection_changed_during_effect() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.join("document.txt"), b"ordinary text")?;
    let counter = Arc::new(Budget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let mut changed = fixture.document();
    changed["mounts"]["project:one"]["mount_revision"] = json!(4);
    fixture.write(&changed)?;
    let result = stat_original_media_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        "document.txt",
        &budget,
        deadline(),
        || Ok(()),
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace mount revision changed",
    );
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    fixture.write(&fixture.document())?;
    let checks = Cell::new(0);
    let result = stat_original_media_workspace_file(
        &fixture.data,
        &fixture.profile,
        &fixture.binding(),
        "document.txt",
        &budget,
        deadline(),
        || {
            checks.set(checks.get() + 1);
            if checks.get() == 3 {
                // The first two guards surround the pre-effect mount checks;
                // mutate only once the descriptor-relative stat has started.
                let mut state = fixture.document();
                state["selected_workspace_id"] = Value::Null;
                fixture.write(&state)?;
            }
            Ok(())
        },
    );
    assert!(checks.get() > 3);
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace changed",
    );
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn rejects_selection_change_after_read_before_returning_data() -> Result<()> {
    let fixture = Fixture::new()?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| {
            let mut document = fixture.document();
            document["selected_workspace_id"] = Value::Null;
            fixture.write(&document)
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace changed"
    );
    Ok(())
}

#[test]
fn keeps_the_selected_mount_when_an_unrelated_mount_updates() -> Result<()> {
    let fixture = Fixture::new()?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| {
            let mut document = fixture.document();
            document["revision"] = json!(8);
            document["mounts"]["other"] = json!({
                "id": "other",
                "root_path": fixture.root.parent().unwrap(),
                "metadata": {},
                "mount_revision": 1,
            });
            fixture.write(&document)?;
            Ok("read result")
        },
    )?;
    assert_eq!(result, "read result");
    Ok(())
}

#[test]
fn refuses_an_unavailable_or_redirected_mount_record_without_creating_state() -> Result<()> {
    let fixture = Fixture::new()?;
    let old = fixture.path.with_extension("previous");
    fs::rename(&fixture.path, &old)?;
    let read = |_: &File| -> Result<()> { panic!("unavailable mount reached the read") };
    assert!(fixture.run(deadline(), || Ok(()), read).is_err());
    assert!(!fixture.path.exists());
    std::os::unix::fs::symlink(&old, &fixture.path)?;
    assert!(fixture.run(deadline(), || Ok(()), read).is_err());
    assert!(fixture.path.symlink_metadata()?.is_symlink());
    Ok(())
}

#[test]
fn rejects_replaced_directory_at_same_path_and_stale_mount_revision() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut state = fixture.document();
    state["mounts"]["project:one"]["mount_revision"] = json!(4);
    fixture.write(&state)?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| -> Result<()> {
            panic!("stale mount reached the read");
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace mount revision changed",
    );
    fixture.write(&fixture.document())?;
    fs::rename(&fixture.root, fixture.root.with_extension("previous"))?;
    fs::create_dir(&fixture.root)?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| -> Result<()> {
            panic!("replaced directory reached the read");
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace identity changed"
    );
    Ok(())
}

#[test]
fn rejects_nonmatching_project_directory_identity_and_cross_profile_state() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut state = fixture.document();
    state["mounts"]["project:one"]["metadata"]["directory_identity"] =
        json!([fixture.identity.0, fixture.identity.1 + 1]);
    fixture.write(&state)?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| -> Result<()> {
            panic!("unbound project reached the read");
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace identity changed"
    );
    state["profile_id"] = json!("other");
    fixture.write(&state)?;
    let result = fixture.run(
        deadline(),
        || Ok(()),
        |_| -> Result<()> {
            panic!("another Profile reached the read");
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Workspace mount state belongs to another Profile",
    );
    Ok(())
}

#[test]
fn refuses_expired_reads_and_does_not_publish_after_authority_changes() -> Result<()> {
    let fixture = Fixture::new()?;
    let result = fixture.run(
        Instant::now(),
        || panic!("expired"),
        |_| -> Result<()> {
            panic!("expired invocation reached the read");
        },
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Workspace read deadline expired"
    );
    let mut checks = 0;
    let result = fixture.run(
        deadline(),
        || {
            checks += 1;
            ensure!(checks < 3, "authority changed");
            Ok(())
        },
        |_| Ok("read result"),
    );
    assert_eq!(result.unwrap_err().to_string(), "authority changed");
    Ok(())
}

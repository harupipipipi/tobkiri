use super::*;
use std::{
    ffi::OsStr,
    fs,
    io::{Read, Write},
    os::{
        fd::FromRawFd,
        unix::{ffi::OsStrExt, fs::symlink},
    },
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use tempfile::TempDir;
use tobkiri_canon::AllocationRequest;

struct Budget {
    live: AtomicU64,
    peak: AtomicU64,
    work: AtomicU64,
    watched_capacity: u64,
    read_ready: AtomicBool,
    limit: u64,
}

impl Budget {
    fn new(limit: u64, watched_capacity: u64) -> Self {
        Self {
            live: AtomicU64::new(0),
            peak: AtomicU64::new(0),
            work: AtomicU64::new(0),
            watched_capacity,
            read_ready: AtomicBool::new(false),
            limit,
        }
    }

    fn unrestricted() -> Arc<Self> {
        Arc::new(Self::new(64 * 1024 * 1024, 0))
    }
}

impl AllocationBudget for Budget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        let previous = self
            .live
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |live| {
                live.checked_add(request.bytes)
                    .filter(|next| *next <= self.limit)
            })
            .map_err(|_| AllocationError::Limit)?;
        self.peak
            .fetch_max(previous + request.bytes, Ordering::SeqCst);
        self.work.fetch_add(request.work, Ordering::SeqCst);
        if request.bytes != 0 && request.bytes == self.watched_capacity {
            self.read_ready.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn release(&self, bytes: u64) {
        let previous = self.live.fetch_sub(bytes, Ordering::SeqCst);
        assert!(previous >= bytes, "released storage before it was reserved");
    }
}

struct Fixture {
    temp: TempDir,
    root: File,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = File::open(temp.path())?;
        Ok(Self { temp, root })
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> Result<()> {
        let path = self.temp.path().join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
        Ok(())
    }

    fn read(
        &self,
        relative: &str,
        max_bytes: usize,
        budget: &Arc<Budget>,
        guard: impl FnMut() -> Result<()>,
    ) -> Result<OriginalMediaFileRead> {
        read_original_media_file(
            &self.root,
            relative,
            max_bytes,
            &(budget.clone() as Arc<dyn AllocationBudget>),
            deadline(),
            guard,
        )
    }

    fn stat(
        &self,
        relative: &str,
        budget: &Arc<Budget>,
        guard: impl FnMut() -> Result<()>,
    ) -> Result<OriginalMediaFileStat> {
        stat_original_media_file(
            &self.root,
            relative,
            &(budget.clone() as Arc<dyn AllocationBudget>),
            deadline(),
            guard,
        )
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[test]
fn reads_nested_unicode_file_as_original_raw_bytes_and_initial_stat_size() -> Result<()> {
    let fixture = Fixture::new()?;
    let text = "日本語\r\n雪と🌸\n";
    let mut original = text.as_bytes().to_vec();
    original.extend_from_slice(&[0, 0xff]);
    fixture.write("資料/雪 \"one\".txt", &original)?;
    let budget = Budget::unrestricted();
    let mut checks = 0;
    let read = fixture.read("資料/雪 \"one\".txt", 256, &budget, || {
        checks += 1;
        Ok(())
    })?;
    assert_eq!(read.bytes.as_bytes(), original);
    assert_eq!(read.size, original.len() as u64);
    assert!(checks > 4);
    assert!(budget.work.load(Ordering::SeqCst) >= 257);
    assert!(budget.live.load(Ordering::SeqCst) >= 257);
    assert_eq!(
        fs::read(fixture.temp.path().join("資料/雪 \"one\".txt"))?,
        original
    );
    drop(read);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn reads_unix_backslash_path_without_normalizing_it() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = b"back\\slash.txt";
    let contents = b"raw file bytes";
    fixture.write("back\\slash.txt", contents)?;
    let budget = Budget::unrestricted();
    let read = read_original_selected_workspace_file_from_root(
        &fixture.root,
        path,
        &(budget.clone() as Arc<dyn AllocationBudget>),
        deadline(),
        || Ok(()),
    )?;
    assert_eq!(read.bytes.as_bytes(), contents);
    assert_eq!(read.size, contents.len() as u64);
    drop(read);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn carries_raw_non_utf8_component_to_filesystem_open() -> Result<()> {
    let fixture = Fixture::new()?;
    let path = b"raw-\xff";
    let contents = b"raw file bytes";
    let physical_path = fixture.temp.path().join(OsStr::from_bytes(path));
    let created = fs::write(&physical_path, contents);
    let budget = Budget::unrestricted();
    match created {
        Ok(()) => {
            let read = read_original_selected_workspace_file_from_root(
                &fixture.root,
                path,
                &(budget.clone() as Arc<dyn AllocationBudget>),
                deadline(),
                || Ok(()),
            )?;
            assert_eq!(read.bytes.as_bytes(), contents);
            drop(read);
        }
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => {
            let expected_errno = File::open(physical_path).unwrap_err().raw_os_error();
            let error = read_original_selected_workspace_file_from_root(
                &fixture.root,
                path,
                &(budget.clone() as Arc<dyn AllocationBudget>),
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
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn accepts_empty_exact_limit_and_maximum_requested_limit() -> Result<()> {
    let fixture = Fixture::new()?;
    let budget = Budget::unrestricted();
    for (content, limit) in [
        (&b""[..], 1),
        (&b"abcd"[..], 4),
        (&b"small"[..], MAX_READ_BYTES),
    ] {
        fixture.write("note.txt", content)?;
        let read = fixture.read("note.txt", limit, &budget, || Ok(()))?;
        assert_eq!(read.bytes.as_bytes(), content);
        assert_eq!(read.size, content.len() as u64);
        assert!(budget.live.load(Ordering::SeqCst) >= (limit + 1) as u64);
        drop(read);
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn rejects_invalid_explicit_limits_without_allocating() -> Result<()> {
    let fixture = Fixture::new()?;
    let budget = Budget::unrestricted();
    for limit in [0, MAX_READ_BYTES + 1, usize::MAX] {
        let error = fixture
            .read("note.txt", limit, &budget, || Ok(()))
            .unwrap_err();
        assert_eq!(error.to_string(), "invalid requested file read budget");
    }
    assert_eq!(budget.peak.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn refuses_initial_size_overflow_and_growth_after_fstat() -> Result<()> {
    let fixture = Fixture::new()?;
    let budget = Arc::new(Budget::new(64 * 1024 * 1024, 257));
    fixture.write("note.txt", &[b'x'; 257])?;
    let error = fixture
        .read("note.txt", 256, &budget, || Ok(()))
        .unwrap_err();
    assert_eq!(error.to_string(), "file exceeds requested read budget");
    assert!(!budget.read_ready.load(Ordering::SeqCst));
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);

    fixture.write("note.txt", b"tiny")?;
    let mut grew = false;
    let error = fixture
        .read("note.txt", 256, &budget, || {
            if budget.read_ready.load(Ordering::SeqCst) && !grew {
                // This reservation is made only after the original fstat.
                fixture.write("note.txt", &[b'x'; 257])?;
                grew = true;
            }
            Ok(())
        })
        .unwrap_err();
    assert!(grew);
    assert_eq!(error.to_string(), "file exceeds requested read budget");
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn keeps_original_stat_size_when_file_shrinks_before_single_read() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("note.txt", &[b'x'; 100])?;
    let budget = Arc::new(Budget::new(64 * 1024 * 1024, 257));
    let mut shrank = false;
    let read = fixture.read("note.txt", 256, &budget, || {
        if budget.read_ready.load(Ordering::SeqCst) && !shrank {
            fixture.write("note.txt", b"one")?;
            shrank = true;
        }
        Ok(())
    })?;
    assert!(shrank);
    assert_eq!(read.size, 100);
    assert_eq!(read.bytes.as_bytes(), b"one");
    drop(read);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn rejects_absolute_traversal_nul_and_noncanonical_paths_before_allocation() -> Result<()> {
    let fixture = Fixture::new()?;
    let budget = Budget::unrestricted();
    for path in [
        "",
        ".",
        "/",
        "/note.txt",
        "../note.txt",
        "nested/../note.txt",
        "./note.txt",
        "nested//note.txt",
        "nested/./note.txt",
        "note.txt/",
        "note\0txt",
    ] {
        assert!(
            fixture.read(path, 256, &budget, || Ok(())).is_err(),
            "{path:?}"
        );
        assert!(fixture.stat(path, &budget, || Ok(())).is_err(), "{path:?}");
    }
    assert_eq!(budget.peak.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn casefolded_name_checks_keep_original_restrictions_and_safe_env_examples() {
    for path in [
        ".GIT/config",
        "nested/.RUMI_SNAPSHOTS/a",
        "SECRETS/note.txt",
        ".SSH/config",
        "nested/.AWS/config",
        "nested/.ſsh/config",
        ".env",
        ".ENV.local",
        "nested/CREDENTIALS.json",
        "id_rsa",
        "TOKENS.JSON",
        "toKen",
        "public.KEY",
        "public.Key",
        "public.PEM",
        "public.p12",
        "public.pfx",
        "public.crt",
        ".env.ßample",
    ] {
        assert!(
            validate_original_file_path(path.as_bytes(), false).is_err(),
            "{path}"
        );
    }
    for path in [
        ".env.example",
        ".ENV.SAMPLE",
        ".env.ſample",
        "nested/.env.local.template",
        "資料/雪.txt",
        "nested/token-example.txt",
        "literal\\name.txt",
        "name:one.txt",
    ] {
        assert!(
            validate_original_file_path(path.as_bytes(), false).is_ok(),
            "{path}"
        );
    }
}

#[test]
fn refuses_final_and_parent_symlinks_and_regular_file_substitutes() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = Fixture::new()?;
    outside.write("ordinary.txt", b"synthetic outside fixture")?;
    symlink(
        outside.temp.path().join("ordinary.txt"),
        fixture.temp.path().join("link.txt"),
    )?;
    symlink(outside.temp.path(), fixture.temp.path().join("jump"))?;
    fs::create_dir(fixture.temp.path().join("directory"))?;
    // SAFETY: create only this synthetic FIFO relative to our temporary root.
    let created = unsafe { libc::mkfifoat(fixture.root.as_raw_fd(), c"pipe".as_ptr(), 0o600) };
    assert_eq!(created, 0, "{}", io::Error::last_os_error());
    let budget = Budget::unrestricted();
    for path in [
        "link.txt",
        "jump/ordinary.txt",
        "directory",
        "pipe",
        "absent.txt",
    ] {
        assert!(
            fixture.read(path, 256, &budget, || Ok(())).is_err(),
            "{path}"
        );
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    let non_directory = tempfile::tempfile()?;
    let result = read_original_media_file(
        &non_directory,
        "note.txt",
        256,
        &(budget.clone() as Arc<dyn AllocationBudget>),
        deadline(),
        || Ok(()),
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace descriptor is not a directory"
    );
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn refuses_expiry_and_cancellation_before_and_after_the_native_read() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("note.txt", b"ordinary text")?;
    let budget = Budget::unrestricted();
    let result = read_original_media_file(
        &fixture.root,
        "note.txt",
        256,
        &(budget.clone() as Arc<dyn AllocationBudget>),
        Instant::now(),
        || panic!("expired invocation reached the live guard"),
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "file inspection deadline exceeded"
    );
    assert_eq!(budget.peak.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture
            .read("note.txt", 256, &budget, || anyhow::bail!("cancelled"))
            .unwrap_err()
            .to_string(),
        "cancelled",
    );

    for cancel_at in [1, 2, 3] {
        let budget = Arc::new(Budget::new(64 * 1024 * 1024, 257));
        let mut read_checks = 0;
        let result = fixture.read("note.txt", 256, &budget, || {
            if budget.read_ready.load(Ordering::SeqCst) {
                read_checks += 1;
                ensure!(read_checks < cancel_at, "authority changed at read");
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "authority changed at read");
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn denies_real_capacity_and_releases_all_intermediate_storage() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("note.txt", b"ordinary text")?;
    for limit in [0, 128] {
        let budget = Arc::new(Budget::new(limit, 257));
        let error = fixture
            .read("note.txt", 256, &budget, || Ok(()))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<AllocationError>(),
            Some(&AllocationError::Limit)
        );
        assert!(!budget.read_ready.load(Ordering::SeqCst));
        assert!(budget.peak.load(Ordering::SeqCst) <= limit);
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn shared_bytes_retain_the_original_allocation_owner_until_last_drop() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("note.txt", b"ordinary text")?;
    let budget = Budget::unrestricted();
    let weak = Arc::downgrade(&budget);
    let read = fixture.read("note.txt", 256, &budget, || Ok(()))?;
    let retained = budget.live.load(Ordering::SeqCst);
    let shared = read.bytes.share();
    drop(read);
    assert_eq!(budget.live.load(Ordering::SeqCst), retained);
    drop(budget);
    assert!(weak.upgrade().is_some());
    assert_eq!(shared.as_bytes(), b"ordinary text");
    drop(shared);
    assert!(weak.upgrade().is_none());
    Ok(())
}

#[test]
fn stats_large_file_with_only_small_path_storage_and_no_read_limit() -> Result<()> {
    let fixture = Fixture::new()?;
    let file = File::create(fixture.temp.path().join("large.bin"))?;
    let size = u64::from(u32::MAX) + 8192;
    file.set_len(size)?;
    let budget = Arc::new(Budget::new(1024, 257));
    let stat = fixture.stat("large.bin", &budget, || Ok(()))?;
    assert_eq!(stat.kind, 1);
    assert_eq!(stat.size, size);
    assert_eq!(file.metadata()?.len(), size);
    assert!(!budget.read_ready.load(Ordering::SeqCst));
    assert!(budget.work.load(Ordering::SeqCst) < 1024);
    assert!(budget.peak.load(Ordering::SeqCst) <= 1024);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn stats_directory_and_fifo_without_consuming_pending_bytes() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.temp.path().join("directory"))?;
    // SAFETY: create only a synthetic FIFO below the owned temporary root.
    let created = unsafe { libc::mkfifoat(fixture.root.as_raw_fd(), c"pipe".as_ptr(), 0o600) };
    assert_eq!(created, 0, "{}", io::Error::last_os_error());
    // SAFETY: the borrowed root descriptor and static name are live; open only
    // the synthetic FIFO without following links or creating another path.
    let descriptor = unsafe {
        libc::openat(
            fixture.root.as_raw_fd(),
            c"pipe".as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    assert!(descriptor >= 0, "{}", io::Error::last_os_error());
    // SAFETY: openat returned a new owned descriptor, now owned by this File.
    let mut pipe = unsafe { File::from_raw_fd(descriptor) };
    pipe.write_all(b"unconsumed")?;
    let budget = Budget::unrestricted();
    for (path, kind) in [("directory", 2), ("pipe", 0)] {
        let stat = fixture.stat(path, &budget, || Ok(()))?;
        let metadata = fixture.temp.path().join(path).metadata()?;
        assert_eq!(stat.kind, kind);
        assert_eq!(stat.size, metadata.len());
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    let mut pending = [0; 10];
    pipe.read_exact(&mut pending)?;
    assert_eq!(&pending, b"unconsumed");
    Ok(())
}

#[test]
fn stats_exact_large_and_pre_epoch_modification_nanoseconds() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("time.txt", b"unchanged")?;
    let file = File::open(fixture.temp.path().join("time.txt"))?;
    let budget = Budget::unrestricted();
    // The large value is far beyond exact floating-point integer precision,
    // while remaining inside the physical fixture's signed nanosecond range.
    for (seconds, nanos) in [(-1, 123_456_789), (8_000_000_000, 987_654_321)] {
        let times = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: seconds,
                tv_nsec: nanos,
            },
        ];
        // SAFETY: both timespec values are initialized and remain live while
        // futimens updates this owned synthetic file's timestamps.
        let updated = unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
        assert_eq!(updated, 0, "{}", io::Error::last_os_error());
        let stat = fixture.stat("time.txt", &budget, || Ok(()))?;
        assert_eq!(stat.kind, 1);
        assert_eq!(stat.size, 9);
        assert_eq!(
            stat.modified_ns,
            i128::from(seconds) * 1_000_000_000 + i128::from(nanos),
        );
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[test]
fn stat_refuses_links_non_directory_root_and_unfunded_path_storage() -> Result<()> {
    let fixture = Fixture::new()?;
    let outside = Fixture::new()?;
    outside.write("ordinary.txt", b"synthetic outside fixture")?;
    symlink(
        outside.temp.path().join("ordinary.txt"),
        fixture.temp.path().join("link.txt"),
    )?;
    symlink(outside.temp.path(), fixture.temp.path().join("jump"))?;
    let budget = Budget::unrestricted();
    for path in ["link.txt", "jump/ordinary.txt", "absent.txt"] {
        assert!(fixture.stat(path, &budget, || Ok(())).is_err(), "{path}");
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    let non_directory = tempfile::tempfile()?;
    let result = stat_original_media_file(
        &non_directory,
        "ordinary.txt",
        &(budget.clone() as Arc<dyn AllocationBudget>),
        deadline(),
        || Ok(()),
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "selected Workspace descriptor is not a directory",
    );
    let budget = Arc::new(Budget::new(0, 0));
    let error = fixture
        .stat("ordinary.txt", &budget, || Ok(()))
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<AllocationError>(),
        Some(&AllocationError::Limit),
    );
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn stat_checks_expiry_and_cancellation_around_open_and_fstat() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("note.txt", b"ordinary text")?;
    let budget = Budget::unrestricted();
    let result = stat_original_media_file(
        &fixture.root,
        "note.txt",
        &(budget.clone() as Arc<dyn AllocationBudget>),
        Instant::now(),
        || panic!("expired stat reached the live guard"),
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "file inspection deadline exceeded",
    );
    assert_eq!(budget.peak.load(Ordering::SeqCst), 0);
    let mut total_checks = 0;
    fixture.stat("note.txt", &budget, || {
        total_checks += 1;
        Ok(())
    })?;
    assert!(total_checks >= 8);
    for cancel_at in 1..=total_checks {
        let mut checks = 0;
        let result = fixture.stat("note.txt", &budget, || {
            checks += 1;
            ensure!(checks < cancel_at, "authority changed at stat");
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "authority changed at stat");
        assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

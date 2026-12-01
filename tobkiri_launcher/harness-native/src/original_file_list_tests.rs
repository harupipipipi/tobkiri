use super::*;
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tempfile::TempDir;

struct Budget {
    live: AtomicU64,
    limit: u64,
}

impl Budget {
    fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            live: AtomicU64::new(0),
            limit,
        })
    }
}

impl AllocationBudget for Budget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        self.live
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |live| {
                live.checked_add(request.bytes)
                    .filter(|total| *total <= self.limit)
            })
            .map_err(|_| AllocationError::Limit)?;
        Ok(())
    }

    fn release(&self, bytes: u64) {
        let previous = self.live.fetch_sub(bytes, Ordering::SeqCst);
        assert!(previous >= bytes);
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

    fn write(&self, path: &[u8], content: &[u8]) -> Result<()> {
        let path = self.temp.path().join(OsStr::from_bytes(path));
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, content)?;
        Ok(())
    }

    fn list(
        &self,
        directory: &[u8],
        recursive: bool,
        budget: &Arc<Budget>,
        guard: impl FnMut() -> Result<()>,
    ) -> Result<CoreBuffer> {
        list_original_workspace_files(
            &self.root,
            directory,
            recursive,
            &(budget.clone() as Arc<dyn AllocationBudget>),
            Instant::now() + Duration::from_secs(60),
            guard,
        )
    }

    fn search(
        &self,
        directory: &[u8],
        pattern: &str,
        budget: &Arc<Budget>,
        guard: impl FnMut() -> Result<()>,
    ) -> Result<CoreBuffer> {
        search_original_workspace_files(
            &self.root,
            directory,
            pattern,
            &(budget.clone() as Arc<dyn AllocationBudget>),
            Instant::now() + Duration::from_secs(60),
            guard,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    path: Vec<u8>,
    kind: u8,
    size: i64,
}

fn decode(frame: &CoreBuffer) -> Vec<Entry> {
    let bytes = frame.as_bytes();
    let count = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    let mut offset = 4;
    let mut entries = Vec::new();
    for _ in 0..count {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        let path = bytes[offset..offset + length].to_vec();
        offset += length;
        let kind = bytes[offset];
        offset += 1;
        let size = i64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap());
        offset += 8;
        entries.push(Entry { path, kind, size });
    }
    assert_eq!(offset, bytes.len(), "unexpected trailing list wire bytes");
    entries
}

fn decode_search(frame: &CoreBuffer) -> Vec<Vec<u8>> {
    let bytes = frame.as_bytes();
    assert_eq!(bytes[0], 0, "unexpected search status byte");
    let count = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
    let mut offset = 5;
    let mut paths = Vec::new();
    for _ in 0..count {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        paths.push(bytes[offset..offset + length].to_vec());
        offset += length;
    }
    assert_eq!(offset, bytes.len(), "unexpected trailing search wire bytes");
    paths
}

#[test]
fn physical_search_matches_sorted_paths_and_basenames_from_root_or_nested_directory() -> Result<()>
{
    let fixture = Fixture::new()?;
    fixture.write(b"alpha/keep.txt", b"a")?;
    fixture.write(b"alpha/skip.log", b"b")?;
    fixture.write(b"beta/keep.txt", b"c")?;
    let budget = Budget::new(64 * 1024 * 1024);

    let root_matches = decode_search(&fixture.search(b".", "*.txt", &budget, || Ok(()))?);
    assert_eq!(
        root_matches,
        vec![b"alpha/keep.txt".to_vec(), b"beta/keep.txt".to_vec()]
    );
    let nested_matches = decode_search(&fixture.search(b"alpha", "*.txt", &budget, || Ok(()))?);
    assert_eq!(nested_matches, vec![b"alpha/keep.txt".to_vec()]);
    let path_matches = decode_search(&fixture.search(b".", "beta/*", &budget, || Ok(()))?);
    assert_eq!(path_matches, vec![b"beta/keep.txt".to_vec()]);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_search_caps_directory_candidates_before_pattern_filtering() -> Result<()> {
    let fixture = Fixture::new()?;
    fs::create_dir(fixture.temp.path().join("a-dir"))?;
    for index in 0..MAX_RESULTS - 1 {
        File::create(fixture.temp.path().join(format!("b-file-{index:05}.dat")))?;
    }
    fixture.write(b"z-target.txt", b"late candidate")?;
    let budget = Budget::new(64 * 1024 * 1024);
    let matches = decode_search(&fixture.search(b".", "z-target.txt", &budget, || Ok(()))?);
    assert!(matches.is_empty());
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_search_keeps_initial_directory_failures_typed_and_guard_failures_untyped() -> Result<()>
{
    let fixture = Fixture::new()?;
    fixture.write(b"ordinary", b"file")?;
    fixture.write(b"present/child", b"file")?;
    let budget = Budget::new(64 * 1024 * 1024);

    let error = fixture
        .search(b"ordinary", "*", &budget, || Ok(()))
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<OriginalFileSearchFailure>(),
        Some(&OriginalFileSearchFailure::NonDirectory)
    );
    let error = fixture
        .search(b"present/missing", "*", &budget, || Ok(()))
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<OriginalFileSearchFailure>(),
        Some(OriginalFileSearchFailure::Io {
            component: Some(1),
            errno: Some(libc::ENOENT),
        })
    ));
    let error = fixture
        .search(b".", "*", &budget, || {
            Err(anyhow::anyhow!("invocation revoked"))
        })
        .unwrap_err();
    assert!(error.downcast_ref::<OriginalFileSearchFailure>().is_none());
    assert!(error.to_string().contains("invocation revoked"));
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_list_preserves_python_filename_sort_and_output_ownership() -> Result<()> {
    let fixture = Fixture::new()?;
    for name in [b"\xf0\x90\x80\x80".as_slice(), b"z", b"a", b"\xee\x80\x80"] {
        fixture.write(name, b"abc")?;
    }
    // Some Apple volumes reject malformed UTF-8 filenames. The shared path
    // comparator still tests surrogateescape on every platform.
    let has_raw_name = match fs::write(fixture.temp.path().join(OsStr::from_bytes(b"\xff")), b"abc")
    {
        Ok(()) => true,
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => false,
        Err(error) => return Err(error.into()),
    };
    let budget = Budget::new(64 * 1024 * 1024);
    let output = fixture.list(b".", false, &budget, || Ok(()))?;
    let entries = decode(&output);
    let mut expected = vec![b"a".as_slice(), b"z"];
    if has_raw_name {
        expected.push(b"\xff");
    }
    expected.extend([b"\xee\x80\x80".as_slice(), b"\xf0\x90\x80\x80"]);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.as_slice())
            .collect::<Vec<_>>(),
        expected
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.kind == 1 && entry.size == 3)
    );
    assert!(budget.live.load(Ordering::SeqCst) > 0);
    let shared = output.share();
    drop(output);
    assert!(budget.live.load(Ordering::SeqCst) > 0);
    drop(shared);
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_list_repeats_root_scan_and_omits_directories_only_when_recursive() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(b"sub/child", b"data")?;
    fixture.write(b"root-file", b"x")?;
    let budget = Budget::new(64 * 1024 * 1024);
    let first = decode(&fixture.list(b".", false, &budget, || Ok(()))?);
    let second = decode(&fixture.list(b".", false, &budget, || Ok(()))?);
    assert_eq!(first, second);
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].path, b"root-file");
    assert_eq!(first[1].path, b"sub");
    assert_eq!(first[1].kind, 2);
    let recursive = decode(&fixture.list(b".", true, &budget, || Ok(()))?);
    assert_eq!(recursive.len(), 2);
    assert_eq!(recursive[1].path, b"sub/child");
    assert_eq!(recursive[1].kind, 1);
    let nested = decode(&fixture.list(b"sub", false, &budget, || Ok(()))?);
    assert_eq!(nested[0].path, b"sub/child");
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_list_skips_excluded_secret_and_symlink_entries() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(b"ordinary", b"ok")?;
    fixture.write(b"credentials", b"not returned")?;
    fixture.write(b"node_modules/child", b"not returned")?;
    fixture.write(b"target/child", b"not returned")?;
    fixture.write(b"vendor/child", b"not returned")?;
    fixture.write(b".git/config", b"not returned")?;
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("child"), b"outside")?;
    symlink(outside.path(), fixture.temp.path().join("linked-directory"))?;
    symlink(
        outside.path().join("child"),
        fixture.temp.path().join("linked-file"),
    )?;
    let budget = Budget::new(64 * 1024 * 1024);
    for recursive in [false, true] {
        let entries = decode(&fixture.list(b".", recursive, &budget, || Ok(()))?);
        assert_eq!(
            entries,
            vec![Entry {
                path: b"ordinary".to_vec(),
                kind: 1,
                size: 2
            }]
        );
    }
    assert!(
        fixture
            .list(b"linked-directory", true, &budget, || Ok(()))
            .is_err()
    );
    assert!(fixture.list(b"../", false, &budget, || Ok(())).is_err());
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_list_guard_and_directory_budget_failures_propagate() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(b"ordinary", b"ok")?;
    let budget = Budget::new(64 * 1024 * 1024);
    let mut checks = 0;
    let error = fixture
        .list(b".", true, &budget, || {
            checks += 1;
            ensure!(checks < 10, "test invocation revoked");
            Ok(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("test invocation revoked"));
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    let denied = Budget::new(DIRECTORY_STORAGE as u64 - 1);
    let error = fixture.list(b".", true, &denied, || Ok(())).unwrap_err();
    assert!(error.downcast_ref::<AllocationError>().is_some());
    assert_eq!(denied.live.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn physical_recursive_list_caps_selection_before_global_sort_in_lifo_order() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(b"a/otherwise-first", b"a")?;
    for index in 0..=MAX_RESULTS {
        fixture.write(format!("z/{index:05}").as_bytes(), b"")?;
    }
    let budget = Budget::new(64 * 1024 * 1024);
    let entries = decode(&fixture.list(b".", true, &budget, || Ok(()))?);
    assert_eq!(entries.len(), MAX_RESULTS);
    assert_eq!(entries[0].path, b"z/00000");
    assert_eq!(entries[MAX_RESULTS - 1].path, b"z/09999");
    assert!(
        entries
            .iter()
            .all(|entry| entry.kind == 1 && entry.size == 0)
    );
    assert_eq!(budget.live.load(Ordering::SeqCst), 0);
    Ok(())
}

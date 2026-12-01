//! Compare the native File traversal with the original Python owner on disk.

use super::list_original_workspace_files;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tobkiri_canon::{AllocationBudget, AllocationError, AllocationRequest};

// Use the actual legacy File owner. Both sides receive a root already pinned
// for this fixture. Raw Unix paths are recovered through Python's fsencode.
const PYTHON_LIST: &str = r#"
import os
import signal
import struct
import sys
from pathlib import Path

from ecosystem.rumi_file_inspect_pack.runtime.inspect import FileInspectService

signal.alarm(60)
root, directory, recursive = Path(sys.argv[1]), sys.argv[2], sys.argv[3] == 'true'
root_fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    listing = FileInspectService(None)._list(
        root,
        {'directory': directory, 'recursive': recursive, 'workspace_id': 'test'},
        root_fd=root_fd,
    )['items']
finally:
    os.close(root_fd)
output = sys.stdout.buffer
output.write(struct.pack('!I', len(listing)))
for item in listing:
    path = os.fsencode(item['path'])
    kind = 1 if item['is_file'] else 2 if item['is_dir'] else 0
    output.write(struct.pack('!I', len(path)))
    output.write(path)
    output.write(struct.pack('!Bq', kind, item['size']))
"#;

#[derive(Default)]
struct OracleBudget(AtomicU64);

impl AllocationBudget for OracleBudget {
    fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
        self.0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |bytes| {
                bytes
                    .checked_add(request.bytes)
                    .filter(|&value| value <= 64 * 1024 * 1024)
            })
            .map(|_| ())
            .map_err(|_| AllocationError::Limit)
    }

    fn release(&self, bytes: u64) {
        assert!(self.0.fetch_sub(bytes, Ordering::SeqCst) >= bytes);
    }
}

fn compare_with_python(root: &Path, directory: &str, recursive: bool) -> Result<u32> {
    let python = std::env::var_os("TOBKIRI_TEST_LEGACY_PYTHON")
        .context("set TOBKIRI_TEST_LEGACY_PYTHON to the legacy interpreter")?;
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tobkiri_runtime");
    let oracle = Command::new(python)
        .current_dir(runtime)
        .env_remove("OPENAI_API_KEY")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1")
        .args(["-B", "-c", PYTHON_LIST])
        .arg(root)
        .arg(directory)
        .arg(if recursive { "true" } else { "false" })
        .output()?;
    ensure!(
        oracle.status.success(),
        "original File owner failed: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    let root_file = File::open(root)?;
    let counter = Arc::new(OracleBudget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let native = list_original_workspace_files(
        &root_file,
        directory.as_bytes(),
        recursive,
        &budget,
        Instant::now() + Duration::from_secs(30),
        || Ok(()),
    )?;
    let actual = native.as_bytes();
    ensure!(
        actual == oracle.stdout,
        "native File list differs for {directory:?}, recursive={recursive}: lengths {} and {}, first unequal byte {:?}",
        actual.len(),
        oracle.stdout.len(),
        actual.iter().zip(&oracle.stdout).position(|(a, b)| a != b),
    );
    let count = u32::from_be_bytes(actual[..4].try_into()?);
    drop(native);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(count)
}

#[test]
#[ignore = "requires TOBKIRI_TEST_LEGACY_PYTHON with the repository's runtime dependencies"]
fn original_file_list_matches_legacy_paths_and_metadata() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    for directory in ["folder/nested", "build", "folder/.ssh"] {
        fs::create_dir_all(root.join(directory))?;
    }
    for path in [
        "normal.txt",
        "雪😀.txt",
        "a\u{e000}",
        ".env.sample",
        ".env",
        "private.pem",
        "Kubeconfig",
        "folder/keep",
        "folder/nested/deep",
        "folder/.ssh/hidden",
        "build/explicit",
        "Unix\\Name",
    ] {
        fs::write(root.join(path), path.as_bytes())?;
    }
    symlink("normal.txt", root.join("alias"))?;
    symlink("folder", root.join("dir-alias"))?;
    // Some Apple volumes do not permit a malformed UTF-8 filename. On a
    // volume that does, compare its actual raw path with the Python owner.
    match fs::write(root.join(OsStr::from_bytes(b"a\xff")), b"raw Unix name") {
        Ok(()) => {}
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => {}
        Err(error) => return Err(error.into()),
    }
    let fifo = std::ffi::CString::new(root.join("pipe").as_os_str().as_bytes())?;
    // SAFETY: the owned C string stays valid for the call.
    if unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    for (directory, recursive) in [
        (".", false),
        (".", true),
        ("folder", true),
        ("build", false),
    ] {
        assert!(compare_with_python(root, directory, recursive)? > 0);
    }
    Ok(())
}

#[test]
#[ignore = "requires TOBKIRI_TEST_LEGACY_PYTHON with the repository's runtime dependencies"]
fn original_file_list_matches_legacy_recursive_limit_before_final_sort() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    fs::create_dir(root.join("a-first"))?;
    fs::create_dir(root.join("z-last"))?;
    File::create(root.join("a-first/excluded-by-cap"))?;
    File::create(root.join("middle"))?;
    for serial in 0..10_001 {
        File::create(root.join(format!("z-last/{serial:05}")))?;
    }
    assert_eq!(compare_with_python(root, ".", true)?, 10_000);
    Ok(())
}

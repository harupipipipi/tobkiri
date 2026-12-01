//! Compare native File search results with the original Python File owner.

use super::search_original_workspace_files;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::ffi::OsStrExt,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tobkiri_canon::{AllocationBudget, AllocationError, AllocationRequest};

// Exercise the real legacy implementation and recover Unix paths through
// Python's filesystem codec so surrogateescaped names stay byte-exact.
const PYTHON_SEARCH: &str = r#"
import os
import signal
import struct
import sys
from pathlib import Path

from ecosystem.rumi_file_inspect_pack.runtime.inspect import FileInspectService

signal.alarm(60)
if sys.version_info[:2] != (3, 13):
    raise RuntimeError(f'expected isolated CPython 3.13, got {sys.version}')
root, directory, pattern = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
root_fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    matches = FileInspectService(None)._search(
        root,
        {'directory': directory, 'pattern': pattern, 'workspace_id': 'test'},
        root_fd=root_fd,
    )['matches']
finally:
    os.close(root_fd)
output = sys.stdout.buffer
output.write(b'\x00')
output.write(struct.pack('!I', len(matches)))
for match in matches:
    path = os.fsencode(match)
    output.write(struct.pack('!I', len(path)))
    output.write(path)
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

fn compare_with_python(root: &Path, directory: &str, pattern: &str) -> Result<Vec<Vec<u8>>> {
    let python = std::env::var_os("TOBKIRI_TEST_LEGACY_PYTHON")
        .context("set TOBKIRI_TEST_LEGACY_PYTHON to the isolated CPython 3.13")?;
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tobkiri_runtime");
    let oracle = Command::new(python)
        .current_dir(runtime)
        .env_remove("OPENAI_API_KEY")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1")
        .args(["-B", "-c", PYTHON_SEARCH])
        .arg(root)
        .arg(directory)
        .arg(pattern)
        .output()?;
    ensure!(
        oracle.status.success(),
        "original File search failed: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );

    let root_file = File::open(root)?;
    let counter = Arc::new(OracleBudget::default());
    let budget: Arc<dyn AllocationBudget> = counter.clone();
    let native = search_original_workspace_files(
        &root_file,
        directory.as_bytes(),
        pattern,
        &budget,
        Instant::now() + Duration::from_secs(60),
        || Ok(()),
    )?;
    let actual = native.as_bytes();
    ensure!(
        actual == oracle.stdout,
        "native File search differs for directory={directory:?}, pattern={pattern:?}: lengths {} and {}, first unequal byte {:?}",
        actual.len(),
        oracle.stdout.len(),
        actual.iter().zip(&oracle.stdout).position(|(a, b)| a != b),
    );

    let paths = decode_search_reply(actual)?;
    drop(native);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
    Ok(paths)
}

fn decode_search_reply(reply: &[u8]) -> Result<Vec<Vec<u8>>> {
    ensure!(reply.first() == Some(&0), "search reply tag is not zero");
    let mut offset = 1;
    let count = take_u32(reply, &mut offset)? as usize;
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        let length = take_u32(reply, &mut offset)? as usize;
        let end = offset
            .checked_add(length)
            .context("search reply path length overflow")?;
        ensure!(end <= reply.len(), "truncated search reply path");
        paths.push(reply[offset..end].to_vec());
        offset = end;
    }
    ensure!(offset == reply.len(), "trailing bytes in search reply");
    Ok(paths)
}

fn take_u32(bytes: &[u8], offset: &mut usize) -> Result<u32> {
    let end = (*offset)
        .checked_add(4)
        .context("search reply offset overflow")?;
    let value = u32::from_be_bytes(
        bytes
            .get(*offset..end)
            .context("truncated search reply integer")?
            .try_into()?,
    );
    *offset = end;
    Ok(value)
}

#[test]
#[ignore = "requires TOBKIRI_TEST_LEGACY_PYTHON with isolated CPython 3.13 and runtime dependencies"]
fn original_file_search_matches_legacy_filters_and_fnmatch_patterns() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    for directory in [
        "src/nested",
        "src/other",
        "Case",
        "unicode",
        ".git",
        "build",
        ".ssh",
    ] {
        fs::create_dir_all(root.join(directory))?;
    }
    for path in [
        "src/nested/needle",
        "src/nested/needle.txt",
        "src/nested/a.txt",
        "src/nested/b.txt",
        "src/nested/c.txt",
        "src/nested/[ab].txt",
        "src/nested/literal[.txt",
        "src/nested/CaseSensitive.TXT",
        "src/other/needle",
        "src/other/ordinary.bin",
        "Case/UPPER.TXT",
        "unicode/雪.txt",
        "unicode/雪😀.txt",
        "unicode/Straße.TXT",
        "unicode/İtem.txt",
        ".git/hidden.txt",
        "build/hidden.txt",
        ".ssh/hidden.txt",
    ] {
        fs::write(root.join(path), path.as_bytes())?;
    }

    // A basename-only pattern and a directory-qualified pattern exercise the
    // two predicates used by _search. Bracket, malformed-bracket, case, and
    // Unicode vectors cover fnmatch details on a real directory tree.
    for pattern in [
        "needle",
        "src/nested/*",
        "src/other/*.bin",
        "[ab].txt",
        "[[]ab].txt",
        "literal[.txt",
        "CaseSensitive.TXT",
        "casesensitive.txt",
        "*.txt",
        "*.TXT",
        "[雪].txt",
        "雪😀.txt",
        "Straße.TXT",
        "STRASSE.TXT",
        "İtem.txt",
    ] {
        compare_with_python(root, ".", pattern)?;
    }

    assert_eq!(
        compare_with_python(root, "src/nested", "needle")?,
        vec![b"src/nested/needle".to_vec()],
    );

    Ok(())
}

#[test]
#[ignore = "requires TOBKIRI_TEST_LEGACY_PYTHON with isolated CPython 3.13 and runtime dependencies"]
fn original_file_search_matches_legacy_raw_unix_names_when_supported() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    let raw_name = b"raw-\xff.txt";
    let raw_path = root.join(OsStr::from_bytes(raw_name));
    let raw_supported = match fs::write(&raw_path, b"raw Unix name") {
        Ok(()) => true,
        Err(error) if matches!(error.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => {
            false
        }
        Err(error) => return Err(error.into()),
    };

    let paths = compare_with_python(root, ".", "*")?;
    if raw_supported {
        ensure!(
            paths.iter().any(|path| path == raw_name),
            "raw Unix filename was not returned byte-for-byte"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires TOBKIRI_TEST_LEGACY_PYTHON with isolated CPython 3.13 and runtime dependencies"]
fn original_file_search_applies_traversal_cap_before_matching() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    for serial in 0..10_000 {
        File::create(root.join(format!("a-{serial:05}.dat")))?;
    }
    File::create(root.join("z-target.txt"))?;

    let paths = compare_with_python(root, ".", "z-target.txt")?;
    ensure!(
        paths.is_empty(),
        "the path after the 10,000-candidate traversal cap was searched"
    );
    Ok(())
}

use super::*;
use std::{
    fs,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt, fs::symlink},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn fixture() -> (tempfile::TempDir, DataRoot, Cas) {
    let temp = tempfile::tempdir().unwrap();
    let root = DataRoot::open(temp.path().canonicalize().unwrap()).unwrap();
    let cas = Cas::new(root.clone());
    (temp, root, cas)
}

fn object_path(root: &DataRoot, digest: &Digest) -> PathBuf {
    root.path().join("cas/sha256").join(digest.hex())
}

fn assert_no_pending_files(root: &DataRoot) {
    let directory = root.path().join("cas/sha256");
    if !directory.exists() {
        return;
    }
    assert!(fs::read_dir(directory).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-")
    }));
}

#[test]
fn put_pinned_streams_exact_bytes_publishes_atomically_and_retries() {
    let (_temp, root, cas) = fixture();
    let data = b"a large-enough fixture for chunked CAS input";
    let digest = Digest::hash(data);
    let mut source: &[u8] = data;
    cas.put_pinned(&digest, data.len() as u64, &mut source)
        .unwrap();
    assert!(source.is_empty());
    assert_eq!(cas.get(&digest, data.len()).unwrap(), data);
    assert_eq!(
        fs::symlink_metadata(object_path(&root, &digest))
            .unwrap()
            .nlink(),
        1
    );

    let observed = cas
        .inspect_pinned(&digest, data.len() as u64, |reader, bytes| {
            assert_eq!(bytes, data.len() as u64);
            let mut prefix = [0; 5];
            reader.read_exact(&mut prefix).unwrap();
            prefix
        })
        .unwrap();
    assert_eq!(&observed, &data[..5]);

    let called = Arc::new(AtomicBool::new(false));
    let callback_called = called.clone();
    assert!(matches!(
        cas.inspect_pinned(&digest, 1, move |_, _| {
            callback_called.store(true, Ordering::SeqCst);
        }),
        Err(StoreError::Quota)
    ));
    assert!(!called.load(Ordering::SeqCst));

    let mut retry: &[u8] = data;
    cas.put_pinned(&digest, data.len() as u64, &mut retry)
        .unwrap();
    assert_no_pending_files(&root);

    let legacy = b"existing in-memory put behavior";
    let legacy_digest = cas.put(legacy).unwrap();
    assert_eq!(cas.get(&legacy_digest, legacy.len()).unwrap(), legacy);
}

struct FailingSource {
    yielded: bool,
}

impl Read for FailingSource {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.yielded {
            return Err(io::Error::other("fixture source failure"));
        }
        self.yielded = true;
        output[0] = b'x';
        Ok(1)
    }
}

#[test]
fn put_pinned_rejects_short_extra_bad_hash_and_read_errors_without_temps() {
    let (_temp, root, cas) = fixture();
    let data = b"data";
    let digest = Digest::hash(data);

    let mut short: &[u8] = b"dat";
    assert!(
        cas.put_pinned(&digest, data.len() as u64, &mut short)
            .is_err()
    );
    let mut extra: &[u8] = b"data!";
    assert!(
        cas.put_pinned(&digest, data.len() as u64, &mut extra)
            .is_err()
    );
    let mut bad_digest_source: &[u8] = data;
    assert!(
        cas.put_pinned(
            &Digest::hash(b"else"),
            data.len() as u64,
            &mut bad_digest_source
        )
        .is_err()
    );
    let mut failing = FailingSource { yielded: false };
    assert!(
        cas.put_pinned(&digest, data.len() as u64, &mut failing)
            .is_err()
    );

    assert!(!object_path(&root, &digest).exists());
    assert_no_pending_files(&root);
}

#[test]
fn inspect_and_put_fail_closed_on_corruption_then_allow_recovery() {
    let (temp, root, cas) = fixture();
    let data = b"recovery fixture";
    let digest = Digest::hash(data);
    let mut source: &[u8] = data;
    cas.put_pinned(&digest, data.len() as u64, &mut source)
        .unwrap();
    drop(cas);

    let object = object_path(&root, &digest);
    fs::write(&object, b"tampered bytes").unwrap();
    let reopened = DataRoot::open_existing(temp.path().canonicalize().unwrap()).unwrap();
    let reopened_cas = Cas::new(reopened.clone());
    let callback_called = Arc::new(AtomicBool::new(false));
    let marker = callback_called.clone();
    assert!(matches!(
        reopened_cas.inspect_pinned(&digest, 1024, move |_, _| {
            marker.store(true, Ordering::SeqCst);
        }),
        Err(StoreError::Conflict(_))
    ));
    assert!(callback_called.load(Ordering::SeqCst));

    let mut retry: &[u8] = data;
    assert!(matches!(
        reopened_cas.put_pinned(&digest, data.len() as u64, &mut retry),
        Err(StoreError::Conflict(_))
    ));
    assert_no_pending_files(&reopened);

    fs::remove_file(&object).unwrap();
    let mut repaired: &[u8] = data;
    reopened_cas
        .put_pinned(&digest, data.len() as u64, &mut repaired)
        .unwrap();
    assert_eq!(reopened_cas.get(&digest, data.len()).unwrap(), data);
}

#[test]
fn inspect_and_put_reject_symlinks_and_nonregular_entries_without_blocking() {
    let (_temp, root, cas) = fixture();
    let data = b"symlink fixture";
    let digest = Digest::hash(data);
    let object = object_path(&root, &digest);
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    let target = root.path().join("target");
    fs::write(&target, data).unwrap();
    symlink(&target, &object).unwrap();

    assert!(matches!(
        cas.inspect_pinned(&digest, 1024, |_, _| ()),
        Err(StoreError::Denied(_))
    ));
    let mut source: &[u8] = data;
    assert!(
        cas.put_pinned(&digest, data.len() as u64, &mut source)
            .is_err()
    );
    assert_no_pending_files(&root);

    fs::remove_file(&object).unwrap();
    let fifo = std::ffi::CString::new(object.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(matches!(
        cas.inspect_pinned(&digest, 1024, |_, _| ()),
        Err(StoreError::Denied(_))
    ));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn simultaneous_pinned_and_legacy_publishers_reuse_one_verified_object() {
    let (_temp, root, cas) = fixture();
    let data = [b'X'; 128 * 1024];
    let digest = Digest::hash(&data);
    let begin = std::sync::Barrier::new(2);

    std::thread::scope(|scope| {
        let pinned = scope.spawn(|| {
            begin.wait();
            cas.put_pinned(&digest, data.len() as u64, &mut data.as_slice())
                .unwrap();
        });
        begin.wait();
        assert_eq!(cas.put(&data).unwrap(), digest);
        pinned.join().unwrap();
    });
    assert_eq!(cas.get(&digest, data.len()).unwrap(), data);
    assert_no_pending_files(&root);
}

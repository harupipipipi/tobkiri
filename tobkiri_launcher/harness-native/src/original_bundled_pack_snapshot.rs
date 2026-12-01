//! The original Pack control content digest and manifest read for a bundled ID.
use super::external_catalog_content_source::open_bundled_directory;
use super::external_catalog_control_revision::CanonicalDigest;
use super::external_catalog_inventory::{
    Member, PATH_BYTES, PATH_DEPTH, READ_CHUNK, hash_contents, members, metadata_identity,
    open_child, path_points, stat_child, stat_identity,
};
use super::*;
use std::ffi::OsStr;
use tobkiri_canon::Digest;

const STAGE: OriginalAuthorityStage = OriginalAuthorityStage::Source;
const MISMATCH: &str = "core_runtime.pack_control_v4.PackControlDigestMismatch";
const CHANGED: &str = "cataloged Pack changed while reading";

/// Hash all regular files covered by the approval, in Python's canonical JSON format.
pub(super) fn content_digest<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    runtime: &Path,
    id: &str,
) -> Result<Digest> {
    let (root, directory, _path_funding) = open_bundled_directory(op, runtime, id)?;
    let result = (|| {
        let _scratch = op.reserve(STAGE, PATH_BYTES + READ_CHUNK)?;
        let mut path = Vec::new();
        let mut chunk = Vec::new();
        path.try_reserve_exact(PATH_BYTES).map_err(capacity)?;
        chunk.try_reserve_exact(READ_CHUNK).map_err(capacity)?;
        if path.capacity() != PATH_BYTES || chunk.capacity() != READ_CHUNK {
            return Err(capacity(()));
        }
        chunk.resize(READ_CHUNK, 0);
        let mut scan = Scan {
            op,
            budget,
            path,
            chunk,
            files: Vec::new(),
            funding: op.reserve(STAGE, 1)?,
            invalid_text: false,
        };
        let before = directory.metadata().map_err(io)?;
        let skip_root = root
            .components()
            .any(|part| part.as_os_str() == "__pycache__");
        scan.walk(&directory, 0, skip_root)?;
        check_root(op, &root, &before)?;
        scan.finish(id)
    })();
    finish_scope(result, directory.close().map_err(io))
}

/// Read the currently installed v4 manifest at the original approval stage.
pub(super) fn artifact_digest<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    budget: &Arc<dyn AllocationBudget>,
    runtime: &Path,
    id: &str,
) -> Result<Digest> {
    let (root, directory, _path_funding) = open_bundled_directory(op, runtime, id)?;
    let result = (|| {
        let before = directory.metadata().map_err(io)?;
        let invalid = |error| {
            if physical_boundary(&error) {
                error
            } else {
                caused(raw(MISMATCH, "Pack v4 manifest is invalid"), error)
            }
        };
        let bytes = read_artifact_definition(op, &directory, &root, c"pack.v4.json", budget)
            .map_err(invalid)?;
        let manifest = compiler::read_manifest(&bytes, op, budget).map_err(invalid)?;
        let doc = manifest.document();
        let pack = doc.get(doc.root, "pack").expect("validated Pack manifest");
        if !registry_text(doc, pack, "id").is(id) {
            return Err(raw(MISMATCH, "Pack v4 manifest identity is inconsistent"));
        }
        let digest = json_projection_text(registry_text(doc, pack, "artifact_digest"), budget)?;
        let digest = Digest::parse(digest.as_str().expect("validated Pack digest"))
            .map_err(|_| raw(MISMATCH, "Pack v4 manifest is invalid"))?;
        check_root(op, &root, &before)?;
        Ok(digest)
    })();
    finish_scope(result, directory.close().map_err(io))
}

struct FileDigest {
    path: CoreValue,
    digest: Digest,
}

struct Scan<'a, 'host, S> {
    op: &'a Operation<'host, S>,
    budget: &'a Arc<dyn AllocationBudget>,
    path: Vec<u8>,
    chunk: Vec<u8>,
    files: Vec<FileDigest>,
    funding: NativeSetupReservation,
    invalid_text: bool,
}

impl<S: OriginalAuthorityOwner> Scan<'_, '_, S> {
    fn walk(&mut self, directory: &TrackedFile, depth: usize, skip: bool) -> Result<()> {
        if depth > PATH_DEPTH {
            return Err(capacity(()));
        }
        let _frame = self.op.reserve(STAGE, 4096)?;
        self.op.check(STAGE)?;
        let before = directory.metadata().map_err(io)?;
        let mut names = members(self.op, self.budget, directory, false)?;
        let max_name = names
            .iter()
            .map(|row| row.name.as_bytes().len())
            .max()
            .unwrap_or(0);
        self.charge_sort(names.len(), max_name)?;
        names.value.sort_unstable_by(|left, right| {
            path_points(left.name.as_bytes()).cmp(path_points(right.name.as_bytes()))
        });
        for member in names.iter() {
            self.op.check(STAGE)?;
            let kind = member.listed.st_mode & libc::S_IFMT;
            if kind == libc::S_IFLNK {
                return Err(raw(MISMATCH, "cataloged Pack contains a symlink"));
            }
            if kind != libc::S_IFREG {
                continue;
            }
            if skip || cached_file(member.name.as_bytes()) {
                let current =
                    stat_child(directory, &member.name, libc::AT_SYMLINK_NOFOLLOW).map_err(io)?;
                if current.st_mode & libc::S_IFMT != libc::S_IFREG
                    || stat_identity(&current) != stat_identity(&member.listed)
                {
                    return Err(raw(MISMATCH, CHANGED));
                }
                continue;
            }
            let old = self.push_path(member)?;
            self.read_file(directory, member)?;
            self.path.truncate(old);
        }
        // The original scandir loop pushes directories in ascending order
        // and visits the last one first after closing the directory stream.
        for member in names
            .iter()
            .rev()
            .filter(|row| row.listed.st_mode & libc::S_IFMT == libc::S_IFDIR)
        {
            self.op.check(STAGE)?;
            let child =
                open_child(self.op, directory, &member.name, libc::O_DIRECTORY).map_err(io)?;
            let result = (|| {
                let opened = child.metadata().map_err(io)?;
                if metadata_identity(&opened) != stat_identity(&member.listed) {
                    return Err(raw(MISMATCH, CHANGED));
                }
                let old = self.push_path(member)?;
                self.walk(
                    &child,
                    depth + 1,
                    skip || member.name.as_bytes() == b"__pycache__",
                )?;
                self.path.truncate(old);
                check_member(directory, member, &opened)?;
                Ok(())
            })();
            finish_scope(result, child.close().map_err(io))?;
        }
        self.op.check(STAGE)?;
        if !same_metadata(&before, &directory.metadata().map_err(io)?) {
            return Err(raw(MISMATCH, CHANGED));
        }
        Ok(())
    }

    fn push_path(&mut self, member: &Member) -> Result<usize> {
        let old = self.path.len();
        let name = member.name.as_bytes();
        let next = old + usize::from(old != 0) + name.len();
        if next > PATH_BYTES {
            return Err(capacity(()));
        }
        charge(self.op, self.budget, next)?;
        if old != 0 {
            self.path.push(b'/');
        }
        self.path.extend_from_slice(name);
        Ok(old)
    }

    fn read_file(&mut self, directory: &TrackedFile, member: &Member) -> Result<()> {
        let mut file = open_child(self.op, directory, &member.name, 0).map_err(io)?;
        let result = (|| {
            let before = file.metadata().map_err(io)?;
            if !before.is_file() || metadata_identity(&before) != stat_identity(&member.listed) {
                return Err(raw(MISMATCH, CHANGED));
            }
            let (digest, len) = hash_contents(
                self.op,
                self.budget,
                &mut file,
                &mut self.chunk,
                before.len(),
                || raw(MISMATCH, CHANGED),
            )?;
            if len != before.len() || !same_metadata(&before, &file.metadata().map_err(io)?) {
                return Err(raw(MISMATCH, CHANGED));
            }
            check_member(directory, member, &before)?;
            let Ok(name) = std::str::from_utf8(&self.path) else {
                // Python decodes filesystem bytes using surrogateescape and
                // rejects such names when it finally UTF-8 encodes the map.
                self.invalid_text = true;
                return Ok(());
            };
            let path = CoreValue::string(name, self.budget).map_err(capacity)?;
            self.push_file(FileDigest { path, digest })
        })();
        finish_scope(result, file.close().map_err(io))
    }

    fn push_file(&mut self, entry: FileDigest) -> Result<()> {
        let current = self.files.capacity();
        if self.files.len() == current {
            let next = current.max(4).checked_mul(2).ok_or_else(|| capacity(()))?;
            let bytes = (current + next)
                .checked_mul(size_of::<FileDigest>())
                .ok_or_else(|| capacity(()))?;
            self.funding.resize(bytes as u64).map_err(capacity)?;
            self.files
                .try_reserve_exact(next - current)
                .map_err(capacity)?;
            if self.files.capacity() != next {
                return Err(capacity(()));
            }
            self.funding
                .resize((next * size_of::<FileDigest>()) as u64)
                .map_err(capacity)?;
        }
        self.files.push(entry);
        Ok(())
    }

    fn charge_sort(&self, count: usize, longest: usize) -> Result<()> {
        charge(
            self.op,
            self.budget,
            count
                .saturating_mul(usize::BITS as usize)
                .saturating_mul(longest + 1),
        )
    }

    fn finish(mut self, id: &str) -> Result<Digest> {
        if self.invalid_text {
            return Err(raw(
                "builtins.UnicodeEncodeError",
                "Pack path cannot be encoded as UTF-8",
            ));
        }
        if self.files.is_empty() {
            return Err(raw(MISMATCH, "cataloged Pack has no verifiable artifacts"));
        }
        let longest = self
            .files
            .iter()
            .filter_map(|row| row.path.as_str())
            .map(str::len)
            .max()
            .unwrap_or(0);
        self.charge_sort(self.files.len(), longest)?;
        self.files
            .sort_unstable_by(|left, right| left.path.as_str().cmp(&right.path.as_str()));
        // Hash the map incrementally. The invocation funds paths and hashes,
        // and bounds work, while the encoded map does not need to fit a frame.
        let mut hash = CanonicalDigest::with_limit(usize::MAX);
        hash.write(self.op, self.budget, b"{\"files\":{")?;
        for (index, row) in self.files.iter().enumerate() {
            if index != 0 {
                hash.write(self.op, self.budget, b",")?;
            }
            let path = row.path.encode_guest(self.budget).map_err(capacity)?;
            hash.write(self.op, self.budget, path.as_bytes())?;
            hash.write(self.op, self.budget, b":\"")?;
            hash.write(self.op, self.budget, row.digest.hex().as_bytes())?;
            hash.write(self.op, self.budget, b"\"")?;
        }
        hash.write(self.op, self.budget, b"},\"pack_id\":")?;
        let id = CoreValue::string(id, self.budget)
            .and_then(|id| id.encode_guest(self.budget))
            .map_err(capacity)?;
        hash.write(self.op, self.budget, id.as_bytes())?;
        hash.write(self.op, self.budget, b"}")?;
        Ok(hash.finish())
    }
}

fn cached_file(name: &[u8]) -> bool {
    let path = Path::new(OsStr::from_bytes(name));
    matches!(path.extension().map(OsStr::as_bytes), Some(b"pyc" | b"pyo"))
}

fn check_root<S: OriginalAuthorityOwner>(
    op: &Operation<'_, S>,
    path: &Path,
    before: &fs::Metadata,
) -> Result<()> {
    op.check(STAGE)?;
    let current = Parent::walk(path, &op.cleanup)?;
    let result = current.metadata().map_err(io).and_then(|after| {
        if !same_metadata(before, &after) {
            return Err(raw(MISMATCH, CHANGED));
        }
        Ok(())
    });
    finish_scope(result, current.close().map_err(io))
}

fn check_member(directory: &TrackedFile, member: &Member, before: &fs::Metadata) -> Result<()> {
    let current = stat_child(directory, &member.name, libc::AT_SYMLINK_NOFOLLOW).map_err(io)?;
    if current.st_mode & libc::S_IFMT != member.listed.st_mode & libc::S_IFMT
        || metadata_identity(before) != stat_identity(&current)
        || (before.ctime(), before.ctime_nsec()) != (current.st_ctime, current.st_ctime_nsec)
    {
        return Err(raw(MISMATCH, CHANGED));
    }
    Ok(())
}

fn same_metadata(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    metadata_identity(before) == metadata_identity(after)
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

fn physical_boundary(error: &OriginalAuthorityError) -> bool {
    error.stage == OriginalAuthorityStage::Close
        || matches!(
            error.cause.as_ref(),
            Some(
                OriginalAuthorityCause::Capacity
                    | OriginalAuthorityCause::Deadline
                    | OriginalAuthorityCause::Cancelled
            )
        )
}

fn io(error: std::io::Error) -> OriginalAuthorityError {
    raw_io(error, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::original_authority::definitions::tests::{operation, with_source};
    use std::os::unix::fs::symlink;

    #[tokio::test(flavor = "current_thread")]
    async fn bundled_snapshot_matches_original_pack_control_digest() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let root = source.root.join("ecosystem/fixture");
            for (name, data) in [
                (".pyc", b"dotfile".as_slice()),
                ("nested/quote\"\\.txt", b"actual content"),
                ("nested/日本.txt", "日本".as_bytes()),
                ("slice\n.x", b"new line"),
                ("__pycache__/source.txt", b"ignored nested"),
                ("nested/sample.pyc", b"ignored bytecode"),
                ("nested/sample.pyo", b"ignored optimized"),
                ("nested/keep.PYC", b"included case-sensitive"),
            ] {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, data).unwrap();
            }
            let fifo = CString::new(root.join("ignored_fifo").as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

            let hash = || content_digest(&op, budget, &source.root, "fixture");
            // Run the original _pack_snapshot and _digest on these exact files.
            let expected =
                "sha256:bc93f6a7c0d31fb76c20c38df81e42e7258db5eea53a6df1d69eb02485a52a33";
            assert_eq!(hash().unwrap().as_str(), expected);
            fs::write(root.join("__pycache__/source.txt"), b"rewritten").unwrap();
            fs::write(root.join("nested/sample.pyc"), b"rewritten").unwrap();
            assert_eq!(hash().unwrap().as_str(), expected);

            symlink("../nested", root.join("__pycache__/link.pyc")).unwrap();
            assert_eq!(
                hash().unwrap_err().message,
                "cataloged Pack contains a symlink"
            );
            fs::remove_file(root.join("__pycache__/link.pyc")).unwrap();
            fs::write(root.join("nested/keep.PYC"), b"new approved contents").unwrap();
            assert_ne!(hash().unwrap().as_str(), expected);
            assert!(read.receipt().verified());
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bundled_snapshot_requires_a_physical_root_and_verifiable_files() {
        with_source(|source, read, cancellation, budget| {
            let op = operation(read, source, cancellation);
            let root = source.root.join("ecosystem/fixture");
            fs::create_dir_all(root.join("__pycache__")).unwrap();
            fs::write(root.join("__pycache__/ignored"), b"contents").unwrap();
            fs::write(root.join("ignored.pyc"), b"contents").unwrap();
            let hash = |id| content_digest(&op, budget, &source.root, id);
            assert_eq!(
                hash("fixture").unwrap_err().message,
                "cataloged Pack has no verifiable artifacts"
            );
            symlink(&root, source.root.join("ecosystem/alias")).unwrap();
            assert_eq!(hash("alias").unwrap_err().class, BOUNDARY_ERROR);
            assert_eq!(hash("../fixture").unwrap_err().class, BOUNDARY_ERROR);
            assert!(read.receipt().verified());
        });
    }
}

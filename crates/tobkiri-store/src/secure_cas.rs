use super::Cas;
use crate::StoreError;
use std::io::Read;
use tobkiri_canon::Digest;

#[cfg(unix)]
use sha2::{Digest as Sha2Digest, Sha256};
#[cfg(unix)]
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::Write,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::PathBuf,
};

#[cfg(unix)]
struct PendingCasFile<'a> {
    directory: &'a File,
    name: CString,
    file: File,
    temporary_exists: bool,
}

#[cfg(unix)]
impl<'a> PendingCasFile<'a> {
    fn create(directory: &'a File) -> Result<Self, StoreError> {
        let name = super::temporary_name()?;
        let name_c = super::cstring(&name)?;
        let file = super::open_file(directory, &name, true, true)?;
        Ok(Self {
            directory,
            name: name_c,
            file,
            temporary_exists: true,
        })
    }

    fn verify_published_identity(
        &self,
        target: &CStr,
        expected_bytes: u64,
    ) -> Result<(), StoreError> {
        let opened = self.file.metadata()?;
        let named = super::stat_entry(self.directory, target)
            .map_err(super::existing_source_recheck_error)?;
        let owner = unsafe { libc::geteuid() };
        if !opened.is_file()
            || opened.len() != expected_bytes
            || opened.uid() != owner
            || opened.nlink() != 1
            || !super::same_source_entry(&named, &opened)?
        {
            return Err(super::existing_source_changed());
        }
        Ok(())
    }

    fn discard_temp_sync(&mut self) -> Result<(), StoreError> {
        if self.temporary_exists {
            let status =
                unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
            if status != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error.into());
                }
            }
            self.temporary_exists = false;
            self.directory.sync_all()?;
        }
        Ok(())
    }

    fn mark_published(&mut self) {
        self.temporary_exists = false;
    }
}

#[cfg(unix)]
impl Drop for PendingCasFile<'_> {
    fn drop(&mut self) {
        if self.temporary_exists {
            unsafe {
                libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0);
            }
            let _ = self.directory.sync_all();
        }
    }
}

#[cfg(unix)]
struct CasPinnedReader<'a> {
    file: &'a mut File,
    remaining: u64,
    hash: Sha256,
}

#[cfg(unix)]
impl Read for CasPinnedReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || output.is_empty() {
            return Ok(0);
        }
        let length = usize::try_from(self.remaining.min(output.len() as u64))
            .expect("bounded CAS read fits the output slice");
        let count = loop {
            match self.file.read(&mut output[..length]) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        if count > 0 {
            self.remaining -= count as u64;
            self.hash.update(&output[..count]);
        }
        Ok(count)
    }
}

#[cfg(unix)]
fn inspect_pinned_at<R>(
    directory: &File,
    name: &CStr,
    digest: &Digest,
    max: u64,
    inspect: impl FnOnce(&mut dyn Read, u64) -> R,
) -> Result<R, StoreError> {
    let mut snapshot = super::open_existing_owned_at(directory, name)?;
    let bytes = snapshot.metadata.len();
    if bytes > max {
        snapshot.verify_current(directory, name)?;
        return Err(StoreError::Quota);
    }
    let (value, actual_digest) = {
        let mut reader = CasPinnedReader {
            file: &mut snapshot.file,
            remaining: bytes,
            hash: Sha256::new(),
        };
        let value = inspect(&mut reader, bytes);
        std::io::copy(&mut reader, &mut std::io::sink())?;
        if reader.remaining != 0 {
            return Err(super::existing_source_changed());
        }
        (value, Digest::from_sha256(reader.hash.finalize().into()))
    };
    let mut extra = [0; 1];
    loop {
        match snapshot.file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(super::existing_source_changed()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    snapshot.verify_current(directory, name)?;
    if actual_digest != *digest {
        return Err(StoreError::Conflict("CAS bytes do not match digest".into()));
    }
    Ok(value)
}

impl Cas {
    /// Stream exactly the pinned byte count and EOF into the immutable CAS.
    /// The hash and size are verified before the no-replace publication.
    pub fn put_pinned(
        &self,
        digest: &Digest,
        bytes: u64,
        source: &mut dyn Read,
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            use std::io::ErrorKind;

            let path = PathBuf::from("cas/sha256").join(digest.hex());
            let (directory, last) = self.root.parent(&path, true)?;
            let target = super::cstring(&last)?;
            let mut pending = PendingCasFile::create(&directory)?;
            let mut hash = Sha256::new();
            let mut remaining = bytes;
            let mut buffer = [0_u8; 64 * 1024];
            while remaining > 0 {
                let length = usize::try_from(remaining.min(buffer.len() as u64))
                    .expect("bounded CAS write fits the transfer buffer");
                let count = loop {
                    match source.read(&mut buffer[..length]) {
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        result => break result?,
                    }
                };
                if count == 0 {
                    return Err(StoreError::Invalid(
                        "CAS source ended before its pinned length".into(),
                    ));
                }
                hash.update(&buffer[..count]);
                pending.file.write_all(&buffer[..count])?;
                remaining -= count as u64;
            }
            let mut extra = [0; 1];
            loop {
                match source.read(&mut extra) {
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Ok(0) => break,
                    Ok(_) => {
                        return Err(StoreError::Invalid(
                            "CAS source exceeds its pinned length".into(),
                        ));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if Digest::from_sha256(hash.finalize().into()) != *digest {
                return Err(StoreError::Invalid(
                    "CAS source does not match its pinned digest".into(),
                ));
            }
            pending.file.sync_all()?;

            let mut retries = 0;
            loop {
                match super::rename_noreplace(&directory, &pending.name, &directory, &target) {
                    Ok(()) => {
                        pending.mark_published();
                        directory.sync_all()?;
                        pending.verify_published_identity(&target, bytes)?;
                        inspect_pinned_at(&directory, &target, digest, bytes, |_, _| ())?;
                        return Ok(());
                    }
                    Err(StoreError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                        match inspect_pinned_at(&directory, &target, digest, bytes, |_, n| n) {
                            Ok(existing_bytes) if existing_bytes == bytes => {
                                pending.discard_temp_sync()?;
                                return Ok(());
                            }
                            Ok(_) | Err(StoreError::Quota) => {
                                return Err(StoreError::Conflict(
                                    "existing CAS object has a different length".into(),
                                ));
                            }
                            Err(StoreError::NotFound) if retries < 3 => retries += 1,
                            Err(StoreError::NotFound) => {
                                return Err(StoreError::Conflict(
                                    "existing CAS object disappeared during publication".into(),
                                ));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (digest, bytes, source);
            Err(StoreError::Unavailable("nofollow CAS unavailable".into()))
        }
    }

    /// Inspect one pinned CAS object through a bounded stream from a single
    /// safe descriptor. The callback's value is released only after full
    /// length, stable-entry, EOF and SHA-256 verification.
    pub fn inspect_pinned<R>(
        &self,
        digest: &Digest,
        max: u64,
        inspect: impl FnOnce(&mut dyn Read, u64) -> R,
    ) -> Result<R, StoreError> {
        #[cfg(unix)]
        {
            let path = PathBuf::from("cas/sha256").join(digest.hex());
            let (directory, last) = self
                .root
                .parent(&path, false)
                .map_err(super::existing_source_error)?;
            let name = super::cstring(&last)?;
            inspect_pinned_at(&directory, &name, digest, max, inspect)
        }
        #[cfg(not(unix))]
        {
            let _ = (digest, max, inspect);
            Err(StoreError::Unavailable("nofollow CAS unavailable".into()))
        }
    }
}

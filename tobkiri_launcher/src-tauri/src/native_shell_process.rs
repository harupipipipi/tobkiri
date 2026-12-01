//! A process-bound lifetime for the Shell admitted by the Launcher handoff.

use anyhow::{bail, ensure, Context, Result};
use objc2::rc::autoreleasepool;
use objc2_foundation::{NSBundle, NSString};
use std::{
    ffi::{CStr, OsStr},
    fs,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use crate::shell_handoff::ShellProcessIdentity;

/// The process named by an admission receipt, independently checked against
/// the kernel and the verified artifact's executable. This captures lifetime
/// only. It does not attest that the WebView has loaded its page.
#[derive(Debug)]
pub(crate) struct AdmittedShellProcess {
    identity: ShellProcessIdentity,
    watch: Mutex<Option<OwnedFd>>,
}

impl AdmittedShellProcess {
    pub(crate) fn adopt(identity: ShellProcessIdentity, artifact: &Path) -> Result<Self> {
        let executable = verified_bundle_executable(artifact)?;
        let process = Self::register(identity)?;
        ensure!(
            process_executable(identity.pid())?.canonicalize()? == executable
                && process.is_current(),
            "Shell admission does not identify the verified artifact process"
        );
        Ok(process)
    }

    #[cfg(test)]
    pub(crate) fn watch_test_process(pid: u32) -> Result<Self> {
        let observed = crate::shell_handoff::process_identity(pid)?;
        Self::register(ShellProcessIdentity::from_test_observation(
            pid,
            observed.start_tvsec,
            observed.start_tvusec,
        ))
    }

    fn register(identity: ShellProcessIdentity) -> Result<Self> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error())
                .context("cannot watch admitted Shell process");
        }
        let watch = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(watch.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(std::io::Error::last_os_error())
                .context("cannot secure Shell process watch");
        }
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        event.ident = identity.pid() as _;
        event.filter = libc::EVFILT_PROC;
        event.flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT;
        event.fflags = libc::NOTE_EXIT | libc::NOTE_EXEC;
        let result = unsafe {
            libc::kevent(
                watch.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error())
                .context("cannot register admitted Shell process");
        }
        let process = Self {
            identity,
            watch: Mutex::new(Some(watch)),
        };
        // Registration binds a kernel process object. Recheck its start time
        // after registration to rule out PID reuse during admission.
        ensure!(
            process.is_current(),
            "admitted Shell process is no longer current"
        );
        Ok(process)
    }

    pub(crate) fn is_current(&self) -> bool {
        let Ok(mut watch) = self.watch.lock() else {
            return false;
        };
        let Some(fd) = watch.as_ref() else {
            return false;
        };
        let current = self.identity.verify_live().is_ok() && no_process_transition(fd);
        if !current {
            // A consumed transition is sticky. A subsequent account lookup
            // must never revive this exact presentation after exit or exec.
            watch.take();
        }
        current
    }
}

fn no_process_transition(watch: &OwnedFd) -> bool {
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::kevent(
            watch.as_raw_fd(),
            std::ptr::null(),
            0,
            &mut event,
            1,
            &timeout,
        ) == 0
    }
}

fn verified_bundle_executable(bundle: &Path) -> Result<PathBuf> {
    let bundle = bundle.canonicalize()?;
    ensure!(
        bundle.is_dir() && bundle.extension() == Some(OsStr::new("app")),
        "Shell artifact is not an application bundle"
    );
    let executable = autoreleasepool(|_| {
        let path = bundle
            .to_str()
            .context("Shell bundle path is unavailable")?;
        let package = NSBundle::bundleWithPath(&NSString::from_str(path))
            .context("verified Shell bundle could not be opened")?;
        package
            .executablePath()
            .map(|path| PathBuf::from(path.to_string()))
            .context("verified Shell executable is missing")
    })?;
    let binary_directory = bundle.join("Contents/MacOS");
    ensure!(
        fs::symlink_metadata(&executable)?.file_type().is_file()
            && binary_directory.canonicalize()? == binary_directory,
        "verified Shell executable is not a physical bundle entry"
    );
    // Foundation and libproc can use different spelling for equivalent
    // system roots, such as /var and /private/var.
    let executable = executable.canonicalize()?;
    let relative = executable
        .strip_prefix(&binary_directory)
        .context("verified Shell executable is outside the bundle")?;
    let mut components = relative.components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none(),
        "verified Shell executable is not a physical bundle entry"
    );
    Ok(executable)
}

fn process_executable(pid: u32) -> Result<PathBuf> {
    let mut bytes = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length =
        unsafe { libc::proc_pidpath(pid as i32, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if length <= 0 || length as usize > bytes.len() {
        bail!("admitted Shell executable is unavailable");
    }
    let path =
        CStr::from_bytes_until_nul(&bytes).context("admitted Shell executable path is invalid")?;
    let byte_length = path.to_bytes().len();
    ensure!(
        byte_length != 0 && (byte_length..=byte_length + 1).contains(&(length as usize)),
        "admitted Shell executable path is incomplete"
    );
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    fn observed(pid: u32) -> ShellProcessIdentity {
        let process = crate::shell_handoff::process_identity(pid).unwrap();
        ShellProcessIdentity::from_test_observation(
            process.pid,
            process.start_tvsec,
            process.start_tvusec,
        )
    }

    #[test]
    fn native_shell_admission_requires_the_exact_verified_bundle_executable() {
        let scratch = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "tobkiri-shell-process-{:016x}",
            rand::random::<u64>()
        ));
        let selected = scratch.join("Selected.app");
        let other = scratch.join("Different.app");
        for bundle in [&selected, &other] {
            let contents = bundle.join("Contents");
            fs::create_dir_all(contents.join("MacOS")).unwrap();
            fs::write(
                contents.join("Info.plist"),
                br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.tobkiri.test-shell-process</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>fixture</string>
</dict></plist>"#,
            )
            .unwrap();
            fs::copy("/bin/sleep", contents.join("MacOS/fixture")).unwrap();
        }
        let mut child = Command::new(selected.join("Contents/MacOS/fixture"))
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let identity = observed(child.id());
        let accepted = AdmittedShellProcess::adopt(identity, &selected);
        let rejected = AdmittedShellProcess::adopt(identity, &other);
        child.kill().ok();
        child.wait().unwrap();
        fs::remove_dir_all(scratch).unwrap();

        let accepted = accepted.expect("the observed process ran the selected executable");
        assert!(rejected.is_err());
        assert!(!accepted.is_current());
    }

    #[test]
    fn native_shell_watch_rejects_a_different_birth_time() {
        let identity = observed(std::process::id());
        let wrong = ShellProcessIdentity::from_test_observation(
            identity.pid(),
            identity.start_tvsec().saturating_sub(1),
            identity.start_tvusec(),
        );
        assert!(AdmittedShellProcess::register(wrong).is_err());
        assert!(AdmittedShellProcess::register(identity)
            .unwrap()
            .is_current());
    }

    #[test]
    fn native_shell_watch_expires_even_if_the_admitted_process_execs_without_exiting() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read go && exec /bin/sleep 5"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let process = AdmittedShellProcess::register(observed(child.id())).unwrap();
        assert!(process.is_current());
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"go\n").unwrap();
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(3);
        while process.is_current() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let still_running = child.try_wait().unwrap().is_none();
        child.kill().ok();
        child.wait().unwrap();
        assert!(still_running);
        assert!(!process.is_current());
    }
}

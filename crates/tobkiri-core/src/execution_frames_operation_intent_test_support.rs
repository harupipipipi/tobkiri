//! Finite contention fixtures for the real operation-intent tests.

use super::FactoryAuth;
use std::{
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{TryLockError, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tobkiri_canon::ControlHandle;

const STEP_TIMEOUT: Duration = Duration::from_secs(3);
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn join_finished(worker: JoinHandle<()>, label: &str) -> Result<(), String> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    while !worker.is_finished() {
        if Instant::now() >= deadline {
            return Err(format!(
                "{label}: worker did not exit within {STEP_TIMEOUT:?}"
            ));
        }
        thread::sleep(Duration::from_millis(1));
    }
    worker
        .join()
        .map_err(|_| format!("{label}: worker panicked"))
}

/// Isolate synchronous lock regressions from the test thread's watchdog.
pub(super) fn run_with_watchdog<F, T>(label: &'static str, test: F)
where
    F: FnOnce() -> T + Send + 'static,
    T: Future<Output = ()>,
{
    let (done_send, done_receive) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("operation-intent test runtime")
                .block_on(test());
        }));
        let _ = done_send.send(result);
    });
    let result = done_receive
        .recv_timeout(TEST_TIMEOUT)
        .unwrap_or_else(|error| {
            panic!("{label}: test did not finish within {TEST_TIMEOUT:?}: {error}")
        });
    join_finished(worker, label).unwrap_or_else(|error| panic!("{error}"));
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

/// Holds admission only until release or a finite fallback, also during unwind.
pub(super) struct AdmissionHold {
    label: &'static str,
    release: Option<mpsc::Sender<()>>,
    done: mpsc::Receiver<Result<(), String>>,
    worker: Option<JoinHandle<()>>,
}

impl AdmissionHold {
    pub(super) fn new(auth: ControlHandle<FactoryAuth>, label: &'static str) -> Self {
        let (held_send, held_receive) = mpsc::channel();
        let (release_send, release_receive) = mpsc::channel();
        let (done_send, done_receive) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = (|| {
                let deadline = Instant::now() + STEP_TIMEOUT;
                let guard = loop {
                    match auth.admission.try_lock() {
                        Ok(guard) => break guard,
                        Err(TryLockError::Poisoned(_)) => {
                            return Err(format!("{label}: admission was poisoned"));
                        }
                        Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(TryLockError::WouldBlock) => {
                            return Err(format!(
                                "{label}: admission acquisition exceeded {STEP_TIMEOUT:?}"
                            ));
                        }
                    }
                };
                held_send
                    .send(())
                    .map_err(|error| format!("{label}: hold notification failed: {error}"))?;
                let released = release_receive.recv_timeout(STEP_TIMEOUT);
                drop(guard);
                released.map_err(|error| {
                    format!("{label}: admission release exceeded {STEP_TIMEOUT:?}: {error}")
                })
            })();
            let _ = done_send.send(result);
        });
        let hold = Self {
            label,
            release: Some(release_send),
            done: done_receive,
            worker: Some(worker),
        };
        held_receive
            .recv_timeout(STEP_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!("{label}: admission hold did not start within {STEP_TIMEOUT:?}: {error}")
            });
        hold
    }

    pub(super) fn release(mut self) {
        self.finish().unwrap_or_else(|error| panic!("{error}"));
    }

    fn finish(&mut self) -> Result<(), String> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        // Sending on an unbounded channel also works while unwinding.
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        let result = self.done.recv_timeout(STEP_TIMEOUT).map_err(|error| {
            format!(
                "{}: admission release acknowledgement exceeded {STEP_TIMEOUT:?}: {error}",
                self.label
            )
        });
        let joined = join_finished(worker, self.label);
        result??;
        joined
    }
}

impl Drop for AdmissionHold {
    fn drop(&mut self) {
        // Preserve an existing test panic while still releasing and reaping.
        let _ = self.finish();
    }
}

//! Shared native lock acquisition for the original frontend settings owners.

use anyhow::Result;
use std::{
    future::Future,
    path::Path,
    time::{Duration, Instant},
};
use tobkiri_gate::GateError;
use tobkiri_store::{DataRoot, FrontendSettingsTransaction, StoreError};
use wasmtime::component::{CanonicalCallStage, HostAllocationError};

pub(crate) const DOCUMENT_BYTES: u64 = 1024 * 1024;
pub(crate) const SETTINGS_DIRECTORY: &str = "defaultspack/shared";
pub(crate) const SETTINGS_LOCK_POLL: Duration = Duration::from_millis(25);

/// Fence the caller's authority and bound time spent checking it.
pub(crate) fn check_current(
    deadline: Instant,
    assert_current: &impl Fn() -> Result<()>,
) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(GateError::Deadline.into());
    }
    assert_current()?;
    if Instant::now() >= deadline {
        return Err(GateError::Deadline.into());
    }
    Ok(())
}

/// Wait without reacquiring a different inode or detaching from the source worker.
pub(crate) async fn lock_frontend_settings<F: Future<Output = ()>>(
    settings: &DataRoot,
    deadline: Instant,
    check: impl Fn() -> Result<()>,
    wait_until: impl Fn(Instant) -> F,
    observation_error: impl Fn(StoreError) -> anyhow::Error,
) -> Result<FrontendSettingsTransaction> {
    let mut ticket =
        settings.open_original_frontend_settings_lock(Path::new(SETTINGS_DIRECTORY))?;
    loop {
        check()?;
        if let Some(transaction) = ticket.try_acquire().map_err(&observation_error)? {
            check()?;
            return Ok(transaction);
        }
        wait_until((Instant::now() + SETTINGS_LOCK_POLL).min(deadline)).await;
    }
}

/// Identify exhaustion in the guest body before any publication is possible.
pub(crate) fn guest_fuel_exhausted(error: &anyhow::Error) -> bool {
    fn cause<T: std::error::Error + Send + Sync + 'static>(error: &anyhow::Error) -> Option<&T> {
        error
            .downcast_ref::<T>()
            .or_else(|| error.chain().find_map(|entry| entry.downcast_ref::<T>()))
    }

    matches!(cause(error), Some(CanonicalCallStage::Guest))
        && matches!(cause(error), Some(wasmtime::Trap::OutOfFuel))
        && cause::<HostAllocationError>(error).is_none()
}

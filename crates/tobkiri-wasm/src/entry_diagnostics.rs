//! Closed borrowed runtime diagnostics, without formatting private causes.
use wasmtime::component::{CanonicalCallStage, HostAllocationError};

/// Project the canonical stage and closed cause of a typed owned Wasm call.
/// The caller receives no guest error text or wrapped source data.
pub fn canonical_call_failure(error: &anyhow::Error) -> Option<(&'static str, &'static str)> {
    let stage = error.downcast_ref::<CanonicalCallStage>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<CanonicalCallStage>())
    })?;
    let kind = failure_kind(error);
    let kind = if kind == "execution-error"
        && trap(error) == Some(&wasmtime::Trap::UnreachableCodeReached)
    {
        "unreachable"
    } else {
        kind
    };
    Some((stage.as_str(), kind))
}

pub(crate) fn failure_kind(error: &anyhow::Error) -> &'static str {
    // anyhow's typed context is not itself a standard error-chain element.
    // Its borrowed downcast sees both that context and the original cause;
    // retain chain traversal for arbitrary standard Error::source wrappers too.
    let allocation = error.downcast_ref::<HostAllocationError>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<HostAllocationError>())
    });
    match allocation {
        Some(HostAllocationError::Unavailable) => "allocation-unavailable",
        Some(HostAllocationError::Limit) => "allocation-limit",
        Some(HostAllocationError::Overflow) => "allocation-overflow",
        Some(HostAllocationError::Depth) => "allocation-depth",
        Some(HostAllocationError::Allocator) => "allocator-failure",
        Some(HostAllocationError::Invalid) => "invalid-allocation",
        None => match trap(error) {
            Some(wasmtime::Trap::OutOfFuel) => "fuel-exhausted",
            Some(wasmtime::Trap::Interrupt) => "execution-interrupted",
            _ => "execution-error",
        },
    }
}

fn trap(error: &anyhow::Error) -> Option<&wasmtime::Trap> {
    error.downcast_ref::<wasmtime::Trap>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<wasmtime::Trap>())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn typed_fuel_and_interrupt_causes_survive_private_context_without_string_matching() {
        for (cause, expected) in [
            (wasmtime::Trap::OutOfFuel, "fuel-exhausted"),
            (wasmtime::Trap::Interrupt, "execution-interrupted"),
            (wasmtime::Trap::UnreachableCodeReached, "execution-error"),
        ] {
            let context = anyhow::anyhow!("PRIVATE root").context(cause);
            assert_eq!(failure_kind(&context), expected);
            let error = anyhow::Error::new(cause).context("PRIVATE guest context");
            assert_eq!(failure_kind(&error), expected);
        }
        assert_eq!(
            failure_kind(&anyhow::anyhow!("out of fuel")),
            "execution-error"
        );
        let allocation =
            anyhow::Error::new(wasmtime::Trap::OutOfFuel).context(HostAllocationError::Limit);
        assert_eq!(failure_kind(&allocation), "allocation-limit");
    }

    #[test]
    fn canonical_diagnostics_come_from_the_original_typed_context() {
        let context = anyhow::Error::new(wasmtime::Trap::OutOfFuel)
            .context(CanonicalCallStage::Guest)
            .context("invoke native DATA function");
        assert_eq!(
            canonical_call_failure(&context),
            Some(("guest", "fuel-exhausted"))
        );
        let context = anyhow::Error::new(wasmtime::Trap::UnreachableCodeReached)
            .context(CanonicalCallStage::PostReturn)
            .context("invoke native DATA function");
        assert_eq!(
            canonical_call_failure(&context),
            Some(("post-return", "unreachable"))
        );
        assert_eq!(
            canonical_call_failure(&anyhow::anyhow!("guest: fuel-exhausted")),
            None
        );
    }

    #[test]
    fn private_diagnostics_are_never_formatted_or_copied() {
        struct Private(Arc<AtomicUsize>);
        impl std::fmt::Display for Private {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fetch_add(1, Ordering::Relaxed);
                f.write_str("PRIVATE diagnostic")
            }
        }
        impl std::fmt::Debug for Private {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fetch_add(1, Ordering::Relaxed);
                f.write_str("PRIVATE diagnostic")
            }
        }
        impl std::error::Error for Private {}
        let formats = Arc::new(AtomicUsize::new(0));
        let error = anyhow::Error::new(Private(formats.clone())).context("PRIVATE outer context");
        assert_eq!(failure_kind(&error), "execution-error");
        assert_eq!(formats.load(Ordering::Relaxed), 0);
    }
}

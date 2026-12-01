//! Native Setup custody for immutable bundled Pack bytes.

use crate::CoreError;
use std::{
    io::{self, Read},
    time::Instant,
};
use tobkiri_canon::Digest;
use tobkiri_gate::{CapacityKind, CoreCancellation, CoreControl, GateError, NativeSetupInvocation};
use tobkiri_manifest::MAX_PACKAGE_BYTES;
use tobkiri_store::{Cas, DataRoot};

pub(crate) const CAS_SOURCE_PREFIX: &str = "cas:";

/// Storage for Pack archives selected by the trusted native installer.
/// Retaining bytes here creates neither a Profile nor a permission grant.
pub struct NativeSetupArchives<'a> {
    cas: Cas,
    invocation: &'a NativeSetupInvocation,
    deadline: Instant,
}

impl<'a> NativeSetupArchives<'a> {
    pub(crate) fn new(
        root: &DataRoot,
        control: &CoreControl,
        invocation: &'a NativeSetupInvocation,
    ) -> Result<Self, CoreError> {
        let deadline = invocation.deadline()?;
        if !control.same_account(invocation.control())
            || root.native_setup_owner_lease(control)?.allocation_domain()
                != &invocation.allocation_domain()?
        {
            return Err(GateError::Denied("Setup archive owner differs".into()).into());
        }
        Ok(Self {
            cas: Cas::new(root.clone()),
            invocation,
            deadline,
        })
    }

    /// Check exact Setup custody before combining a verified bundle and CAS.
    pub fn belongs_to(&self, invocation: &NativeSetupInvocation) -> bool {
        self.invocation.same_invocation(invocation)
    }

    /// Retain the exact archive from a receipt-qualified source. The returned
    /// Profile locator is independent of the installed application path. Core
    /// still verifies the archive and manifest pin when compiling a Profile.
    pub fn retain(
        &self,
        input: &mut dyn Read,
        bytes: u64,
        digest: &Digest,
        cancellation: &CoreCancellation,
    ) -> Result<String, CoreError> {
        self.check_live(cancellation)?;
        if !(1..=MAX_PACKAGE_BYTES).contains(&bytes) {
            return Err(CoreError::Invalid(
                "Setup Pack archive is out of bounds".into(),
            ));
        }
        // Covers the fixed copy and verification buffers while Store holds
        // the staging descriptor and the published object's read descriptor.
        let _funding = self
            .invocation
            .reserve(CapacityKind::VfsBuffer, 256 * 1024)?;
        let mut source = LiveArchive {
            input,
            archives: self,
            cancellation,
        };
        let stored = self.cas.put_pinned(digest, bytes, &mut source);
        self.check_live(cancellation)?;
        stored?;
        Ok(format!("{CAS_SOURCE_PREFIX}{digest}"))
    }

    fn check_live(&self, cancellation: &CoreCancellation) -> Result<(), GateError> {
        if cancellation.is_cancelled() {
            return Err(GateError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(GateError::Deadline);
        }
        Ok(())
    }
}

struct LiveArchive<'a, 'lease> {
    input: &'a mut dyn Read,
    archives: &'a NativeSetupArchives<'lease>,
    cancellation: &'a CoreCancellation,
}

impl Read for LiveArchive<'_, '_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.archives
            .check_live(self.cancellation)
            .map_err(io::Error::other)?;
        self.input.read(output)
    }
}

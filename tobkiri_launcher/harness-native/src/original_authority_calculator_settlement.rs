//! Authority boundary for the installed ordinary Full Calculator operation.

use super::policy_derived::{
    ExpectedConsumedSelection,
    mint::{CalculatorProvider, FullCalculatorGrant, RetainedCalculator, resize, settle},
};
use super::*;
use crate::OriginalSavedCalculatorAuthority;

/// Retained identities of the already-consumed GUI selection and the exact
/// Broker operation. The installed launch supplies the Provider and scope pins.
pub struct OriginalSavedCalculatorRequest<'a> {
    /// Physical selection row ID for the exact approved request.
    pub selection_id: &'a str,
    /// Request ID of the previously consumed GUI selection.
    pub approval_request_id: &'a str,
    /// Digest of the prepared GUI selection request.
    pub approval_request_digest: &'a str,
    /// Canonical immutable scope of that GUI selection.
    pub approval_scope_json: &'a [u8],
    /// Immutable native selection capture digest.
    pub approval_capture_digest: &'a str,
    /// Canonical retained Calculator operation before Host delegation markers.
    pub operation_json: &'a [u8],
}

/// Funded acknowledgment of a committed original Authority transaction.
pub struct OriginalSavedCalculatorSettlement {
    grant_id: String,
    scope_json: Vec<u8>,
    operation_digest: Digest,
    _capacity: NativeSetupReservation,
}

impl OriginalSavedCalculatorSettlement {
    /// Durable grant locator on the original store.
    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    /// Canonical delegated scope for the same prepared Broker invocation.
    pub fn scope_json(&self) -> &[u8] {
        &self.scope_json
    }

    /// Digest of the exact retained invocation with its settlement markers.
    pub fn operation_digest(&self) -> &Digest {
        &self.operation_digest
    }
}

impl OriginalSavedCalculatorAuthority {
    /// Settle the already prepared operation using the same original database.
    ///
    /// The Launcher must retain and revalidate the signed source, authenticate
    /// the Host peer, and require the application's live guard before calling.
    /// During the transaction the owner must use only local checks that do not
    /// reopen AuthorityStore. An error at physical close may follow a commit.
    pub fn settle<S: OriginalAuthorityOwner>(
        &self,
        owner: &S,
        invocation: &NativeSetupInvocation,
        cancellation: &CoreCancellation,
        accepted_deadline: Instant,
        input: OriginalSavedCalculatorRequest<'_>,
    ) -> Result<OriginalSavedCalculatorSettlement> {
        let stage = OriginalAuthorityStage::Audit;
        let deadline = invocation
            .deadline()
            .map_err(|_| OriginalAuthorityError::unavailable())?
            .min(accepted_deadline);
        let control = invocation
            .control()
            .reserve(tobkiri_gate::ControlKind::Context, 4096)
            .map_err(|_| OriginalAuthorityError::capacity(stage))?;
        let _diagnostic = invocation
            .reserve(CapacityKind::VfsBuffer, 2 * 1024 * 1024 + 16384)
            .map_err(|_| OriginalAuthorityError::capacity(stage))?;
        let operation = Operation {
            owner,
            invocation,
            cancellation,
            deadline,
            pid: std::process::id(),
            cleanup: Arc::new(io::CleanupState::new(control)),
            #[cfg(test)]
            fixture: None,
        };
        let result = self.settle_calculator(&operation, input);
        if !operation.cleanup.receipt().verified() {
            let mut error = OriginalAuthorityError::new(
                OriginalAuthorityStage::Close,
                "original Calculator authority close is unverified",
                None,
            );
            error.context = result.err().map(Box::new);
            return Err(error);
        }
        result
    }

    fn settle_calculator<S: OriginalAuthorityOwner>(
        &self,
        operation: &Operation<'_, S>,
        input: OriginalSavedCalculatorRequest<'_>,
    ) -> Result<OriginalSavedCalculatorSettlement> {
        let stage = OriginalAuthorityStage::Audit;
        operation.check(stage)?;
        operation.owner.with_original_user_data(|root| {
            io::with_existing_write_transaction(operation, root, stage, |db| {
                let expected = ExpectedConsumedSelection {
                    selection_id: input.selection_id,
                    request_id: input.approval_request_id,
                    request_digest: input.approval_request_digest,
                    base_scope_json: input.approval_scope_json,
                    profile_revision: self.revision.as_str(),
                    capture_digest: input.approval_capture_digest,
                };
                let Funded {
                    value:
                        FullCalculatorGrant {
                            id,
                            scope_json,
                            operation_digest,
                            grant_json,
                            selection_json,
                            ..
                        },
                    _capacity,
                } = settle(
                    db,
                    &expected,
                    RetainedCalculator {
                        operation_json: input.operation_json,
                        provider: CalculatorProvider::Signed(self),
                    },
                )?;
                drop(grant_json);
                drop(selection_json);
                let size = id
                    .capacity()
                    .checked_add(scope_json.capacity())
                    .ok_or_else(|| OriginalAuthorityError::capacity(stage))?;
                resize(&_capacity, size)?;
                Ok(OriginalSavedCalculatorSettlement {
                    grant_id: id,
                    scope_json,
                    operation_digest,
                    _capacity,
                })
            })
        })?
    }
}

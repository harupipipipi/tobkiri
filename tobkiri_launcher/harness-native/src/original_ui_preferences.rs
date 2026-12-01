//! Preserve the original display settings CAS across the pure component and native Store.

use crate::original_frontend_settings::{
    DOCUMENT_BYTES, SETTINGS_DIRECTORY, check_current, guest_fuel_exhausted, lock_frontend_settings,
};
use anyhow::{Context, Result, bail, ensure};
use std::{future::Future, path::Path, sync::Arc, time::Instant};
use tobkiri_canon::{AllocationBudget, CoreBuffer, CoreValue};
use tobkiri_gate::{CapacityKind, NativeSetupInvocation, NativeSetupReservation};
use tobkiri_store::{
    DataRoot, FrontendSettingsCommitError, FrontendSettingsTransaction, StoreError,
};
use tobkiri_wasm::NativeReadOnlyPort;
use wasmtime::component::{BudgetedBox, BudgetedString, HostAllocationOwner, Val};

#[cfg(test)]
mod tests;

/// Preference policy failures that are known before a publication permit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalUiPreferencesRejected {
    #[error("display preference mutation is invalid")]
    Invalid,
    #[error("frontend settings snapshot is corrupt")]
    Corrupt,
    #[error("display preference mutation is denied")]
    Denied,
    #[error("display preference revision conflicts with the stored settings")]
    Conflict,
    #[error("the original frontend settings codec is required")]
    RequiresLegacyCodec,
}

/// The finite payload and deadline taken from the admitted original operation.
pub struct OriginalUiPreferencesRequest<'a> {
    pub payload: &'a str,
    pub deadline: Instant,
}

/// A proposal retaining the original lock after both calls have finished.
/// Only the admitted worker may publish it under its final authority fence.
pub struct OriginalUiPreferencesPreparedWrite {
    transaction: FrontendSettingsTransaction,
    document: CoreBuffer,
    result: CoreBuffer,
    _funding: NativeSetupReservation,
}

impl OriginalUiPreferencesPreparedWrite {
    /// Publish after cleanup and the owner's publication permit.
    /// Expose only the submitted settings acknowledgement on success.
    pub fn finish<E>(
        self,
        fence: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<CoreBuffer, FrontendSettingsCommitError<E>> {
        self.transaction.publish(self.document.as_bytes(), fence)?;
        Ok(self.result)
    }
}

/// Stage the original unlocked snapshot, then acquire the shared lock and
/// verify the latest revision and owner metadata under the same authorization.
/// The port pair must be selected by the admitted owner and cannot write.
pub async fn prepare_original_ui_preferences_write<T: Send + 'static, F: Future<Output = ()>>(
    port: NativeReadOnlyPort<'_, T>,
    invocation: &NativeSetupInvocation,
    user_root: &Path,
    request: OriginalUiPreferencesRequest<'_>,
    budget: &Arc<dyn AllocationBudget>,
    assert_current: impl Fn() -> Result<()>,
    wait_until: impl Fn(Instant) -> F,
) -> Result<OriginalUiPreferencesPreparedWrite> {
    let deadline = request.deadline.min(invocation.deadline()?);
    let check = || check_current(deadline, &assert_current);
    check()?;
    let funding = invocation.reserve(CapacityKind::VfsBuffer, 2 * DOCUMENT_BYTES)?;
    let settings = DataRoot::open_legacy_registry(user_root)?;
    let observed = settings
        .read_original_frontend_settings(Path::new(SETTINGS_DIRECTORY))
        .map_err(observation_error)?;
    let owner = port.allocation_owners().component();
    let arguments = [
        optional_document(observed.as_deref(), owner)?,
        text(request.payload, owner)?,
    ];
    drop(observed);
    check()?;
    let (output, validation) = port
        .invoke_with_document_limit_then(&arguments)
        .await
        .map_err(calculation_error)?;
    drop(arguments);
    let (document, result, source_revision_present) =
        proposal(answer(output.as_slice())?, request.payload, budget)?;
    drop(output);

    check()?;
    let transaction =
        lock_frontend_settings(&settings, deadline, check, wait_until, observation_error).await?;
    let owner = validation.allocation_owners().component();
    let arguments = [
        optional_document(transaction.primary(), owner)?,
        text(request.payload, owner)?,
        text(std::str::from_utf8(document.as_bytes())?, owner)?,
        Val::Bool(source_revision_present),
    ];
    let validation = validation
        .invoke(&arguments)
        .await
        .map_err(calculation_error)?;
    ensure!(
        answer(validation.as_slice())?.is_none(),
        "UI Preferences gave an unexpected publication validation result"
    );
    check()?;
    Ok(OriginalUiPreferencesPreparedWrite {
        transaction,
        document,
        result,
        _funding: funding,
    })
}

fn proposal(
    wire: Option<&str>,
    payload: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<(CoreBuffer, CoreBuffer, bool)> {
    let proposal = CoreValue::parse_guest(
        wire.context("UI Preferences omitted the proposal")?
            .as_bytes(),
        budget,
    )?;
    let request = CoreValue::parse_guest(payload.as_bytes(), budget)?;
    let expected_revision = request
        .get_key("expected_revision")
        .and_then(|revision| revision.as_i64())
        .and_then(|revision| revision.checked_add(1))
        .context("UI Preferences request has an invalid expected revision")?;
    let changes = request
        .get_key("changes")
        .context("UI Preferences request omitted changes")?;
    let document = proposal
        .get_key("document")
        .context("UI Preferences omitted its document")?;
    let document = document
        .as_str()
        .context("UI Preferences document is not text")?;
    let result = proposal
        .get_key("result")
        .context("UI Preferences omitted its acknowledgement")?;
    let values = result
        .get_key("values")
        .context("UI Preferences omitted the submitted values")?;
    let source_revision_present = proposal
        .get_key("source_revision_present")
        .and_then(|value| value.as_bool())
        .context("UI Preferences omitted the source revision presence")?;
    ensure!(
        proposal.object().is_some_and(|fields| fields.len() == 3)
            && result.object().is_some_and(|fields| fields.len() == 2)
            && result
                .get_key("document_revision")
                .and_then(|value| value.as_i64())
                == Some(expected_revision)
            && values.digest_guest(budget)? == changes.digest_guest(budget)?
            && document.len() as u64 <= DOCUMENT_BYTES,
        "UI Preferences returned a different mutation"
    );
    Ok((
        CoreBuffer::copy_from(document.as_bytes(), budget)?,
        result.encode_guest(budget)?,
        source_revision_present,
    ))
}

fn observation_error(error: StoreError) -> anyhow::Error {
    match error {
        StoreError::Quota => OriginalUiPreferencesRejected::RequiresLegacyCodec.into(),
        error => error.into(),
    }
}

fn calculation_error(error: anyhow::Error) -> anyhow::Error {
    if guest_fuel_exhausted(&error) {
        OriginalUiPreferencesRejected::RequiresLegacyCodec.into()
    } else {
        error
    }
}

fn text(value: &str, owner: &HostAllocationOwner) -> Result<Val> {
    let value = BudgetedString::copy_from(value, owner, 1)?;
    Ok(Val::String(value))
}

fn optional_document(value: Option<&[u8]>, owner: &HostAllocationOwner) -> Result<Val> {
    let value = value
        .map(|value| {
            // Present invalid UTF-8 as corrupt JSON. The component still
            // validates the admitted payload before deciding storage failure.
            let value = text(std::str::from_utf8(value).unwrap_or(""), owner)?;
            Ok::<_, anyhow::Error>(BudgetedBox::new(value, owner, 0)?)
        })
        .transpose()?;
    Ok(Val::Option(value))
}

fn answer(values: &[Val]) -> Result<Option<&str>> {
    let [Val::Result(result)] = values else {
        bail!("UI Preferences omitted its result");
    };
    let error = match result {
        Ok(None) => return Ok(None),
        Ok(Some(value)) => match &**value {
            Val::String(text) => return Ok(Some(text.as_str())),
            _ => bail!("UI Preferences returned an unexpected result"),
        },
        Err(Some(error)) => error,
        Err(None) => bail!("UI Preferences omitted its error"),
    };
    let Val::Record(fields) = &**error else {
        bail!("UI Preferences returned an invalid error");
    };
    let [(code, Val::Enum(tag)), (message, Val::String(detail))] = fields.as_slice() else {
        bail!("UI Preferences returned an invalid error record");
    };
    ensure!(code.as_str() == "code" && message.as_str() == "message");
    let rejection = match (tag.as_str(), detail.as_str()) {
        ("invalid", "frontend settings snapshot is corrupt") => {
            OriginalUiPreferencesRejected::Corrupt
        }
        ("invalid", _) => OriginalUiPreferencesRejected::Invalid,
        ("denied", _) => OriginalUiPreferencesRejected::Denied,
        ("conflict", _) => OriginalUiPreferencesRejected::Conflict,
        ("unavailable" | "limit-exceeded", _) => OriginalUiPreferencesRejected::RequiresLegacyCodec,
        _ => bail!("UI Preferences returned an unsupported error"),
    };
    Err(rejection.into())
}

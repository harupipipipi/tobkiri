//! Read the original shared settings once and project the signed presentation.

use crate::original_frontend_settings::{DOCUMENT_BYTES, SETTINGS_DIRECTORY, guest_fuel_exhausted};
use anyhow::{Result, bail, ensure};
use std::{path::Path, sync::Arc};
use tobkiri_canon::{AllocationBudget, CoreBuffer};
use tobkiri_gate::{CapacityKind, NativeSetupInvocation};
use tobkiri_store::{DataRoot, StoreError};
use tobkiri_wasm::NativeReadOnlyPort;
use wasmtime::component::{BudgetedBox, BudgetedString, Val};

#[cfg(test)]
mod tests;

const PRESENTATION_BYTES: usize = 1024 * 1024;

/// Read authority for one of the original Settings owner operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginalUiSettingsViewRole {
    /// Settings controls and their publicly visible saved values.
    Settings,
    /// The full application UI catalog, including the Settings projection.
    FullCatalog,
    /// The signed Settings read used privately by the independent approval reviewer.
    ReviewerSettings,
}

/// A known rejection before returning an owner result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalUiSettingsViewError {
    /// The saved snapshot or supplied original presentation is invalid.
    #[error("the original settings view is invalid")]
    Invalid,
    /// The original owner is required to read a legacy or oversized document.
    #[error("the original settings view requires the legacy codec")]
    RequiresLegacyCodec,
}

/// Project the original read-only Settings view without taking a write lock.
///
/// The admitted caller supplies the exact result of its existing presentation
/// child. The result remains a bounded UTF-8 document so finite JSON decimals
/// survive until the original Broker validates the output schema.
pub async fn read_original_ui_settings_view<T: Send + 'static>(
    port: NativeReadOnlyPort<'_, T>,
    invocation: &NativeSetupInvocation,
    user_root: &Path,
    role: OriginalUiSettingsViewRole,
    presentation: &str,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    ensure!(
        presentation.len() <= PRESENTATION_BYTES,
        OriginalUiSettingsViewError::RequiresLegacyCodec
    );
    let funding = invocation.reserve(CapacityKind::VfsBuffer, DOCUMENT_BYTES)?;
    let settings = DataRoot::open_legacy_registry(user_root)?;
    let document = settings
        .read_original_frontend_settings(Path::new(SETTINGS_DIRECTORY))
        .map_err(|error| match error {
            StoreError::Quota => OriginalUiSettingsViewError::RequiresLegacyCodec.into(),
            error => anyhow::Error::from(error),
        })?;
    let owner = port.allocation_owners().component();
    let observed = document
        .as_deref()
        .map(|bytes| {
            let text =
                std::str::from_utf8(bytes).map_err(|_| OriginalUiSettingsViewError::Invalid)?;
            let value = Val::String(BudgetedString::copy_from(text, owner, 1)?);
            Ok::<_, anyhow::Error>(BudgetedBox::new(value, owner, 0)?)
        })
        .transpose()?;
    drop(document);
    drop(funding);

    let arguments = [
        Val::Bool(role == OriginalUiSettingsViewRole::FullCatalog),
        Val::Option(observed),
        Val::String(BudgetedString::copy_from(presentation, owner, 1)?),
    ];
    let output = port
        .invoke_with_document_limit(&arguments)
        .await
        .map_err(|error| {
            if guest_fuel_exhausted(&error) {
                OriginalUiSettingsViewError::RequiresLegacyCodec.into()
            } else {
                error
            }
        })?;
    let wire = view_reply(output.as_slice())?;
    Ok(CoreBuffer::copy_from(wire.as_bytes(), budget)?)
}

fn view_reply(values: &[Val]) -> Result<&str> {
    match values {
        [Val::Result(Ok(Some(value)))] => match &**value {
            Val::String(text) => Ok(text.as_str()),
            _ => bail!("UI Settings View returned an unexpected result"),
        },
        [Val::Result(Err(Some(value)))] => {
            let Val::Record(fields) = &**value else {
                bail!("UI Settings View returned an invalid error");
            };
            let [(code, Val::Enum(tag)), (message, Val::String(_))] = fields.as_slice() else {
                bail!("UI Settings View returned an invalid error record");
            };
            ensure!(code.as_str() == "code" && message.as_str() == "message");
            match tag.as_str() {
                "invalid" => Err(OriginalUiSettingsViewError::Invalid.into()),
                "unavailable" | "limit-exceeded" => {
                    Err(OriginalUiSettingsViewError::RequiresLegacyCodec.into())
                }
                _ => bail!("UI Settings View returned an unsupported error"),
            }
        }
        _ => bail!("UI Settings View omitted its result"),
    }
}

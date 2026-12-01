//! The admitted Model State operation, evaluated by Wasm and held for native publication.

use crate::original_frontend_settings::{
    DOCUMENT_BYTES, SETTINGS_DIRECTORY, check_current, guest_fuel_exhausted, lock_frontend_settings,
};
use anyhow::{Context, Result, bail, ensure};
use std::{future::Future, path::Path, sync::Arc, time::Instant};
use tobkiri_canon::{AllocationBudget, CoreBuffer, CoreRef, CoreValue};
use tobkiri_gate::{CapacityKind, NativeSetupInvocation, NativeSetupReservation};
use tobkiri_store::{
    DataRoot, FrontendSettingsCommitError, FrontendSettingsTransaction, StoreError,
};
use tobkiri_wasm::NativeReadOnlyPort;
use wasmtime::component::{BudgetedBox, BudgetedString, HostAllocationOwner, Val};

/// Profile and principal taken from the admitted original Shell request.
pub struct OriginalUiModelStateCaller<'a> {
    pub profile: &'a str,
    pub principal: &'a str,
}

/// The admitted write payload and any independently resolved catalog.
pub struct OriginalUiModelStateRequest<'a> {
    pub payload: &'a str,
    pub strategy_catalog: Option<&'a str>,
}

/// The fixed replies which require the original owner before publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalUiModelStateRequiresLegacy {
    /// The bounded native codec cannot handle this observation.
    #[error("the original frontend settings codec is required")]
    Codec,
}

/// An application-level rejection from the admitted Model State component.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalUiModelStateRejected {
    #[error("model state mutation is invalid")]
    Invalid,
    #[error("model state mutation is denied")]
    Denied,
    #[error("model state mutation conflicts with the stored state")]
    Conflict,
}

/// The settings snapshot is corrupt and this operation has no recoverable state.
#[derive(Debug, thiserror::Error)]
#[error("frontend settings snapshot is corrupt")]
pub struct OriginalUiModelStateCorrupt;

/// A rejected mutation after the original owner has restored its backup.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OriginalUiModelStateRecoveryRejection {
    /// Conflicting state revision or reuse of a mutation identifier.
    #[error("model state mutation conflicts with the restored state")]
    Conflict,
    /// The restored document contains an invalid receipt or receipt index.
    #[error("the restored model state has invalid receipt metadata")]
    Invalid,
}

/// A bounded native proposal retaining the exact original lock. A receipt
/// replay releases the lock during preparation unless a repair must publish.
pub struct OriginalUiModelStatePreparedWrite {
    result: std::result::Result<CoreBuffer, OriginalUiModelStateRecoveryRejection>,
    replacement: Option<OriginalUiModelStateReplacement>,
}

struct OriginalUiModelStateReplacement {
    transaction: FrontendSettingsTransaction,
    document: Option<CoreValue>,
    recovery: Option<(CoreValue, NativeSetupReservation)>,
    _funding: NativeSetupReservation,
}

impl OriginalUiModelStatePreparedWrite {
    /// Whether recovery or the admitted mutation proposed a physical replacement.
    pub fn needs_publication(&self) -> bool {
        self.replacement.is_some()
    }

    /// Whether publication first restores the verified backup.
    pub fn recovers_primary(&self) -> bool {
        self.replacement
            .as_ref()
            .is_some_and(|replacement| replacement.recovery.is_some())
    }

    /// Expose the receipt or confirmed rejection after required replacements.
    /// Supply the original worker's final authority fence for each rename.
    pub fn finish<E>(
        self,
        mut fence: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<
        std::result::Result<CoreBuffer, OriginalUiModelStateRecoveryRejection>,
        FrontendSettingsCommitError<E>,
    > {
        if let Some(mut replacement) = self.replacement {
            use FrontendSettingsCommitError::{BeforePublish, Guard, Uncertain};

            let mutation = replacement
                .document
                .as_ref()
                .map(staged_document)
                .transpose()?;
            if let Some((recovered, _funding)) = &replacement.recovery {
                replacement
                    .transaction
                    .restore_reencoded_backup(staged_document(recovered)?, &mut fence)?;
            }
            if let Some(document) = mutation {
                let published = replacement.transaction.publish(document, fence);
                if replacement.recovery.is_some() {
                    published.map_err(|error| match error {
                        BeforePublish(source) | Uncertain(source) => Uncertain(source),
                        Guard(_) => Uncertain(StoreError::CommitUnknown),
                    })?;
                } else {
                    published?;
                }
            }
        }
        Ok(self.result)
    }
}

fn staged_document<E>(
    document: &CoreValue,
) -> std::result::Result<&[u8], FrontendSettingsCommitError<E>> {
    document.as_str().map(str::as_bytes).ok_or_else(|| {
        FrontendSettingsCommitError::BeforePublish(StoreError::Invalid(
            "invalid staged settings document".into(),
        ))
    })
}

/// Read one native-selected settings snapshot using the admitted pure port.
/// A GET takes no lock and cannot perform recovery.
pub async fn read_original_ui_model_state<T: Send + 'static>(
    port: NativeReadOnlyPort<'_, T>,
    invocation: &NativeSetupInvocation,
    user_root: &Path,
    caller: OriginalUiModelStateCaller<'_>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<CoreBuffer> {
    let _funding = invocation.reserve(CapacityKind::VfsBuffer, DOCUMENT_BYTES)?;
    let settings = DataRoot::open_legacy_registry(user_root)?;
    let document = settings
        .read_original_frontend_settings(Path::new(SETTINGS_DIRECTORY))
        .map_err(observation_error)?;
    let owner = port.allocation_owners().component();
    let observed = observed_text(document.as_deref())?;
    let arguments = [
        text(caller.profile, owner)?,
        text(caller.principal, owner)?,
        optional_text(observed, owner)?,
    ];
    let output = port
        .invoke(&arguments)
        .await
        .map_err(model_state_calculation_error)?;
    let wire = reply(output.as_slice())?;
    let view = CoreValue::parse_guest(wire.as_bytes(), budget)?;
    ensure!(
        view.get_key("namespace")
            .is_some_and(|value| value.as_str().is_some())
            && view.get_key("revision").is_some()
            && view
                .get_key("values")
                .is_some_and(|value| value.object().is_some()),
        "admitted UI Model State read returned an invalid projection"
    );
    Ok(CoreBuffer::copy_from(wire.as_bytes(), budget)?)
}

/// The original locked settings and its reserved observation buffers.
pub struct OriginalUiModelStateWriteLock {
    transaction: FrontendSettingsTransaction,
    invocation: NativeSetupInvocation,
    funding: NativeSetupReservation,
}

/// Wait on the original lock descriptor using the caller's existing deadline
/// and authority. The caller supplies the wait on its own joined worker.
pub async fn lock_original_ui_model_state_write<F: Future<Output = ()>>(
    invocation: &NativeSetupInvocation,
    user_root: &Path,
    deadline: Instant,
    assert_current: impl Fn() -> Result<()>,
    wait_until: impl Fn(Instant) -> F,
) -> Result<OriginalUiModelStateWriteLock> {
    let deadline = deadline.min(invocation.deadline()?);
    let check = || check_current(deadline, &assert_current);
    check()?;
    let funding = invocation.reserve(CapacityKind::VfsBuffer, 2 * DOCUMENT_BYTES)?;
    let settings = DataRoot::open_legacy_registry(user_root)?;
    let transaction =
        lock_frontend_settings(&settings, deadline, check, wait_until, observation_error).await?;
    Ok(OriginalUiModelStateWriteLock {
        transaction,
        invocation: invocation.clone(),
        funding,
    })
}

/// Stage a mutation against the original file under its cooperative lock.
/// No file is replaced until the owning worker calls `finish`.
pub async fn prepare_original_ui_model_state_write<T: Send + 'static>(
    port: NativeReadOnlyPort<'_, T>,
    locked: OriginalUiModelStateWriteLock,
    caller: OriginalUiModelStateCaller<'_>,
    request: OriginalUiModelStateRequest<'_>,
    budget: &Arc<dyn AllocationBudget>,
) -> Result<OriginalUiModelStatePreparedWrite> {
    let OriginalUiModelStateWriteLock {
        mut transaction,
        invocation,
        funding,
    } = locked;
    let owner = port.allocation_owners().component();
    // A non-UTF-8 primary is corrupt as well. The first call still validates
    // the write request before it can select the recovery branch.
    let observed = transaction
        .primary()
        .map(|bytes| std::str::from_utf8(bytes).unwrap_or(""));
    let arguments = [
        text(caller.profile, owner)?,
        text(caller.principal, owner)?,
        optional_text(observed, owner)?,
        text(request.payload, owner)?,
        optional_text(request.strategy_catalog, owner)?,
    ];
    let (output, recovery_port) = port
        .invoke_with_document_limit_then(&arguments)
        .await
        .map_err(model_state_calculation_error)?;
    drop(arguments);
    let (proposal, recovery_funding) = match reply(output.as_slice()) {
        Ok(wire) => (CoreValue::parse_guest(wire.as_bytes(), budget)?, None),
        Err(error) if error.is::<OriginalUiModelStateCorrupt>() => {
            drop(output);
            // Charge the backup and the additional primary observation before
            // touching either file. Keep the reservation through publication.
            let recovery = invocation.reserve(CapacityKind::VfsBuffer, 2 * DOCUMENT_BYTES)?;
            let backup = transaction
                .observe_backup()
                .map_err(observation_error)?
                .ok_or(OriginalUiModelStateCorrupt)?;
            let backup = std::str::from_utf8(backup).map_err(|_| OriginalUiModelStateCorrupt)?;
            let owner = recovery_port.allocation_owners().component();
            let arguments = [
                text(caller.profile, owner)?,
                text(caller.principal, owner)?,
                text(backup, owner)?,
                text(request.payload, owner)?,
                optional_text(request.strategy_catalog, owner)?,
            ];
            let output = recovery_port
                .invoke(&arguments)
                .await
                .map_err(model_state_calculation_error)?;
            (
                CoreValue::parse_guest(reply(output.as_slice())?.as_bytes(), budget)?,
                Some(recovery),
            )
        }
        Err(error) => return Err(error),
    };
    let recovery = match (proposal.get_key("restored_document"), recovery_funding) {
        (None, None) => None,
        (Some(document), Some(reservation))
            if document
                .as_str()
                .is_some_and(|raw| raw.len() <= DOCUMENT_BYTES as usize) =>
        {
            Some((document, reservation))
        }
        _ => bail!("UI Model State returned an invalid backup restoration"),
    };
    if let Some(rejection) = proposal.get_key("rejection") {
        ensure!(
            recovery.is_some() && proposal.object().is_some_and(|fields| fields.len() == 2),
            "UI Model State returned a rejection outside backup restoration"
        );
        let rejection = match rejection.as_str() {
            Some("conflict") => OriginalUiModelStateRecoveryRejection::Conflict,
            Some("invalid") => OriginalUiModelStateRecoveryRejection::Invalid,
            _ => bail!("UI Model State returned an unknown recovery rejection"),
        };
        return Ok(OriginalUiModelStatePreparedWrite {
            result: Err(rejection),
            replacement: Some(OriginalUiModelStateReplacement {
                transaction,
                document: None,
                recovery,
                _funding: funding,
            }),
        });
    }
    let document = proposal
        .get_key("document")
        .context("UI Model State omitted its document")?;
    let result = proposal
        .get_key("result")
        .context("UI Model State omitted its result")?;
    let replay = result
        .get_key("idempotent_replay")
        .and_then(|value| value.as_bool())
        .context("UI Model State omitted its replay marker")?;
    let request = CoreValue::parse_guest(request.payload.as_bytes(), budget)?;
    for field in ["kind", "mutation_id"] {
        let expected = request
            .get_key(field)
            .context("admitted UI Model State field missing")?;
        let returned = result
            .get_key(field)
            .context("UI Model State result identity missing")?;
        ensure!(
            expected.as_str().is_some() && expected.as_str() == returned.as_str(),
            "UI Model State returned a different mutation"
        );
    }

    let document = if replay {
        ensure!(
            matches!(document.inspect(), CoreRef::Null),
            "UI Model State replay proposed a write"
        );
        None
    } else {
        let raw = document
            .as_str()
            .context("UI Model State document is not a string")?;
        ensure!(
            raw.len() <= DOCUMENT_BYTES as usize,
            "UI Model State document exceeds its limit"
        );
        Some(document)
    };
    let replacement =
        (document.is_some() || recovery.is_some()).then_some(OriginalUiModelStateReplacement {
            transaction,
            document,
            recovery,
            _funding: funding,
        });
    Ok(OriginalUiModelStatePreparedWrite {
        result: Ok(result.encode_guest(budget)?),
        replacement,
    })
}

fn observation_error(error: StoreError) -> anyhow::Error {
    match error {
        StoreError::Quota => OriginalUiModelStateRequiresLegacy::Codec.into(),
        error => error.into(),
    }
}

fn model_state_calculation_error(error: anyhow::Error) -> anyhow::Error {
    if guest_fuel_exhausted(&error) {
        // These read-only calls have finished without a publication permit.
        // The original owner can still evaluate documents beyond Wasm's fuel.
        OriginalUiModelStateRequiresLegacy::Codec.into()
    } else {
        error
    }
}

fn observed_text(document: Option<&[u8]>) -> Result<Option<&str>> {
    document
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| OriginalUiModelStateCorrupt.into())
}

fn text(bytes: &str, owner: &HostAllocationOwner) -> Result<Val> {
    let value = BudgetedString::copy_from(bytes, owner, 1)
        .map_err(|_| OriginalUiModelStateRequiresLegacy::Codec)?;
    Ok(Val::String(value))
}

fn optional_text(value: Option<&str>, owner: &HostAllocationOwner) -> Result<Val> {
    let owned = value
        .map(|value| {
            BudgetedBox::new(text(value, owner)?, owner, 0)
                .map_err(|_| anyhow::Error::from(OriginalUiModelStateRequiresLegacy::Codec))
        })
        .transpose()?;
    Ok(Val::Option(owned))
}

fn reply(values: &[Val]) -> Result<&str> {
    match values {
        [Val::Result(Ok(Some(value)))] => match &**value {
            Val::String(text) => Ok(text.as_str()),
            _ => bail!("UI Model State returned an unexpected result"),
        },
        [Val::Result(Err(Some(value)))] => {
            let Val::Record(fields) = &**value else {
                bail!("UI Model State returned an invalid error");
            };
            let [(code, Val::Enum(tag)), (message, Val::String(detail))] = fields.as_slice() else {
                bail!("UI Model State returned an invalid error record");
            };
            ensure!(code.as_str() == "code" && message.as_str() == "message");
            match (tag.as_str(), detail.as_str()) {
                ("invalid", "frontend settings snapshot is corrupt") => {
                    Err(OriginalUiModelStateCorrupt.into())
                }
                ("unavailable" | "limit-exceeded", _) => {
                    Err(OriginalUiModelStateRequiresLegacy::Codec.into())
                }
                ("invalid", _) => Err(OriginalUiModelStateRejected::Invalid.into()),
                ("denied", _) => Err(OriginalUiModelStateRejected::Denied.into()),
                ("conflict", _) => Err(OriginalUiModelStateRejected::Conflict.into()),
                _ => bail!("UI Model State returned an unsupported error"),
            }
        }
        _ => bail!("UI Model State omitted its result"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::Duration;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        fs,
        future::{pending, ready},
    };
    use tobkiri_canon::{
        Digest,
        ids::{OpName, ProfileId, ShapeRef},
    };
    use tobkiri_core::pack::verify_tpk;
    use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
    use tobkiri_wasm::WasmEngine;
    use wasmtime::component::{CanonicalCallStage, HostAllocationError};

    struct TestOwner;

    impl NativeSetupLease for TestOwner {
        fn validate(&self) -> std::result::Result<(), GateError> {
            Ok(())
        }

        fn allocation_domain(&self) -> Digest {
            Digest::hash(b"original UI model state")
        }
    }

    fn with_duplicate_layout(document: &str) -> String {
        let duplicate = document.replacen(r#""layout": "#, r#""\u006cayout": null, "layout": "#, 1);
        assert_ne!(duplicate, document);
        duplicate
    }

    #[test]
    fn ui_model_state_classifies_only_typed_guest_fuel_exhaustion_as_compatibility() {
        let guest_error = |trap| anyhow::Error::new(trap).context(CanonicalCallStage::Guest);
        assert_eq!(
            model_state_calculation_error(guest_error(wasmtime::Trap::OutOfFuel)).downcast_ref(),
            Some(&OriginalUiModelStateRequiresLegacy::Codec),
        );
        for error in [
            guest_error(wasmtime::Trap::Interrupt),
            guest_error(wasmtime::Trap::UnreachableCodeReached),
            guest_error(wasmtime::Trap::OutOfFuel).context(HostAllocationError::Limit),
            anyhow::Error::new(wasmtime::Trap::OutOfFuel).context(CanonicalCallStage::PostReturn),
            anyhow::anyhow!("all fuel consumed by WebAssembly").context(CanonicalCallStage::Guest),
        ] {
            assert!(
                !model_state_calculation_error(error).is::<OriginalUiModelStateRequiresLegacy>()
            );
        }
    }

    #[tokio::test]
    async fn ui_model_state_wait_observes_primary_after_the_previous_writer_releases() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let data = DataRoot::open_existing(&root)?;
        let directory = Path::new(SETTINGS_DIRECTORY);
        let filename = directory.join("frontend_settings.json");
        data.write_atomic(&filename, b"{}")?;
        let writer = RefCell::new(data.try_lock_original_frontend_settings(directory)?);
        assert!(writer.borrow().is_some());
        let control = CoreControl::default();
        let ledger = CapacityLedger::new();
        let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
        let invocation = account.begin()?;
        let newest = br#"{"models":{"preferred_model":"local/second"}}"#;

        let lock = lock_original_ui_model_state_write(
            &invocation,
            &root,
            invocation.deadline()?,
            || Ok(()),
            |_| {
                assert_eq!(
                    account.snapshot().unwrap().charged_bytes,
                    2 * DOCUMENT_BYTES
                );
                writer
                    .borrow_mut()
                    .take()
                    .unwrap()
                    .publish(newest, || Ok::<_, std::convert::Infallible>(()))
                    .unwrap();
                ready(())
            },
        )
        .await?;
        assert!(writer.borrow().is_none());
        assert_eq!(lock.transaction.primary(), Some(newest.as_slice()));
        assert!(
            data.try_lock_original_frontend_settings(directory)?
                .is_none()
        );
        drop(lock);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
        assert!(
            data.try_lock_original_frontend_settings(directory)?
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ui_model_state_wait_releases_funding_at_deadline_or_on_drop() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let data = DataRoot::open_existing(&root)?;
        let directory = Path::new(SETTINGS_DIRECTORY);
        let filename = directory.join("frontend_settings.json");
        data.write_atomic(&filename, b"{}")?;
        let writer = data
            .try_lock_original_frontend_settings(directory)?
            .unwrap();
        let control = CoreControl::default();
        let ledger = CapacityLedger::new();
        let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
        let invocation = account.begin()?;
        let deadline = Instant::now() + Duration::from_millis(150);
        let waited = Cell::new(false);
        let result = lock_original_ui_model_state_write(
            &invocation,
            &root,
            deadline,
            || Ok(()),
            |wake| {
                waited.set(true);
                assert!(wake <= deadline);
                tokio::time::sleep_until(wake.into())
            },
        )
        .await;
        assert!(waited.get());
        assert!(
            matches!(result, Err(error) if matches!(error.downcast_ref::<GateError>(), Some(GateError::Deadline)))
        );
        assert_eq!(account.snapshot()?.charged_bytes, 0);

        {
            waited.set(false);
            let acquisition = lock_original_ui_model_state_write(
                &invocation,
                &root,
                invocation.deadline()?,
                || Ok(()),
                |_| {
                    waited.set(true);
                    pending()
                },
            );
            tokio::pin!(acquisition);
            tokio::select! {
                biased;
                _ = &mut acquisition => panic!("contended acquisition completed"),
                () = tokio::task::yield_now() => {}
            }
            assert!(waited.get());
            assert_eq!(account.snapshot()?.charged_bytes, 2 * DOCUMENT_BYTES);
        }
        assert_eq!(account.snapshot()?.charged_bytes, 0);
        drop(writer);
        assert!(
            data.try_lock_original_frontend_settings(directory)?
                .is_some()
        );
        assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"{}");
        assert!(
            !root
                .join(directory.join("frontend_settings.json.bak"))
                .exists()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ui_model_state_wait_drops_the_lock_on_revoked_authority() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let data = DataRoot::open_existing(&root)?;
        let directory = Path::new(SETTINGS_DIRECTORY);
        let control = CoreControl::default();
        let ledger = CapacityLedger::new();
        let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
        let invocation = account.begin()?;

        for contended in [true, false] {
            let writer = RefCell::new(if contended {
                data.try_lock_original_frontend_settings(directory)?
            } else {
                None
            });
            let checks = Cell::new(0);
            let result = lock_original_ui_model_state_write(
                &invocation,
                &root,
                invocation.deadline()?,
                || {
                    checks.set(checks.get() + 1);
                    ensure!(checks.get() < 3, "writer authority revoked");
                    Ok(())
                },
                |_| {
                    drop(writer.borrow_mut().take());
                    ready(())
                },
            )
            .await;
            assert_eq!(
                result
                    .err()
                    .context("revoked writer acquired the lock")?
                    .to_string(),
                "writer authority revoked"
            );
            assert_eq!(checks.get(), 3);
            assert_eq!(account.snapshot()?.charged_bytes, 0);
            assert!(
                data.try_lock_original_frontend_settings(directory)?
                    .is_some()
            );
        }
        assert!(data.read_original_frontend_settings(directory)?.is_none());
        assert!(
            !root
                .join(directory.join("frontend_settings.json.bak"))
                .exists()
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a verified model state component archive"]
    async fn original_ui_model_state_holds_proposals_until_the_owner_fences_publication()
    -> Result<()> {
        let archives =
            std::env::var_os("TOBKIRI_TEST_REGISTRY_PACKS").context("missing registry archives")?;
        let archive = std::path::PathBuf::from(archives).join("local.ui-model-state.tpk");
        let pack = verify_tpk(&fs::read(archive)?, &BTreeMap::new())?;
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../packs/local.ui-model-state-rust/evidence/original-owner.json"
        ))?;
        let profile = ProfileId::parse(fixture["profile_id"].as_str().context("fixture profile")?)?;
        let principal = fixture["principal"].as_str().context("fixture principal")?;
        let shape = ShapeRef::parse("local.ui-model-state.source@1.0")?;
        let stage = OpName::parse("stage-state")?;
        let read = OpName::parse("read-state")?;
        let steps = fixture["steps"].as_array().context("fixture steps")?;
        let control = CoreControl::default();
        let ledger = CapacityLedger::new();
        let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
        let engine = WasmEngine::new_with_control(&control)?;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let data = DataRoot::open_existing(&root)?;
        let directory = Path::new(SETTINGS_DIRECTORY);
        let filename = directory.join("frontend_settings.json");
        let read_snapshot = async || {
            let invocation = account.begin()?;
            let mut store = engine.native_setup_store(invocation.clone(), ())?;
            let graph = store.allocation_owners().graph().clone();
            let port = store
                .prepare_declared_read_only_port(
                    &pack,
                    &shape,
                    &read,
                    &profile,
                    invocation.deadline()?,
                    0,
                )
                .await?;
            let projected = read_original_ui_model_state(
                port,
                &invocation,
                &root,
                OriginalUiModelStateCaller {
                    profile: profile.as_str(),
                    principal,
                },
                &graph,
            )
            .await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(projected.as_bytes())?)
        };

        // This legacy document exercises almost 100,000 input nodes without
        // increasing the actual release component's fuel or memory limits.
        let large_document = format!(
            r#"{{"models":{{{}"preferred_model":"local/last"}}}}"#,
            "\"x\":0,".repeat(49_997),
        );
        data.write_atomic(&filename, large_document.as_bytes())?;
        let view = read_snapshot().await?;
        assert_eq!(view["values"]["preferred_model"], "local/last");
        assert_eq!(account.snapshot()?.charged_bytes, 0);

        let expensive_document = format!(
            r#"{{"models":{{{}"preferred_model":"local/last"}}}}"#,
            r#""\u0078":1.234e5,"#.repeat(49_997),
        );
        data.write_atomic(&filename, expensive_document.as_bytes())?;
        let error = read_snapshot()
            .await
            .expect_err("fixture exhausts guest fuel");
        assert_eq!(
            error.downcast_ref(),
            Some(&OriginalUiModelStateRequiresLegacy::Codec),
        );
        assert_eq!(
            data.read(&filename, DOCUMENT_BYTES as usize)?,
            expensive_document.as_bytes()
        );
        assert_eq!(account.snapshot()?.charged_bytes, 0);
        assert!(account.snapshot()?.peak_charged_bytes <= 64 * 1024 * 1024);

        let initial_document = fixture["initial_document"]
            .as_str()
            .context("fixture document")?;
        let raw_initial = with_duplicate_layout(initial_document);
        data.write_atomic(&filename, raw_initial.as_bytes())?;

        for (index, step) in steps.iter().enumerate() {
            let request = step["request"].to_string();
            let catalog = (!step["catalog"].is_null()).then(|| step["catalog"].to_string());

            let prepare = async || {
                let invocation = account.begin()?;
                let locked = lock_original_ui_model_state_write(
                    &invocation,
                    &root,
                    invocation.deadline()?,
                    || Ok(()),
                    |wake| tokio::time::sleep_until(wake.into()),
                )
                .await?;
                let mut store = engine.native_setup_store(invocation.clone(), ())?;
                let graph = store.allocation_owners().graph().clone();
                let recover = OpName::parse("stage-recovery")?;
                let port = store
                    .prepare_declared_read_only_pair(
                        &pack,
                        [(&shape, &stage), (&shape, &recover)],
                        &profile,
                        invocation.deadline()?,
                    )
                    .await?;
                let proposal = prepare_original_ui_model_state_write(
                    port,
                    locked,
                    OriginalUiModelStateCaller {
                        profile: profile.as_str(),
                        principal,
                    },
                    OriginalUiModelStateRequest {
                        payload: &request,
                        strategy_catalog: catalog.as_deref(),
                    },
                    &graph,
                )
                .await?;
                drop(store);
                Ok::<_, anyhow::Error>(proposal)
            };

            let before = data.read_original_frontend_settings(directory)?;
            if index == 0 {
                let denied = prepare().await?.finish(|| Err("retired"));
                assert!(matches!(
                    denied,
                    Err(FrontendSettingsCommitError::Guard("retired"))
                ));
                assert_eq!(data.read_original_frontend_settings(directory)?, before);
            }
            let proposal = prepare().await?;
            assert_eq!(data.read_original_frontend_settings(directory)?, before);
            assert_eq!(proposal.needs_publication(), step["document"].is_string());
            let result = proposal.finish(|| Ok::<_, std::convert::Infallible>(()))??;
            assert_eq!(
                serde_json::from_slice::<Value>(result.as_bytes())?,
                step["result"]
            );
            drop(result);
            assert_eq!(account.snapshot()?.charged_bytes, 0);
            if index == 0 {
                assert_eq!(
                    data.read(
                        &directory.join("frontend_settings.json.bak"),
                        DOCUMENT_BYTES as usize
                    )?,
                    raw_initial.as_bytes(),
                );
            }

            let expected_file = step["document"]
                .as_str()
                .map(|value| value.as_bytes().to_vec())
                .or(before);
            assert_eq!(
                data.read_original_frontend_settings(directory)?,
                expected_file
            );

            assert_eq!(read_snapshot().await?, step["read"]);
            assert_eq!(account.snapshot()?.charged_bytes, 0);
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&data.read(&filename, DOCUMENT_BYTES as usize)?)?["models"]
                ["preferred_model"],
            json!("local/モデル")
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a verified model state component archive"]
    async fn original_ui_model_state_restores_backup_with_one_admitted_write() -> Result<()> {
        let archives =
            std::env::var_os("TOBKIRI_TEST_REGISTRY_PACKS").context("missing registry archives")?;
        let archive = std::path::PathBuf::from(archives).join("local.ui-model-state.tpk");
        let pack = verify_tpk(&fs::read(archive)?, &BTreeMap::new())?;
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../packs/local.ui-model-state-rust/evidence/original-owner.json"
        ))?;
        let first = &fixture["steps"][0];
        let second = &fixture["steps"][1];
        let restored = first["document"].as_str().context("restored document")?;
        let backup_bytes =
            with_duplicate_layout(&restored.lines().map(str::trim).collect::<String>());
        let profile = ProfileId::parse(fixture["profile_id"].as_str().context("fixture profile")?)?;
        let principal = fixture["principal"].as_str().context("fixture principal")?;
        let shape = ShapeRef::parse("local.ui-model-state.source@1.0")?;
        let read = OpName::parse("read-state")?;
        let stage = OpName::parse("stage-state")?;
        let recovery = OpName::parse("stage-recovery")?;
        let control = CoreControl::default();
        let ledger = CapacityLedger::new();
        let account = ledger.native_setup_account(&control, || Ok(Arc::new(TestOwner)))?;
        let engine = WasmEngine::new_with_control(&control)?;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let data = DataRoot::open_existing(&root)?;
        let directory = Path::new(SETTINGS_DIRECTORY);
        let filename = directory.join("frontend_settings.json");
        let backup = directory.join("frontend_settings.json.bak");
        let caller = || OriginalUiModelStateCaller {
            profile: profile.as_str(),
            principal,
        };
        data.write_atomic(&backup, backup_bytes.as_bytes())?;

        for corrupt in [b"not JSON".as_slice(), b"[]", b"\xff"] {
            data.write_atomic(&filename, corrupt)?;
            let invocation = account.begin()?;
            let mut store = engine.native_setup_store(invocation.clone(), ())?;
            let graph = store.allocation_owners().graph().clone();
            let port = store
                .prepare_declared_read_only_port(
                    &pack,
                    &shape,
                    &read,
                    &profile,
                    invocation.deadline()?,
                    0,
                )
                .await?;
            let error = read_original_ui_model_state(port, &invocation, &root, caller(), &graph)
                .await
                .err()
                .context("GET accepted a corrupt primary")?;
            assert!(error.is::<OriginalUiModelStateCorrupt>());
            assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, corrupt);
            assert_eq!(
                data.read(&backup, DOCUMENT_BYTES as usize)?,
                backup_bytes.as_bytes()
            );
            assert!(
                !root
                    .join(directory.join("frontend_settings.json.lock"))
                    .exists()
            );
        }

        let prepare = async |step: &Value| {
            let invocation = account.begin()?;
            let locked = lock_original_ui_model_state_write(
                &invocation,
                &root,
                invocation.deadline()?,
                || Ok(()),
                |wake| tokio::time::sleep_until(wake.into()),
            )
            .await?;
            let mut store = engine.native_setup_store(invocation.clone(), ())?;
            let graph = store.allocation_owners().graph().clone();
            let port = store
                .prepare_declared_read_only_pair(
                    &pack,
                    [(&shape, &stage), (&shape, &recovery)],
                    &profile,
                    invocation.deadline()?,
                )
                .await?;
            let payload = step["request"].to_string();
            let request = OriginalUiModelStateRequest {
                payload: &payload,
                strategy_catalog: None,
            };
            prepare_original_ui_model_state_write(port, locked, caller(), request, &graph).await
        };

        let denied = prepare(first).await?;
        assert!(denied.needs_publication() && denied.recovers_primary());
        assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"\xff");
        assert!(matches!(
            denied.finish(|| Err("revoked")),
            Err(FrontendSettingsCommitError::Guard("revoked"))
        ));
        assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"\xff");

        // A replay must restore first, then return the saved receipt without
        // rewriting the backup or advancing either revision.
        let result = prepare(first)
            .await?
            .finish(|| Ok::<_, std::convert::Infallible>(()))??;
        let mut expected_replay = first["result"].clone();
        expected_replay["idempotent_replay"] = json!(true);
        assert_eq!(
            serde_json::from_slice::<Value>(result.as_bytes())?,
            expected_replay
        );
        drop(result);
        assert_eq!(
            data.read(&filename, DOCUMENT_BYTES as usize)?,
            restored.as_bytes()
        );
        assert_eq!(
            data.read(&backup, DOCUMENT_BYTES as usize)?,
            backup_bytes.as_bytes()
        );

        data.write_atomic(&filename, b"corrupt")?;
        let mut fences = 0;
        let interrupted = prepare(second).await?.finish(|| {
            fences += 1;
            if fences == 1 {
                Ok(())
            } else {
                Err("retired after restore")
            }
        });
        assert!(matches!(
            interrupted,
            Err(FrontendSettingsCommitError::Uncertain(_))
        ));
        assert_eq!(
            data.read(&filename, DOCUMENT_BYTES as usize)?,
            restored.as_bytes()
        );
        assert_eq!(
            data.read(&backup, DOCUMENT_BYTES as usize)?,
            backup_bytes.as_bytes()
        );

        data.write_atomic(&filename, b"corrupt")?;
        let result = prepare(second)
            .await?
            .finish(|| Ok::<_, std::convert::Infallible>(()))??;
        assert_eq!(
            serde_json::from_slice::<Value>(result.as_bytes())?,
            second["result"]
        );
        drop(result);
        assert_eq!(
            data.read(&filename, DOCUMENT_BYTES as usize)?,
            second["document"].as_str().unwrap().as_bytes()
        );
        assert_eq!(
            data.read(&backup, DOCUMENT_BYTES as usize)?,
            restored.as_bytes()
        );

        let mut stale = second.clone();
        stale["request"]["expected_revision"] = json!(0);
        let mut conflicting = first.clone();
        conflicting["request"]["value"] = json!("local/other");
        let invalid_backup = br#"{"_mutation_receipts":null}"#;
        for (step, observed, formatted, denial) in [
            (
                &stale,
                backup_bytes.as_bytes(),
                restored.as_bytes(),
                OriginalUiModelStateRecoveryRejection::Conflict,
            ),
            (
                &conflicting,
                backup_bytes.as_bytes(),
                restored.as_bytes(),
                OriginalUiModelStateRecoveryRejection::Conflict,
            ),
            (
                second,
                invalid_backup.as_slice(),
                b"{\n  \"_mutation_receipts\": null\n}\n".as_slice(),
                OriginalUiModelStateRecoveryRejection::Invalid,
            ),
        ] {
            data.write_atomic(&filename, b"corrupt")?;
            data.write_atomic(&backup, observed)?;
            let staged = prepare(step).await?;
            assert!(staged.needs_publication() && staged.recovers_primary());
            assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"corrupt");
            assert!(matches!(
                staged.finish(|| Err("revoked")),
                Err(FrontendSettingsCommitError::Guard("revoked"))
            ));
            assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"corrupt");
            let mut checks = 0;
            let outcome = prepare(step).await?.finish(|| {
                checks += 1;
                Ok::<_, std::convert::Infallible>(())
            })?;
            assert!(matches!(outcome, Err(rejection) if rejection == denial));
            assert_eq!(checks, 1);
            assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, formatted);
            assert_eq!(data.read(&backup, DOCUMENT_BYTES as usize)?, observed);
        }

        data.write_atomic(&filename, b"corrupt")?;
        let backup_path = root.join(&backup);
        fs::remove_file(&backup_path)?;
        for content in [None, Some(b"{".as_slice()), Some(b"[]"), Some(b"\xff")] {
            if let Some(content) = content {
                data.write_atomic(&backup, content)?;
            }
            let error = prepare(second)
                .await
                .err()
                .context("irrecoverable backup was admitted")?;
            assert!(error.is::<OriginalUiModelStateCorrupt>());
            assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"corrupt");
            if let Some(content) = content {
                assert_eq!(data.read(&backup, DOCUMENT_BYTES as usize)?, content);
            } else {
                assert!(!backup_path.exists());
            }
        }

        let mut invalid_request = second.clone();
        invalid_request["request"]["value"] = json!("unrecognized-thinking-level");
        let error = prepare(&invalid_request)
            .await
            .err()
            .context("invalid mutation was admitted")?;
        assert_eq!(
            error.downcast_ref(),
            Some(&OriginalUiModelStateRejected::Invalid)
        );
        assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"corrupt");
        assert_eq!(data.read(&backup, DOCUMENT_BYTES as usize)?, b"\xff");

        let legacy_backup = br#"{"layout":{"value":NaN}}"#;
        data.write_atomic(&backup, legacy_backup)?;
        let error = prepare(second)
            .await
            .err()
            .context("native codec accepted an unsupported backup")?;
        assert_eq!(
            error.downcast_ref(),
            Some(&OriginalUiModelStateRequiresLegacy::Codec)
        );
        assert_eq!(data.read(&filename, DOCUMENT_BYTES as usize)?, b"corrupt");
        assert_eq!(data.read(&backup, DOCUMENT_BYTES as usize)?, legacy_backup);

        fs::remove_file(root.join(&filename))?;
        data.write_atomic(&backup, backup_bytes.as_bytes())?;
        let fresh = prepare(first).await?;
        assert!(fresh.needs_publication());
        assert!(!fresh.recovers_primary());
        let outcome = fresh.finish(|| Ok::<_, std::convert::Infallible>(()))??;
        let receipt = serde_json::from_slice::<Value>(outcome.as_bytes())?;
        drop(outcome);
        assert_eq!(receipt["revision"], 1);
        assert_eq!(receipt["document_revision"], 1);
        assert_eq!(receipt["idempotent_replay"], false);
        assert_eq!(
            data.read(&backup, DOCUMENT_BYTES as usize)?,
            backup_bytes.as_bytes()
        );
        let snapshot = account.snapshot()?;
        assert_eq!(snapshot.charged_bytes, 0);
        assert!(snapshot.peak_charged_bytes <= 64 * 1024 * 1024);
        Ok(())
    }
}

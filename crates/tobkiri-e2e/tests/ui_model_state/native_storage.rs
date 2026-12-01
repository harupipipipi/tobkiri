//! Test the physically persisted Settings state via the native Wasm port.

use super::*;
use std::{collections::BTreeMap, fs, str};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_core::pack::verify_tpk;
use tobkiri_gate::{CapacityKind, CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_store::DataRoot;
use tobkiri_wasm::WasmEngine;
use wasmtime::component::{BudgetedBox, BudgetedString, HostAllocationOwner, Val};

const DIRECTORY: &str = "defaultspack/shared";
const PRIMARY: &str = "defaultspack/shared/frontend_settings.json";
const BACKUP: &str = "defaultspack/shared/frontend_settings.json.bak";
const DOCUMENT_CAP: usize = 1024 * 1024;

struct SettingsOwner;

impl NativeSetupLease for SettingsOwner {
    fn validate(&self) -> std::result::Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"physical frontend settings parity")
    }
}

fn text(value: &str, owner: &HostAllocationOwner) -> Result<Val> {
    Ok(Val::String(BudgetedString::copy_from(value, owner, 1)?))
}

fn optional_text(value: Option<&str>, owner: &HostAllocationOwner) -> Result<Val> {
    let wrapped = value
        .map(|value| BudgetedBox::new(text(value, owner)?, owner, 0).map_err(anyhow::Error::from))
        .transpose()?;
    Ok(Val::Option(wrapped))
}

fn document(output: &[Val]) -> Result<Value> {
    if let [Val::Result(Ok(Some(result)))] = output
        && let Val::String(text) = &**result
    {
        return Ok(serde_json::from_str(text.as_str())?);
    }
    anyhow::bail!("unexpected UI Model State result: {output:?}")
}

#[tokio::test]
#[ignore = "requires the source-built UI Model State Pack archive"]
async fn commits_the_real_wasm_settings_and_reopens_receipts_on_disk() -> Result<()> {
    let archives =
        std::env::var_os("TOBKIRI_TEST_REGISTRY_PACKS").context("missing archive root")?;
    let archive = std::path::PathBuf::from(archives).join("local.ui-model-state.tpk");
    let pack = verify_tpk(&fs::read(archive)?, &BTreeMap::new())?;
    let fixture: Value = serde_json::from_str(ORIGINAL_OWNER)?;
    let profile = ProfileId::parse(fixture["profile_id"].as_str().context("fixture Profile")?)?;
    let principal = fixture["principal"].as_str().context("fixture principal")?;
    let shape = ShapeRef::parse(PORT)?;
    let stage = OpName::parse("stage-state")?;
    let read = OpName::parse("read-state")?;
    let steps = fixture["steps"]
        .as_array()
        .context("original owner steps")?;

    let temp = physical_temp()?;
    let root = DataRoot::open_existing(temp.path())?;
    root.write_atomic(
        PRIMARY,
        fixture["initial_document"]
            .as_str()
            .context("initial document")?
            .as_bytes(),
    )?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || Ok(Arc::new(SettingsOwner)))?;
    let engine = WasmEngine::new_with_control(&control)?;

    for step in steps {
        let invocation = account.begin()?;
        // Prepay the primary and the owner's reserve for recovery validation.
        let input_funding =
            invocation.reserve(CapacityKind::VfsBuffer, (2 * DOCUMENT_CAP) as u64)?;
        let mut wasm = engine.native_setup_store(invocation.clone(), ())?;
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &stage,
                &profile,
                invocation.deadline()?,
                0,
            )
            .await?;
        let current = DataRoot::open_existing(temp.path())?;
        let transaction = current
            .try_lock_original_frontend_settings(std::path::Path::new(DIRECTORY))?
            .context("fixture lock contended")?;
        let observed = transaction.primary().map(str::from_utf8).transpose()?;
        let owner = port.allocation_owners().component();
        let catalog = (!step["catalog"].is_null()).then(|| step["catalog"].to_string());
        let parameters = [
            text(profile.as_str(), owner)?,
            text(principal, owner)?,
            optional_text(observed, owner)?,
            text(&step["request"].to_string(), owner)?,
            optional_text(catalog.as_deref(), owner)?,
        ];
        let output = port.invoke(&parameters).await?;
        let proposal = document(output.as_slice())?;
        ensure!(proposal == json!({"document":step["document"],"result":step["result"]}));
        if let Some(replacement) = proposal["document"].as_str() {
            let original = observed.context("fixture primary missing")?.to_owned();
            transaction.publish(replacement.as_bytes(), || invocation.deadline().map(|_| ()))?;
            ensure!(current.read(BACKUP, DOCUMENT_CAP)? == original.as_bytes());
            ensure!(current.read(PRIMARY, DOCUMENT_CAP)? == replacement.as_bytes());
        } else {
            // A replay after reopening the file uses the committed receipt
            // and neither publishes a second document nor rotates the backup.
            let original = observed.context("fixture primary missing")?.to_owned();
            let backup = current.read(BACKUP, DOCUMENT_CAP)?;
            drop(transaction);
            ensure!(current.read(PRIMARY, DOCUMENT_CAP)? == original.as_bytes());
            ensure!(current.read(BACKUP, DOCUMENT_CAP)? == backup);
        }
        drop(output);
        drop(parameters);
        drop(wasm);
        drop(input_funding);
        drop(invocation);
        ensure!(account.snapshot()?.charged_bytes == 0);

        let invocation = account.begin()?;
        let input_funding = invocation.reserve(CapacityKind::VfsBuffer, DOCUMENT_CAP as u64)?;
        let mut wasm = engine.native_setup_store(invocation.clone(), ())?;
        let port = wasm
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &read,
                &profile,
                invocation.deadline()?,
                0,
            )
            .await?;
        let physical = current
            .read_original_frontend_settings(std::path::Path::new(DIRECTORY))?
            .context("missing published settings")?;
        let owner = port.allocation_owners().component();
        let parameters = [
            text(profile.as_str(), owner)?,
            text(principal, owner)?,
            optional_text(Some(str::from_utf8(&physical)?), owner)?,
        ];
        let output = port.invoke(&parameters).await?;
        ensure!(document(output.as_slice())? == step["read"]);
        drop(output);
        drop(parameters);
        drop(wasm);
        drop(physical);
        drop(input_funding);
        drop(invocation);
        ensure!(account.snapshot()?.charged_bytes == 0);
    }
    Ok(())
}

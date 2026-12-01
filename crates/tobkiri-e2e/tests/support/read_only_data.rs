//! Replay data operations through their verified Core Wasm ports.

use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tobkiri_canon::{
    Digest,
    ids::{OpName, ProfileId, ShapeRef},
};
use tobkiri_gate::{CapacityLedger, CoreControl, GateError, NativeSetupLease};
use tobkiri_wasm::WasmEngine;
use wasmtime::component::{BudgetedString, Val};

struct DataOwner(Digest);

impl NativeSetupLease for DataOwner {
    fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }

    fn allocation_domain(&self) -> Digest {
        self.0.clone()
    }
}

pub(crate) struct DataCase<'a> {
    pub(crate) label: &'a str,
    pub(crate) operation: &'a str,
    pub(crate) input: String,
    pub(crate) expected: Expected<'a>,
}

pub(crate) enum Expected<'a> {
    Document(&'a str),
    Sha256(&'a str),
    Rejected,
}

pub(crate) async fn replay<'a>(
    archive: &Path,
    pack_id: &str,
    shape: &str,
    memory_mib: u64,
    opaque_document_limit: Option<u64>,
    cases: impl IntoIterator<Item = Result<DataCase<'a>>>,
) -> Result<()> {
    let pack = tobkiri_manifest::verify_tpk_file(archive, &BTreeMap::new())?;
    ensure!(pack.manifest.id.as_str() == pack_id);
    ensure!(pack.manifest.version == "0.1.0");
    ensure!(memory_mib <= 64 && pack.manifest.permissions.wasm.memory_mib == memory_mib);
    ensure!(pack.manifest.ports.consumes.is_empty());
    let profile = ProfileId::parse("defaults")?;
    let shape = ShapeRef::parse(shape)?;
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger.native_setup_account(&control, || {
        Ok(Arc::new(DataOwner(Digest::hash(pack_id.as_bytes()))))
    })?;
    let engine = WasmEngine::new_with_control(&control)?;

    for case in cases {
        let DataCase {
            label,
            operation,
            input,
            expected,
        } = case?;
        let invocation = account.begin()?;
        let deadline = invocation.deadline()?;
        let mut store = engine.native_setup_store(invocation, ())?;
        let port = store
            .prepare_declared_read_only_port(
                &pack,
                &shape,
                &OpName::parse(operation)?,
                &profile,
                deadline,
                0,
            )
            .await
            .with_context(|| format!("{label}: prepare data port"))?;
        let input = BudgetedString::copy_from(&input, port.allocation_owners().component(), 1)?;
        let parameters = [Val::String(input)];
        let result = match opaque_document_limit {
            Some(limit) => {
                port.invoke_with_opaque_document_limit(&parameters, limit)
                    .await
            }
            None => port.invoke_with_document_limit(&parameters).await,
        }
        .with_context(|| format!("{label}: execute data port"))?;
        drop(parameters);
        match (expected, result.as_slice()) {
            (Expected::Rejected, [Val::Result(Err(Some(_)))]) => {}
            (expected, [Val::Result(Ok(Some(value)))]) => {
                let Val::String(document) = &**value else {
                    bail!("{label}: data port returned a non-document value");
                };
                let actual = document.as_str();
                match expected {
                    Expected::Document(text) => ensure!(actual == text, "{label}: different bytes"),
                    Expected::Sha256(hex) => ensure!(
                        Digest::hash(actual.as_bytes()).as_str() == format!("sha256:{hex}"),
                        "{label}: different output digest"
                    ),
                    Expected::Rejected => bail!("{label}: accepted a rejected input"),
                }
            }
            _ => bail!("{label}: data port rejected an accepted legacy value"),
        }
        drop(result);
        drop(store);
        ensure!(
            account.snapshot()?.charged_bytes == 0,
            "{label}: held capacity"
        );
    }
    Ok(())
}

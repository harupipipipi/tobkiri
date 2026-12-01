//! Bind the verified Calculator archive to the original signed saved-tool route.

use std::{io, path::Path};

use anyhow::{ensure, Context, Result};
use tobkiri_core::{
    ids::{OpName, ShapeRef},
    pack::{RuntimeSpec, ShapeKind, VerifiedPack},
    Digest, NativeArtifactInspection,
};
use tobkiri_gate::{LoopLimits, PermissionSet, ResourceLimits};

use super::{
    declares_registry_port, registry_checkpoint, registry_pack_receipt, require_archive_receipt,
    verify_registry_archive, NativeApplicationSources, VerifiedSavedToolPolicySource,
    CORE_V1_2_WIT,
};

pub(crate) const CALCULATOR_PORT: &str = "local.calculator.calculator@1.0";
pub(crate) const CALCULATOR_POWER_PORT: &str = "local.calculator.platform@1.0";
pub(crate) const CALCULATOR_POWER_OPERATION: &str = "power";

const WIT: [(&str, &[u8]); 4] = [
    (
        "wit/pack.wit",
        include_bytes!("../../../packs/local.calculator-rust/wit/pack.wit"),
    ),
    (
        "wit/calculator.shape.json",
        include_bytes!("../../../packs/local.calculator-rust/wit/calculator.shape.json"),
    ),
    (
        "wit/platform.shape.json",
        include_bytes!("../../../packs/local.calculator-rust/wit/platform.shape.json"),
    ),
    CORE_V1_2_WIT,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct VerifiedCalculatorPack {
    pub(super) manifest_sha256: String,
    archive_sha256: String,
    archive_bytes: u64,
    receipt_sha256: String,
}

impl VerifiedCalculatorPack {
    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            manifest_sha256: Digest::hash(b"Calculator manifest fixture").to_string(),
            archive_sha256: Digest::hash(b"Calculator archive fixture").to_string(),
            archive_bytes: 1,
            receipt_sha256: Digest::hash(b"Calculator receipt fixture").hex().to_owned(),
        }
    }

    pub(super) fn capture(
        inspection: &NativeArtifactInspection<NativeApplicationSources>,
        app_root: &Path,
        original: Option<&VerifiedSavedToolPolicySource>,
        receipt_sha256: &str,
        checkpoint: &impl Fn() -> Result<()>,
    ) -> Result<Option<Self>> {
        if original.is_none() {
            return Ok(None);
        }
        Ok(registry_pack_receipt::verify_installed_with_calculator(
            app_root,
            receipt_sha256,
            || registry_checkpoint(inspection, checkpoint),
            |receipt, input| {
                verify_archive(inspection, receipt, input)?;
                Ok(Self {
                    manifest_sha256: receipt.manifest_sha256().to_owned(),
                    archive_sha256: receipt.archive_sha256().to_owned(),
                    archive_bytes: receipt.archive_bytes(),
                    receipt_sha256: receipt_sha256.to_owned(),
                })
            },
        )?)
    }

    pub(super) fn reopen(
        &self,
        inspection: &NativeArtifactInspection<NativeApplicationSources>,
        app_root: &Path,
        checkpoint: &impl Fn() -> Result<()>,
    ) -> Result<VerifiedPack> {
        registry_pack_receipt::verify_installed_with_calculator(
            app_root,
            &self.receipt_sha256,
            || registry_checkpoint(inspection, checkpoint),
            |receipt, input| {
                require_archive_receipt(
                    receipt,
                    &self.archive_sha256,
                    self.archive_bytes,
                    &self.manifest_sha256,
                )?;
                verify_archive(inspection, receipt, input)
            },
        )?
        .context("bundled Registry receipt has no Calculator archive")
    }
}

fn verify_archive(
    inspection: &NativeArtifactInspection<NativeApplicationSources>,
    receipt: &registry_pack_receipt::Pack,
    input: &mut dyn io::Read,
) -> io::Result<VerifiedPack> {
    let pack = verify_registry_archive(inspection, receipt, input)?;
    require_declaration(&pack).map_err(io::Error::other)?;
    Ok(pack)
}

fn require_declaration(pack: &VerifiedPack) -> Result<()> {
    let manifest = &pack.manifest;
    let rights = PermissionSet {
        wasm: ResourceLimits {
            fuel_per_call: 100_000_000,
            memory_mib: 16,
            wall_ms: 5_000,
            table_elements: 10_000,
            output_bytes: 16_384,
        },
        loops: LoopLimits {
            max_iterations: 1,
            max_wall_ms: 5_000,
            max_cost_units: 10_000,
        },
        ports: [CALCULATOR_POWER_PORT.to_owned()].into(),
        ..PermissionSet::default()
    };
    let power = ShapeRef::parse(CALCULATOR_POWER_PORT)?;
    let evaluate = ShapeRef::parse(CALCULATOR_PORT)?;
    ensure!(
        manifest.id.as_str() == registry_pack_receipt::CALCULATOR_PACK_ID
            && manifest.version == "0.1.0"
            && manifest.shapes.len() == 2
            && manifest
                .shapes
                .iter()
                .all(|shape| shape.wit == "wit/pack.wit")
            && manifest.ports.untyped.is_empty()
            && manifest.inputs.is_empty()
            && manifest.flows.is_empty()
            && manifest.overlays.is_empty()
            && manifest.stores.is_empty()
            && manifest.ui.is_none()
            && manifest.permissions == rights,
        "bundled Calculator Pack has unexpected capabilities or limits",
    );
    ensure!(
        matches!(&manifest.runtime,
            RuntimeSpec::Wasm { component, toolchain, core_modules, config, .. }
            if component == "component.wasm" && toolchain == "rust/1.94.0"
                && core_modules.is_empty() && config.is_none())
            && manifest.files.len() == WIT.len() + 1
            && WIT.iter().all(|(path, bytes)| {
                pack.files
                    .get(*path)
                    .is_some_and(|file| *file.digest() == Digest::hash(bytes))
            }),
        "bundled Calculator Pack has unexpected runtime declaration or WIT",
    );
    ensure!(
        matches!(manifest.ports.consumes.as_slice(), [port]
            if port.shape == power.name && port.version == power.version && !port.optional)
            && manifest.ports.provides.len() == 1
            && declares_registry_port(
                pack,
                &evaluate,
                &[OpName::parse("evaluate")?, OpName::parse("validate")?],
            )
            && pack.shapes.iter().any(|shape| {
                shape.reference == power
                    && shape.kind == ShapeKind::Port
                    && shape.functions.len() == 1
                    && shape
                        .functions
                        .keys()
                        .any(|operation| operation.as_str() == CALCULATOR_POWER_OPERATION)
                    && shape.streams.is_empty()
                    && shape.callbacks.is_empty()
            }),
        "bundled Calculator Pack has unexpected power or Calculator ports",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tobkiri_core::pack::{generate_manifest, verify_directory, verify_tpk};

    #[test]
    fn calculator_declaration_rejects_more_power_and_changed_contract() -> Result<()> {
        const DRAFT: &[u8] = include_bytes!("../../../packs/local.calculator-rust/pack.draft.json");
        struct Root(std::path::PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-calculator-declaration-{}-{}",
            std::process::id(),
            rand::random::<u64>(),
        )));
        fs::create_dir(&root.0)?;
        let root = root.0.canonicalize()?;
        fs::create_dir_all(root.join("wit/deps"))?;
        for (relative, bytes) in WIT {
            fs::write(root.join(relative), bytes)?;
        }
        fs::write(root.join("component.wasm"), b"fixture")?;
        let verify = |draft: &[u8]| -> Result<VerifiedPack> {
            fs::write(root.join("pack.json"), generate_manifest(&root, draft)?)?;
            Ok(verify_directory(&root, &Default::default())?)
        };
        require_declaration(&verify(DRAFT)?)?;

        let mut draft: serde_json::Value = serde_json::from_slice(DRAFT)?;
        draft["permissions"]["wasm"]["memory_mib"] = serde_json::json!(32);
        assert!(require_declaration(&verify(&serde_json::to_vec(&draft)?)?).is_err());
        fs::write(root.join(WIT[0].0), [WIT[0].1, b"\n"].concat())?;
        assert!(require_declaration(&verify(DRAFT)?).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the source-built Calculator Pack archive"]
    fn calculator_declaration_matches_the_staged_archive() -> Result<()> {
        let path =
            std::env::var_os("TOBKIRI_TEST_CALCULATOR_TPK").context("missing Calculator Pack")?;
        require_declaration(&verify_tpk(&fs::read(path)?, &Default::default())?)
    }
}

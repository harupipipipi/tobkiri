//! Fixed, copy-only samples of one actual native Setup Store.

use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use tobkiri_canon::CoreValue;
use tobkiri_gate::NativeSetupInvocation;
use tobkiri_wasm::NativeDataObservation;

use crate::init_trace::STAGES;

const REVIEW_STAGES: [&str; 8] = [
    "host-root-export",
    "host-root-observed",
    "bundle-root-export",
    "bundle-root-observed",
    "manifest-frame-preparation",
    "manifest-frame-prepared",
    "manifest-export",
    "manifest-observed",
];

#[derive(Clone, Copy)]
pub(super) enum ReviewStage {
    HostRootExport,
    HostRootObserved,
    BundleRootExport,
    BundleRootObserved,
    ManifestFramePreparation,
    ManifestFramePrepared,
    ManifestExport,
    ManifestObserved,
}

/// Project only an actual typed allocation failure, never error text or paths.
pub(super) fn allocation_failure(error: &anyhow::Error) -> Option<&'static str> {
    let error = error
        .downcast_ref::<tobkiri_canon::AllocationError>()
        .or_else(|| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<tobkiri_canon::AllocationError>())
        })?;
    Some(match error {
        tobkiri_canon::AllocationError::Unavailable => "allocation-unavailable",
        tobkiri_canon::AllocationError::Limit => "allocation-limit",
        tobkiri_canon::AllocationError::Overflow => "allocation-overflow",
        tobkiri_canon::AllocationError::Allocator => "allocator-failure",
        tobkiri_canon::AllocationError::Depth => "allocation-depth",
        tobkiri_canon::AllocationError::Invalid => "allocation-invalid",
    })
}

#[test]
fn allocation_failure_requires_the_original_typed_error() {
    use tobkiri_canon::AllocationError;
    for (error, code) in [
        (AllocationError::Unavailable, "allocation-unavailable"),
        (AllocationError::Limit, "allocation-limit"),
        (AllocationError::Overflow, "allocation-overflow"),
        (AllocationError::Allocator, "allocator-failure"),
        (AllocationError::Depth, "allocation-depth"),
        (AllocationError::Invalid, "allocation-invalid"),
    ] {
        let actual = anyhow::Error::new(error).context("closed diagnostic context");
        assert_eq!(allocation_failure(&actual), Some(code));
    }
    assert_eq!(
        allocation_failure(&anyhow::anyhow!("host allocation limit exceeded")),
        None
    );
    assert_eq!(
        allocation_failure(&anyhow::anyhow!("allocation-limit")),
        None
    );
}

// Covers the observed first-load failures without growing with the catalog.
const MAX_CATALOG_IMPORT_SAMPLES: usize = 192;

#[derive(Clone, Copy)]
pub(super) struct Boundary {
    fuel_remaining: Option<u64>,
    elapsed_micros: u128,
}

impl Boundary {
    pub(super) fn sample(invocation: &NativeSetupInvocation, fuel_remaining: Option<u64>) -> Self {
        Self {
            fuel_remaining,
            elapsed_micros: invocation.started_at().elapsed().as_micros(),
        }
    }

    fn value(&self) -> Value {
        json!({"fuel_remaining": self.fuel_remaining, "elapsed_micros": self.elapsed_micros})
    }
}

pub(super) struct CallReturn {
    boundary: Boundary,
    post_return: bool,
    store_retired: bool,
    deadline_exceeded: bool,
}

impl CallReturn {
    pub(super) fn sample(
        invocation: &NativeSetupInvocation,
        observation: NativeDataObservation,
    ) -> Self {
        Self {
            boundary: Boundary::sample(invocation, observation.fuel_remaining),
            post_return: observation.post_return,
            store_retired: observation.store_retired,
            deadline_exceeded: observation.deadline_exceeded,
        }
    }

    fn value(&self) -> Value {
        json!({"fuel_remaining": self.boundary.fuel_remaining,
            "elapsed_micros": self.boundary.elapsed_micros,
            "post_return": self.post_return, "store_retired": self.store_retired,
            "deadline_exceeded": self.deadline_exceeded})
    }
}

#[derive(Clone, Copy)]
struct CatalogImport {
    operation: &'static str,
    boundary: Boundary,
}

struct CatalogImports {
    entries: [Option<CatalogImport>; MAX_CATALOG_IMPORT_SAMPLES],
    seen: usize,
    entry_reads: usize,
    pin_rereads: usize,
}

impl Default for CatalogImports {
    fn default() -> Self {
        Self {
            entries: [None; MAX_CATALOG_IMPORT_SAMPLES],
            seen: 0,
            entry_reads: 0,
            pin_rereads: 0,
        }
    }
}

#[derive(Default)]
pub(super) struct Samples {
    pub(super) before_instantiation: OnceLock<Boundary>,
    pub(super) after_instantiation: OnceLock<Boundary>,
    pub(super) inventory_import_entry: OnceLock<Boundary>,
    pub(super) init_import_entries: [OnceLock<Boundary>; STAGES.len()],
    pub(super) after_runtime_init: OnceLock<CallReturn>,
    pub(super) before_first_catalog_export: OnceLock<Boundary>,
    pub(super) after_first_catalog_export: OnceLock<CallReturn>,
    review_pre_catalog_stages: [OnceLock<Boundary>; REVIEW_STAGES.len()],
    catalog_imports: Mutex<CatalogImports>,
}

impl Samples {
    pub(super) fn review_stage(&self, stage: ReviewStage, invocation: &NativeSetupInvocation) {
        let _ =
            self.review_pre_catalog_stages[stage as usize].set(Boundary::sample(invocation, None));
    }

    pub(super) fn catalog_import(&self, request: &CoreValue, boundary: Boundary) {
        let format = request.get_key("format");
        if format.as_ref().and_then(CoreValue::as_str)
            != Some("io.tobkiri.native-catalog-request.v1")
        {
            return;
        }
        let operation = request.get_key("operation");
        let operation = match operation.as_ref().and_then(CoreValue::as_str) {
            Some("root") => "root",
            Some("is-symlink") => "is-symlink",
            Some("resolve") => "resolve",
            Some("read-bytes") => "read-bytes",
            Some("read-entry") => "read-entry",
            Some("read-pin-digest") => "read-pin-digest",
            Some("snapshot-open") => "snapshot-open",
            Some("snapshot-rows") => "snapshot-rows",
            Some("snapshot-byte-rows") => "snapshot-byte-rows",
            Some("snapshot-close") => "snapshot-close",
            Some("snapshot-invalid-document-bytes") => "snapshot-invalid-document-bytes",
            Some("is-dir") => "is-dir",
            _ => return,
        };
        let mut imports = self
            .catalog_imports
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let index = imports.seen;
        imports.seen = index.saturating_add(1);
        match operation {
            "read-entry" => imports.entry_reads = imports.entry_reads.saturating_add(1),
            "read-pin-digest" => imports.pin_rereads = imports.pin_rereads.saturating_add(1),
            _ => (),
        }
        if let Some(entry) = imports.entries.get_mut(index) {
            *entry = Some(CatalogImport {
                operation,
                boundary,
            });
        }
    }

    pub(super) fn initialization_observed(&self, remaining: u64) -> bool {
        let (Some(before), Some(after), Some(inventory), Some(init)) = (
            self.before_instantiation.get(),
            self.after_instantiation.get(),
            self.inventory_import_entry.get(),
            self.after_runtime_init.get(),
        ) else {
            return false;
        };
        let ordered = |left: &Boundary, right: &Boundary| {
            left.elapsed_micros <= right.elapsed_micros
                && left
                    .fuel_remaining
                    .zip(right.fuel_remaining)
                    .is_some_and(|(left, right)| left >= right)
        };
        let mut previous = after;
        for checkpoint in &self.init_import_entries {
            let Some(current) = checkpoint.get().filter(|sample| ordered(previous, sample)) else {
                return false;
            };
            previous = current;
        }
        before.fuel_remaining == Some(2_000_000_000)
            && ordered(before, after)
            && ordered(after, inventory)
            && ordered(inventory, &init.boundary)
            && ordered(previous, &init.boundary)
            && init.boundary.fuel_remaining == Some(remaining)
            && init.post_return
            && !init.store_retired
            && !init.deadline_exceeded
    }

    pub(super) fn receipt(&self) -> Value {
        let review_pre_catalog_stages: [Value; REVIEW_STAGES.len()] = std::array::from_fn(
            |index| json!({"stage": REVIEW_STAGES[index], "sample": self.review_pre_catalog_stages[index].get().map(Boundary::value)}),
        );
        let init_import_entries: [Value; STAGES.len()] = std::array::from_fn(
            |index| json!({"stage": STAGES[index], "sample": self.init_import_entries[index].get().map(Boundary::value)}),
        );
        let imports = self
            .catalog_imports
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let catalog_import_entries: Vec<_> = imports
            .entries
            .iter()
            .flatten()
            .map(|entry| json!({"operation": entry.operation, "sample": entry.boundary.value()}))
            .collect();
        let catalog_import_entries_omitted =
            imports.seen.saturating_sub(catalog_import_entries.len());
        json!({
            "format": "io.tobkiri.native-setup-fuel-checkpoints.v1",
            "before_instantiation": self.before_instantiation.get().map(Boundary::value),
            "after_instantiation": self.after_instantiation.get().map(Boundary::value),
            "inventory_import_entry": self.inventory_import_entry.get().map(Boundary::value),
            "init_import_entries": init_import_entries,
            "after_runtime_init": self.after_runtime_init.get().map(CallReturn::value),
            "before_first_catalog_export": self.before_first_catalog_export.get().map(Boundary::value),
            "after_first_catalog_export": self.after_first_catalog_export.get().map(CallReturn::value),
            "review_pre_catalog_stages": review_pre_catalog_stages,
            "catalog_import_entries": catalog_import_entries,
            "catalog_import_entries_omitted": catalog_import_entries_omitted,
            "catalog_entry_read_attempts": imports.entry_reads,
            "catalog_pin_reread_attempts": imports.pin_rereads,
        })
    }
}

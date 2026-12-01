//! Closed failure observations only. Original errors and DATA never reach logs.
use crate::native_harness_bootstrap::{SetupReviewDisplayError, SetupReviewStartError};
use crate::native_worker_failure::{Condition, DetachedFailure, SourceRecord, Stage};
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Serialize)]
struct Diagnostic {
    stage: &'static str,
    reason: &'static str,
    request_elapsed_ms: u64,
    worker: Option<WorkerDiagnostic>,
}

#[derive(Default, Serialize)]
struct WorkerDiagnostic {
    stage: &'static str,
    reason: &'static str,
    code: &'static str,
    cleanup_failed: bool,
    initialization: Option<InitializationDiagnostic>,
}

#[derive(Serialize)]
struct InitializationDiagnostic {
    elapsed_us: u64,
    deadline_exceeded_at_reply: Option<bool>,
    diagnostic_bytes: Option<usize>,
    host_phase: &'static str,
    checkpoint: Option<&'static str>,
    checkpoint_sequence: u8,
    checkpoint_count: u8,
    last_rejection: &'static str,
    inventory_entries: u64,
    inventory_validated: u64,
    inspect_entries: u64,
    inspect_validated: u64,
    fuel_remaining: Option<u64>,
    deadline_exceeded: Option<bool>,
    unreachable_trap: Option<bool>,
    post_return_failed: Option<bool>,
    store_retired: Option<bool>,
    limit_bytes: Option<u64>,
    charged_bytes: Option<u64>,
    peak_charged_bytes: Option<u64>,
    reservations: Option<usize>,
}

pub(super) fn record(error: &SetupReviewStartError, elapsed: Duration) {
    if let Some(diagnostic) = project(error, elapsed) {
        // This serializer sees only fixed tokens and typed counters above.
        // Never substitute Debug/Display of the original failure on error.
        if let Ok(encoded) = serde_json::to_string(&diagnostic) {
            log::error!("Native Setup review unavailable: {encoded}");
        }
    }
}

fn project(error: &SetupReviewStartError, elapsed: Duration) -> Option<Diagnostic> {
    let (stage, reason, worker) = match error {
        SetupReviewStartError::Kernel => ("listener", "kernel-unavailable", None),
        SetupReviewStartError::Window => ("review-owner", "window-unavailable", None),
        SetupReviewStartError::Unbound => ("component", "component-unbound", None),
        SetupReviewStartError::Component(_) => ("component", "component-unavailable", None),
        SetupReviewStartError::Worker(error) => ("worker", "worker-start", Some(error)),
        SetupReviewStartError::Review(SetupReviewDisplayError::Worker(error)) => {
            ("review", "worker-result", Some(error))
        }
        SetupReviewStartError::Review(SetupReviewDisplayError::Window(error)) => {
            use crate::native_setup_review::owner::SetupReviewOwnerError;
            let reason = match error {
                SetupReviewOwnerError::Schedule(_) => "window-schedule",
                SetupReviewOwnerError::Unavailable => "window-unavailable",
                SetupReviewOwnerError::Retired => "window-retired",
                SetupReviewOwnerError::TimedOut => "window-timeout",
            };
            ("review", reason, None)
        }
        // These existing dispositions request recovery/reconfirmation rather
        // than representing the unavailable initial review being diagnosed.
        SetupReviewStartError::Paired(_)
        | SetupReviewStartError::RecoveredRegistered { .. }
        | SetupReviewStartError::Activation(_)
        | SetupReviewStartError::Restart(_) => return None,
    };
    Some(Diagnostic {
        stage,
        reason,
        request_elapsed_ms: bounded(elapsed.as_millis()),
        worker: worker.map(project_worker),
    })
}

fn bounded(value: u128) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Admission => "admission",
        Stage::Owner => "owner",
        Stage::EngineCompile => "engine-compile",
        Stage::Initialize => "initialize",
        Stage::Operation => "operation",
        Stage::Review => "review",
        Stage::Finish => "finish",
        Stage::Publication => "publication",
    }
}

fn fixed_code(code: &str) -> &'static str {
    match code {
        "invalid" => "invalid",
        "denied" => "denied",
        "limit-exceeded" => "limit-exceeded",
        "approval-required" => "approval-required",
        "stale-epoch" => "stale-epoch",
        "consumed" => "consumed",
        "unavailable" => "unavailable",
        "cancelled" => "cancelled",
        "deadline" => "deadline",
        "persistence" => "persistence",
        "integrity" => "integrity",
        "not-found" => "not-found",
        "runtime" => "runtime",
        "gate" => "gate",
        "io" => "io",
        _ => "other",
    }
}

fn condition_code(condition: Condition) -> &'static str {
    match condition {
        Condition::RuntimeStateMissing => "runtime-state-missing",
        Condition::AdmissionRetired => "admission-retired",
        Condition::WorkerDisconnected => "worker-disconnected",
        Condition::NativePanic => "native-panic",
    }
}

fn authority_stage(stage: tobkiri_harness_native::OriginalAuthorityStage) -> &'static str {
    use tobkiri_harness_native::OriginalAuthorityStage;
    match stage {
        OriginalAuthorityStage::Source => "source",
        OriginalAuthorityStage::Process => "process",
        OriginalAuthorityStage::Path => "path",
        OriginalAuthorityStage::Key => "key",
        OriginalAuthorityStage::Guard => "guard",
        OriginalAuthorityStage::Connect => "connect",
        OriginalAuthorityStage::Initialize => "initialize",
        OriginalAuthorityStage::Audit => "audit",
        OriginalAuthorityStage::Migration => "migration",
        OriginalAuthorityStage::Epoch => "epoch",
        OriginalAuthorityStage::EpochRecord => "epoch-record",
        OriginalAuthorityStage::Snapshot => "snapshot",
        OriginalAuthorityStage::ActiveReservation => "active-reservation",
        OriginalAuthorityStage::PendingReservation => "pending-reservation",
        OriginalAuthorityStage::IncompleteReservation => "incomplete-reservation",
        OriginalAuthorityStage::ActivationTransition => "activation-transition",
        OriginalAuthorityStage::Close => "close",
    }
}

fn source_code(source: &SourceRecord, depth: u8) -> (&'static str, &'static str) {
    if depth >= 8 {
        return ("source", "depth-limit");
    }
    match source {
        SourceRecord::Lifecycle { condition } => (
            "lifecycle",
            match *condition {
                "native preparation admission is closed" => "admission-closed",
                "native owner admission is already pending" => "owner-admission-pending",
                "native worker cleanup was not verified" => "cleanup-unverified",
                _ => "other",
            },
        ),
        SourceRecord::NativeIo(error) => {
            use tobkiri_wasm::NativeDataIoError;
            (
                "native-io",
                match error {
                    NativeDataIoError::Busy => "busy",
                    NativeDataIoError::Capacity => "capacity",
                    NativeDataIoError::Retired => "retired",
                    NativeDataIoError::Deadline => "deadline",
                    NativeDataIoError::Cancelled => "cancelled",
                    NativeDataIoError::Unavailable => "unavailable",
                    NativeDataIoError::Io => "io",
                    NativeDataIoError::CompletionUnknown => "completion-unknown",
                },
            )
        }
        SourceRecord::NativeCall { stage, code } => (stage, code),
        SourceRecord::OriginalAuthorityBoundary(stage) => {
            ("review-authority", authority_stage(*stage))
        }
        SourceRecord::Control(error) => (
            "control",
            match error {
                tobkiri_gate::CoreControlError::Invalid => "invalid",
                tobkiri_gate::CoreControlError::Limit => "limit",
            },
        ),
        SourceRecord::Condition(condition) => ("condition", condition_code(*condition)),
        SourceRecord::Gate { variant, .. } => ("gate", fixed_code(variant)),
        SourceRecord::Core {
            source: Some(source),
            ..
        } => source_code(source, depth + 1),
        SourceRecord::Core { variant, .. } => ("core", fixed_code(variant)),
        SourceRecord::CoreCleanup { .. } => ("core", "cleanup-failed"),
        SourceRecord::Integration(error) => {
            use crate::native_worker_failure::IntegrationFailure;
            use tobkiri_harness_native::OriginalAuthorityAdmission;
            match error {
                IntegrationFailure::OperationNotBound(_) => ("integration", "operation-unbound"),
                IntegrationFailure::InvalidValueResult => ("integration", "invalid-result"),
                IntegrationFailure::Codec(error) => {
                    use tobkiri_core::AllocationError;
                    (
                        "codec",
                        match error {
                            AllocationError::Unavailable => "unavailable",
                            AllocationError::Limit => "limit-exceeded",
                            AllocationError::Overflow => "overflow",
                            AllocationError::Allocator => "allocator",
                            AllocationError::Depth => "depth",
                            AllocationError::Invalid => "invalid",
                        },
                    )
                }
                IntegrationFailure::ReviewNotBound(_) => ("integration", "review-unbound"),
                IntegrationFailure::ReviewAdmission(OriginalAuthorityAdmission::Capacity {
                    code,
                }) => ("review-admission", fixed_code(code)),
                IntegrationFailure::ReviewAdmission(
                    OriginalAuthorityAdmission::AlreadyAttempted,
                ) => ("review-admission", "already-attempted"),
            }
        }
        SourceRecord::Review(error) => {
            use crate::native_worker_failure::ReviewSourceRecord;
            match error {
                ReviewSourceRecord::Original(error) => {
                    ("review-authority", authority_stage(error.stage))
                }
                ReviewSourceRecord::ResolutionDenied { .. } => ("review", "resolution-denied"),
                ReviewSourceRecord::ActualDenied { .. } => ("review", "denied"),
                ReviewSourceRecord::ActualFactoryFailure { .. } => ("review", "factory-failed"),
                ReviewSourceRecord::GetterRaised(_) => ("review", "getter-raised"),
                ReviewSourceRecord::ObservationRefused { .. } => ("review", "observation-refused"),
            }
        }
        SourceRecord::ReviewCleanup(_) => ("review", "cleanup-failed"),
        SourceRecord::Io { .. } => ("io", "failed"),
        SourceRecord::Unsupported(reason) => {
            use crate::native_worker_failure::Unsupported;
            (
                "source",
                match reason {
                    Unsupported::AnyhowBoundary => "unprojected",
                    Unsupported::IoCustom => "io-custom",
                    Unsupported::CoreConflicts => "core-conflicts",
                    Unsupported::CoreStep => "core-step",
                    Unsupported::CoreJson => "core-json",
                    Unsupported::CoreCanon => "core-canon",
                    Unsupported::CoreStore => "core-store",
                    Unsupported::CoreManifest => "core-manifest",
                    Unsupported::CoreProfile => "core-profile",
                },
            )
        }
    }
}

fn project_worker(failure: &DetachedFailure) -> WorkerDiagnostic {
    let mut output = WorkerDiagnostic::default();
    let mut current = failure;
    for _ in 0..8 {
        match current {
            DetachedFailure::Initialization {
                diagnostic,
                original,
                trace,
                observation,
                capacity,
                elapsed_micros,
                deadline,
            } => {
                output.initialization = Some(InitializationDiagnostic {
                    elapsed_us: bounded(*elapsed_micros),
                    deadline_exceeded_at_reply: deadline.map(|value| Instant::now() >= value),
                    diagnostic_bytes: diagnostic.as_ref().map(Vec::len),
                    host_phase: match trace.host_phase {
                        "store-bindings-preparing" => "store-bindings-preparing",
                        "exports-preparing" => "exports-preparing",
                        "export-invoking" => "export-invoking",
                        "export-returned" => "export-returned",
                        "export-trapped" => "export-trapped",
                        "unavailable" => "unavailable",
                        _ => "other",
                    },
                    checkpoint: trace.guest_checkpoint.map(|value| match value {
                        "dispatcher-entry" => "dispatcher-entry",
                        "wire-decoded" => "wire-decoded",
                        "scope-decoded" => "scope-decoded",
                        "factory-entering" => "factory-entering",
                        "factory-returned" => "factory-returned",
                        "registry-entering" => "registry-entering",
                        "registry-returned" => "registry-returned",
                        _ => "other",
                    }),
                    checkpoint_sequence: trace.checkpoint_sequence,
                    checkpoint_count: trace.checkpoint_count,
                    last_rejection: match trace.last_rejection {
                        tobkiri_harness_native::InitializationRejection::None => "none",
                        tobkiri_harness_native::InitializationRejection::Invocation => "invocation",
                        tobkiri_harness_native::InitializationRejection::Phase => "phase",
                        tobkiri_harness_native::InitializationRejection::Frame => "frame",
                        tobkiri_harness_native::InitializationRejection::Sequence => "sequence",
                    },
                    inventory_entries: trace.inventory_entries,
                    inventory_validated: trace.inventory_validated,
                    inspect_entries: trace.inspect_entries,
                    inspect_validated: trace.inspect_validated,
                    fuel_remaining: observation.and_then(|value| value.fuel_remaining),
                    deadline_exceeded: observation.map(|value| value.deadline_exceeded),
                    unreachable_trap: observation.map(|value| value.unreachable_trap),
                    post_return_failed: observation.map(|value| value.post_return_failed),
                    store_retired: observation.map(|value| value.store_retired),
                    limit_bytes: capacity.map(|value| value.limit_bytes),
                    charged_bytes: capacity.map(|value| value.charged_bytes),
                    peak_charged_bytes: capacity.map(|value| value.peak_charged_bytes),
                    reservations: capacity.map(|value| value.reservations),
                });
                current = original;
            }
            DetachedFailure::Cleanup { original, cleanup } => {
                output.cleanup_failed = true;
                current = match original.as_ref() {
                    Err(error) => error,
                    Ok(_) => cleanup,
                };
            }
            DetachedFailure::Execution { stage, source } => {
                output.stage = stage_name(*stage);
                output.cleanup_failed |= matches!(
                    source,
                    SourceRecord::CoreCleanup { .. } | SourceRecord::ReviewCleanup(_)
                );
                (output.reason, output.code) = source_code(source, 0);
                return output;
            }
            DetachedFailure::Domain { .. } => {
                output.stage = "operation";
                output.reason = "guest-domain";
                output.code = "rejected";
                return output;
            }
            DetachedFailure::Publication { reason, .. } => {
                output.stage = "publication";
                output.reason = "condition";
                output.code = condition_code(*reason);
                return output;
            }
            DetachedFailure::Detachment { stage, issue } => {
                use crate::native_worker_failure::DetachmentIssue;
                output.stage = stage_name(*stage);
                output.reason = "detachment";
                output.code = match issue {
                    DetachmentIssue::NoInvocation => "no-invocation",
                    DetachmentIssue::LengthOverflow => "length-overflow",
                    DetachmentIssue::ReservationRejected { code } => fixed_code(code),
                    DetachmentIssue::Allocation => "allocation",
                    DetachmentIssue::Depth => "depth",
                    DetachmentIssue::Encoding => "encoding",
                    DetachmentIssue::UnprojectedSchemaValidation => "schema-validation",
                };
                return output;
            }
        }
    }
    output.stage = "worker";
    output.reason = "diagnostic";
    output.code = "depth-limit";
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: &str = "credential:private /private/source https://secret.invalid?token=secret";

    #[test]
    fn original_errors_payloads_and_unknown_tokens_cannot_reach_diagnostics() {
        let component = SetupReviewStartError::Component(anyhow::anyhow!(PRIVATE));
        let component =
            serde_json::to_string(&project(&component, Duration::from_secs(6))).unwrap();
        assert!(!component.contains(PRIVATE));
        let error = SetupReviewStartError::Review(SetupReviewDisplayError::Worker(
            DetachedFailure::Initialization {
                diagnostic: Some(PRIVATE.as_bytes().to_vec()),
                original: Box::new(DetachedFailure::Execution {
                    stage: Stage::Initialize,
                    source: SourceRecord::Gate {
                        variant: PRIVATE,
                        text: Some(PRIVATE.as_bytes().to_vec()),
                        integrity: None,
                        denial: None,
                        audit: None,
                    },
                }),
                trace: tobkiri_harness_native::InitializationTrace {
                    host_phase: PRIVATE,
                    inventory_entries: 3,
                    inventory_validated: 2,
                    inspect_entries: 1,
                    inspect_validated: 0,
                    guest_checkpoint: Some(PRIVATE),
                    checkpoint_sequence: 2,
                    checkpoint_count: 2,
                    last_rejection: tobkiri_harness_native::InitializationRejection::None,
                },
                observation: Some(tobkiri_wasm::NativeDataObservation {
                    fuel_remaining: Some(42),
                    ..Default::default()
                }),
                capacity: Some(tobkiri_gate::NativeSetupSnapshot {
                    account_generation: 123,
                    limit_bytes: 1024,
                    charged_bytes: 700,
                    peak_charged_bytes: 900,
                    reservations: 2,
                }),
                elapsed_micros: 6_123_456,
                deadline: None,
            },
        ));
        let output = serde_json::to_string(&project(&error, Duration::from_secs(7))).unwrap();
        for private in [
            PRIVATE,
            "credential:private",
            "/private/source",
            "https://secret.invalid",
            "token=secret",
        ] {
            assert!(!output.contains(private));
        }
        assert!(!output.contains("account_generation"));
        assert!(output.contains("\"fuel_remaining\":42"));
        assert!(output.contains("\"elapsed_us\":6123456"));
        assert!(output.contains("\"peak_charged_bytes\":900"));
        assert!(output.contains("\"host_phase\":\"other\""));
        assert!(output.contains("\"code\":\"other\""));
    }

    #[test]
    fn current_gate_failure_codes_keep_their_closed_meanings() {
        use tobkiri_gate::GateError;
        for error in [
            GateError::Denied(PRIVATE.into()),
            GateError::ApprovalRequired,
            GateError::Cancelled,
            GateError::Deadline,
            GateError::Invalid(PRIVATE.into()),
            GateError::StaleEpoch,
            GateError::Consumed,
            GateError::Limit(PRIVATE.into()),
            GateError::Persistence(PRIVATE.into()),
            GateError::Unavailable,
        ] {
            assert_eq!(fixed_code(error.code()), error.code());
        }
        assert_eq!(fixed_code(PRIVATE), "other");
    }

    #[test]
    fn expected_recovery_dispositions_do_not_emit_failure_diagnostics() {
        for error in [
            SetupReviewStartError::RecoveredRegistered {
                source_additions: true,
            },
            SetupReviewStartError::Paired(DetachedFailure::condition(
                Stage::Operation,
                Condition::AdmissionRetired,
            )),
            SetupReviewStartError::Activation(DetachedFailure::condition(
                Stage::Publication,
                Condition::AdmissionRetired,
            )),
            SetupReviewStartError::Restart(anyhow::anyhow!(PRIVATE)),
        ] {
            assert!(project(&error, Duration::ZERO).is_none());
        }
    }
}

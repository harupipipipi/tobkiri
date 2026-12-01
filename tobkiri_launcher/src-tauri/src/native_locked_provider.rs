//! Verify legacy Registry routes against the accepted v4 Bundle.

use super::super::{BundleEntryKind, VerifiedBundleLock, MAX_CANONICAL_JSON_BYTES};
use super::NativeApplicationSources;
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};
use tobkiri_core::{
    read_relative_with, AllocationBudget, AllocationError, CanonError, CoreBuffer, CoreValue,
    Digest,
};
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
use tobkiri_harness_native::{
    OriginalAiRoutingSelection, OriginalApplicationPresentationChoice,
    OriginalCalendarSavedDispatchChoice, OriginalCalendarSavedOrchestrationChoice,
    OriginalConversationAppendChoice, OriginalConversationCompleteChoice, OriginalFailoverChoice,
    OriginalFileListChoice, OriginalGatewayProviderHealthChoice,
    OriginalGatewayProviderSnapshotChoice, OriginalJobDispatchStatusChoice,
    OriginalMcpGatewayChoice, OriginalMediaInspectChoice, OriginalModelAccessEffectSelection,
    OriginalModelAccessProviderSnapshotSelection, OriginalModelAccessPublicationSelection,
    OriginalModelSaveSelection, OriginalQueryProviderSnapshotSelection,
    OriginalRemoteProviderPublicationSelection, OriginalRequestPrepareChoice,
    OriginalReviewerHealthChoice, OriginalSavedGatewayChoice, OriginalSavedLocalChatChoice,
    OriginalSavedToolPolicyChoice, OriginalSavedTurnCancellationChoice, OriginalShellPolicyChoice,
    OriginalShellProviderSnapshotSelection, OriginalSideChatSavedReceiptChoice,
    OriginalStreamResultSelection, OriginalToolIntentsChoice, OriginalUsageCostChoice,
    OriginalWorkflowMessagesChoice, OriginalWorkflowProviderSnapshotSelection,
    OriginalWorkflowSnapshotCaller, OriginalWorkflowSnapshotEntry,
    CONVERSATION_COMPLETE_APPLICATION_ID, JOB_DISPATCH_STATUS_BROKER_ARTIFACT,
};
use tobkiri_harness_native::{
    OriginalConversationConfirmationChoice, OriginalConversationReadSelection,
    OriginalConversationTitleUpdateSelection, OriginalModelResolveRole,
    OriginalModelResolveSelection, OriginalModelSettingsSelection,
    OriginalProviderPrepareSelection, OriginalRoutePin, OriginalSavedReceiptRole,
    OriginalSavedReceiptSelection, OriginalSavedTurnSettlementChoice, OriginalSavedTurnStartChoice,
    OriginalUiModelStateSelection, OriginalUiPreferencesSelection, OriginalUiSettingsViewChoice,
};

/// The exact Bundle entries to reread, captured while the resolver source is borrowed.
pub(crate) struct LockedRegistryBundle<'pin> {
    root: CoreBuffer,
    provider_prepare: Option<[LockedRegistryRoute<'pin>; 2]>,
    model_list: Option<LockedRegistryRoute<'pin>>,
    model_resolve: [Option<LockedRegistryRoute<'pin>>; 4],
    conversation_read: [Option<LockedRegistryRoute<'pin>>; 3],
    saved_receipt: [Option<LockedRegistryRoute<'pin>>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed Bundle files for the exact Turn settlement chains.
pub(crate) struct LockedTurnSettlementBundle<'pin> {
    application_root: CoreBuffer,
    bundle_root: CoreBuffer,
    bundle_lock_digest: Digest,
    routes: [Option<LockedTurnSettlementRoute<'pin>>; 4],
    budget: Arc<dyn AllocationBudget>,
}

struct LockedTurnSettlementRoute<'pin> {
    side_chat: Option<LockedRegistryRoute<'pin>>,
    turn: LockedRegistryRoute<'pin>,
}

/// Signed Bundle files for one exact Saved Turn start chain.
pub(crate) struct LockedTurnStartBundle<'pin> {
    application_root: CoreBuffer,
    bundle_root: CoreBuffer,
    bundle_lock_digest: Digest,
    side_chat: Option<LockedRegistryRoute<'pin>>,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed documents for the original desktop Shell's own Stop grant.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedTurnCancellationBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    route: LockedRegistryRoute<'pin>,
    budget: Arc<dyn AllocationBudget>,
}

/// Signed Bundle documents for a Calendar job's original caller chain.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedCalendarSavedJobBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    manager: Option<LockedRegistryRoute<'pin>>,
    routes: [LockedRegistryRoute<'pin>; 4],
    target_effect: &'static str,
    budget: Arc<dyn AllocationBudget>,
}

/// Signed documents for the automatic Scheduler-to-Broker status prefix only.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedJobDispatchStatusBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Owned evidence of the installed source whose signed bytes proved the Turn entry point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedTurnEntryBundle {
    application_root: PathBuf,
    bundle_root: PathBuf,
    bundle_lock_digest: Digest,
    side_chat: Option<VerifiedTurnEntryDocuments>,
    turn: VerifiedTurnEntryDocuments,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedTurnEntryDocuments {
    pack: (String, Digest),
    catalog: (String, Digest),
}

/// Original signed Bundle documents for the independent completion routes.
pub(crate) struct LockedConversationConfirmationBundle<'pin> {
    root: CoreBuffer,
    routes: [Option<[LockedRegistryRoute<'pin>; 3]>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Locked Bundle documents for one Side Chat confirmation caller.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedSideChatConfirmationBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 4],
    budget: Arc<dyn AllocationBudget>,
}

/// Locked Bundle documents for ordinary saved orchestration.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedSavedOrchestrationBundle<'pin> {
    root: CoreBuffer,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Locked Bundle documents for the ordinary or Side Chat saved append route.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedConversationAppendBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    side_chat: Option<LockedRegistryRoute<'pin>>,
    routes: [LockedRegistryRoute<'pin>; 3],
    budget: Arc<dyn AllocationBudget>,
}

/// Locked Bundle documents for one Side Chat saved receipt caller.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedSideChatSavedReceiptBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 3],
    budget: Arc<dyn AllocationBudget>,
}

/// The installed documents for the Registry grants of one saved entry point.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedSavedProviderBundle<'pin, const ROLES: usize, const PINS: usize> {
    source: VerifiedOrdinarySavedBundle,
    side_chat: [Option<[LockedRegistryRoute<'pin>; 1]>; ROLES],
    routes: [Option<[LockedRegistryRoute<'pin>; PINS]>; ROLES],
    effects: [&'static str; PINS],
    budget: Arc<dyn AllocationBudget>,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
type SavedGatewayRegistryPins<'pin> = (Option<&'pin OriginalRoutePin>, &'pin [OriginalRoutePin; 4]);

/// Locked Pack documents for each Registry read entered from the desktop Shell.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedShellProviderSnapshotBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    shell_settings: Option<[LockedRegistryRoute<'pin>; 1]>,
    model_save: Option<[LockedRegistryRoute<'pin>; 2]>,
    model_search: Option<[LockedRegistryRoute<'pin>; 2]>,
    command_datasource: Option<[LockedRegistryRoute<'pin>; 2]>,
    model_access_read: Option<[LockedRegistryRoute<'pin>; 1]>,
    model_access_catalog: Option<[LockedRegistryRoute<'pin>; 1]>,
    budget: Arc<dyn AllocationBudget>,
}

/// Signed documents for the Workflow entries and each caller's own Registry grant.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedWorkflowProviderSnapshotBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    entries: [Option<[LockedRegistryRoute<'pin>; 1]>; OriginalWorkflowSnapshotEntry::ALL.len()],
    callers: [Option<LockedWorkflowProviderSnapshotCaller<'pin>>;
        OriginalWorkflowSnapshotCaller::ALL.len()],
    budget: Arc<dyn AllocationBudget>,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
enum LockedWorkflowProviderSnapshotCaller<'pin> {
    Direct([LockedRegistryRoute<'pin>; 2]),
    Nested([LockedRegistryRoute<'pin>; 3]),
}

/// Signed Pack and executable catalog documents for the original Workflow Messages chain.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedWorkflowMessagesBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
type VerifiedWorkflowProviderSnapshotRoutes = (
    [bool; OriginalWorkflowSnapshotEntry::ALL.len()],
    [Option<VerifiedOrdinarySavedBundle>; OriginalWorkflowSnapshotCaller::ALL.len()],
);

/// Signed Bundle documents for an ordinary Gateway call and its selected AI operation.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedAiRoutingBundle<'pin, const ROLES: usize, const PINS: usize = 4> {
    source: VerifiedOrdinarySavedBundle,
    routes: [Option<[LockedRegistryRoute<'pin>; PINS]>; ROLES],
    budget: Arc<dyn AllocationBudget>,
}

/// The signed Pack and executable catalog for both presentation grants.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedApplicationPresentationBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed Shell Execute sources and both independent nested Shell Policy calls.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedShellPolicyBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [[LockedRegistryRoute<'pin>; 2]; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed documents for the original MCP Gateway call and its Host call edge.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedMcpGatewayBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 2],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed documents for the original Shell-to-Media Inspect and nested File Inspect grants.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedMediaInspectBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 3],
    budget: Arc<dyn AllocationBudget>,
}

/// Signed Bundle documents for the ordinary Saved chat File list route.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedFileListBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 5],
    budget: Arc<dyn AllocationBudget>,
}

/// The signed Shell, Application, Conversation, and Gateway documents.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedConversationCompleteBundle<'pin> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; 2],
    health: Option<LockedRegistryRoute<'pin>>,
    shell_pack: LockedDocument,
    application_pack: LockedDocument,
    choice: &'pin OriginalConversationCompleteChoice<'pin>,
    budget: Arc<dyn AllocationBudget>,
}

/// Independently selected original routes with privileged signed entries.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
pub(crate) struct LockedPrivilegedRegistryBundle<'pin, const ROUTES: usize> {
    source: VerifiedOrdinarySavedBundle,
    routes: [LockedRegistryRoute<'pin>; ROUTES],
    budget: Arc<dyn AllocationBudget>,
}

/// The exact installed source from which Launcher verified a signed saved route.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedOrdinarySavedBundle {
    application_root: PathBuf,
    bundle_root: PathBuf,
    bundle_lock_digest: Digest,
    documents: Vec<(String, Digest)>,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl VerifiedOrdinarySavedBundle {
    fn new(sources: &NativeApplicationSources) -> Result<Self> {
        Ok(Self {
            application_root: sources.application_root.clone(),
            bundle_root: sources.bundle_root.clone(),
            bundle_lock_digest: Digest::parse(&sources.bundle_lock.digest)?,
            documents: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            application_root: PathBuf::new(),
            bundle_root: PathBuf::new(),
            bundle_lock_digest: Digest::hash(b"test"),
            documents: Vec::new(),
        }
    }

    /// Require the same resolver-owned roots and lock that selected the verified files.
    pub(crate) fn require_source(&self, sources: &NativeApplicationSources) -> Result<()> {
        ensure!(
            self.application_root == sources.application_root
                && self.bundle_root == sources.bundle_root
                && self.bundle_lock_digest.as_str() == sources.bundle_lock.digest,
            "signed saved source differs from the admitted launch"
        );
        Ok(())
    }

    /// Prove the same bytes are still installed before dispensing a dispatch permit.
    pub(crate) fn revalidate(
        &self,
        budget: &Arc<dyn AllocationBudget>,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let documents = std::iter::once(("bundle.lock.json", &self.bundle_lock_digest)).chain(
            self.documents
                .iter()
                .map(|(path, digest)| (path.as_str(), digest)),
        );
        for (path, digest) in documents {
            LockedDocument::new(path, digest.as_str(), budget)?.read_bytes(
                &self.bundle_root,
                budget,
                &mut checkpoint,
            )?;
        }
        checkpoint()
    }
}

/// The installed Calculator lane and the original Provider edge it authorizes.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedSavedToolPolicySource {
    pub(crate) bundle: VerifiedOrdinarySavedBundle,
    pub(crate) calculator: tobkiri_harness_native::OriginalSavedCalculatorAuthority,
    pub(crate) side_chat: bool,
    pub(crate) incoming: Option<VerifiedOrdinarySavedBundle>,
    pub(crate) calendar: Option<VerifiedOrdinarySavedBundle>,
    pub(crate) calendar_manual: Option<VerifiedOrdinarySavedBundle>,
    pub(crate) calendar_status: bool,
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
fn same_saved_calculator_target(ordinary: &OriginalRoutePin, other: &OriginalRoutePin) -> bool {
    // Independent caller edges can join only at the same signed function.
    ordinary.function_id() == other.function_id()
        && ordinary.pack_id() == other.pack_id()
        && ordinary.artifact_digest() == other.artifact_digest()
        && ordinary.executable_catalog_digest() == other.executable_catalog_digest()
        && ordinary.variant_id() == other.variant_id()
        && ordinary.contract_id() == other.contract_id()
        && ordinary.operation_id() == other.operation_id()
        && ordinary.contract_revision_digest() == other.contract_revision_digest()
        && ordinary.function_implementation_digest() == other.function_implementation_digest()
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const INCOMING_CALCULATOR_SOURCES: [(&str, &str); 4] = [
    (
        "sha256:2b254928ebb060594ad3c817b081bac74ab488a37388563ddb89907550da6914",
        "sha256:e177c9eab537e64c122c40553ffefaa3b572a79d80f1666bd6a6c3163a66b0ca",
    ),
    (
        "sha256:87f5d2c6e9ee6430c26ba87fe91e05bf0c21bc34dbe553ca81971154eaa45242",
        "sha256:beb670c951c79f4867033555b9ed82ce6bc72552c18ac6482229931432240410",
    ),
    (
        "sha256:bfe0ebb6d974c58451188c11319297634fc62a55a0790242e2b66fe52b9dadd3",
        "sha256:e177c9eab537e64c122c40553ffefaa3b572a79d80f1666bd6a6c3163a66b0ca",
    ),
    (
        "sha256:85f95b7fd4fe603c4c2efe8bc483bc44dfaf336e074eff83cc54d0319553f7d0",
        "sha256:4424bfea235f16131fc9012ec628ef220d6303577fbf6e7f6f071560ff66bf36",
    ),
];

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const APPROVAL_POLICY_REVISION: &str =
    "sha256:928fd247a8d2c3c6c1db982b10ea93f9fb571b4ac57709e653869db701d04b50";
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const APPROVAL_POLICY_IMPLEMENTATION: &str =
    "sha256:1c093740c0d48b0b4c4f40c38d420f9a9999ef2d6e1009c7607180e03b04a203";

// Signed contract and implementation digests from the desktop Defaultspack Bundle.
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const SAVED_CALCULATOR_SOURCES: [(&str, &str); 6] = [
    (
        "sha256:b7dda70b162f84a9af42022f3025059c074d6a66dc5b7b2b7ef8b153d48fc8c9",
        "sha256:4424bfea235f16131fc9012ec628ef220d6303577fbf6e7f6f071560ff66bf36",
    ),
    (
        "sha256:c8f748e29c75e01a3ea58533a66d84a4debc410808ba7bd45c30e04fb81efc50",
        "sha256:361ce9e7d9f7085835f2638d96543ed085e618767ae26597bc786fddac6fa3d7",
    ),
    (
        "sha256:03b796925ffa3030ac9f3577a71c4283b185b12f60c7856409f6979df3ec2aad",
        "sha256:b60becc683d24e3fee2125b59ae11e7fd0b53aa694ed76d26e8f8992c06b2c29",
    ),
    (
        "sha256:ed2eba5075751888f2889bcc404c72e63263c629a0d2a1aff043fade09b0c0eb",
        "sha256:164d33af011f4edc2d93e6d2396219fca545b04cdab1f2309614de1470f46631",
    ),
    (APPROVAL_POLICY_REVISION, APPROVAL_POLICY_IMPLEMENTATION),
    (
        "sha256:2b254928ebb060594ad3c817b081bac74ab488a37388563ddb89907550da6914",
        "sha256:e11999254839656dccf8dcde182ed9ed329a9352518b3e3cdb359cae6f3826aa",
    ),
];
#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const SAVED_CALCULATOR_EFFECTS: [&str; SAVED_CALCULATOR_SOURCES.len()] = [
    "privileged",
    "pure",
    "privileged",
    "privileged",
    "privileged",
    "privileged",
];

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const SAVED_CALCULATOR_IDEMPOTENCY: &str = "none";

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
const SAVED_CALCULATOR_SIDE_CHAT_SOURCE: (&str, &str) = (
    "sha256:1b82e55995eb061819839ac0f42a89f1ebcc2c4ca9c8bc3206253767b9d9e452",
    "sha256:f389e920e81ae4ef765c63bdf76f612fad7d13f459e1f35b20ca445f022bc34c",
);

impl NativeApplicationSources {
    /// Verify the ordinary Calculator route and any independent Side Chat entry.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn saved_tool_policy_bundle(
        &self,
        choice: &OriginalSavedToolPolicyChoice<'_>,
        calendar: Option<&OriginalCalendarSavedOrchestrationChoice<'_>>,
        calendar_manual: Option<&OriginalCalendarSavedOrchestrationChoice<'_>>,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: impl Fn() -> Result<()>,
    ) -> Result<Option<VerifiedSavedToolPolicySource>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let Some(calculator) = choice.calculator() else {
            return Ok(None);
        };
        let [turn, saved, broker, executor, policy] = choice.pins();
        // The original selector owns operation identity. The locked route
        // below verifies each selected operation against its signed catalog.
        for (pin, (revision, implementation)) in choice
            .pins()
            .iter()
            .chain([calculator])
            .zip(SAVED_CALCULATOR_SOURCES)
        {
            if pin.contract_revision_digest() != revision
                || pin.function_implementation_digest() != implementation
            {
                return Ok(None);
            }
        }
        // The policy anchor proves the independently signed identity. Both
        // the approval policy and the prepared Calculator are executor children.
        ensure!(
            turn.caller_function_id() == self.authority.shell_provider_id
                && saved.caller_function_id() == turn.function_id()
                && broker.caller_function_id() == saved.function_id()
                && executor.caller_function_id() == broker.function_id()
                && policy.caller_function_id() == executor.function_id()
                && calculator.caller_function_id() == executor.function_id(),
            "Saved Tool Policy differs from the signed ordinary Calculator chain"
        );
        let locked = |pin| {
            let mut route = LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget)?;
            route.required_idempotency = Some(SAVED_CALCULATOR_IDEMPOTENCY);
            Ok::<_, anyhow::Error>(route)
        };
        let bundle = LockedSavedProviderBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            side_chat: [None],
            routes: [Some([
                locked(turn)?,
                locked(saved)?,
                locked(broker)?,
                locked(executor)?,
                locked(policy)?,
                locked(calculator)?,
            ])],
            effects: SAVED_CALCULATOR_EFFECTS,
            budget: Arc::clone(budget),
        };
        let mut bundle = bundle.verify(&checkpoint)?;
        let side_chat = choice.side_chat().filter(|[side, side_turn]| {
            let (revision, implementation) = SAVED_CALCULATOR_SIDE_CHAT_SOURCE;
            side.contract_revision_digest() == revision
                && side.function_implementation_digest() == implementation
                && side_turn.contract_revision_digest() == turn.contract_revision_digest()
                && side_turn.function_implementation_digest()
                    == turn.function_implementation_digest()
        });
        if let Some([side, side_turn]) = side_chat {
            ensure!(
                side.caller_function_id() == self.authority.shell_provider_id
                    && side.pack_id() == "tobkiri_side_chat_pack"
                    && side.function_id() == "tobkiri_side_chat_pack.turn"
                    && side_turn.caller_function_id() == side.function_id()
                    && side_turn.function_id() == turn.function_id()
                    && side_turn.operation_id() == turn.operation_id()
                    && side_turn.artifact_digest() == turn.artifact_digest()
                    && side_turn.executable_catalog_digest() == turn.executable_catalog_digest()
                    && saved.caller_function_id() == side_turn.function_id(),
                "Saved Tool Policy differs from the signed Side Chat Calculator chain"
            );
            bundle = bundle.verify_routes(
                &[Some([locked(side)?, locked(side_turn)?])],
                budget,
                &checkpoint,
                ["privileged"; 2],
            )?;
        }
        let Some(calculator) = choice.calculator_authority(budget)? else {
            return Ok(None);
        };
        let incoming = choice
            .incoming_calculator()
            .filter(|pins| {
                same_saved_calculator_target(turn, &pins[4])
                    && pins.iter().zip(INCOMING_CALCULATOR_SOURCES).all(
                        |(pin, (revision, implementation))| {
                            pin.contract_revision_digest() == revision
                                && pin.function_implementation_digest() == implementation
                        },
                    )
            })
            .map(|[tool, effect, send, delivery, recipient]| {
                VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
                    &[Some([
                        locked(tool)?,
                        locked(effect)?,
                        locked(send)?,
                        locked(delivery)?,
                        locked(recipient)?,
                    ])],
                    budget,
                    &checkpoint,
                    ["privileged"; 5],
                )
            })
            .transpose()?;
        let verify_calendar = |entry: Option<&OriginalCalendarSavedOrchestrationChoice<'_>>| {
            entry
                .filter(|entry| {
                    let [_, _, _, guest] = entry.pins();
                    same_saved_calculator_target(saved, guest)
                })
                .map(|entry| {
                    self.calendar_saved_orchestration_bundle(entry, budget)?
                        .verify(&checkpoint)
                })
                .transpose()
        };
        let calendar_bundle = verify_calendar(calendar)?;
        // A retained status dispatch uses the automatic chain and requires
        // the exact Broker implementation that can borrow a stored occurrence.
        let calendar_status = calendar_bundle.is_some()
            && calendar.is_some_and(|entry| {
                let [_, broker, _, _] = entry.pins();
                broker.artifact_digest() == JOB_DISPATCH_STATUS_BROKER_ARTIFACT
            });
        Ok(Some(VerifiedSavedToolPolicySource {
            bundle,
            calculator,
            side_chat: side_chat.is_some(),
            incoming,
            calendar: calendar_bundle,
            calendar_manual: verify_calendar(calendar_manual)?,
            calendar_status,
        }))
    }

    /// Verify the signed desktop Model State entries and its optional catalog
    /// child for the exact application and profile selected at Launch.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn ui_model_state_bundles(
        &self,
        choice: &OriginalUiModelStateSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: impl Fn() -> Result<()>,
    ) -> Result<[Option<VerifiedOrdinarySavedBundle>; 3]> {
        if !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok([None, None, None]);
        }
        let direct = |pin: &OriginalRoutePin| -> Result<VerifiedOrdinarySavedBundle> {
            ensure!(
                pin.caller_function_id() == self.authority.shell_provider_id,
                "Model State entry differs from the selected desktop Shell"
            );
            let route = LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget)?;
            VerifiedOrdinarySavedBundle::new(self)?
                .verify_routes(&[Some([route])], budget, &checkpoint, ["privileged"])
        };
        let read = choice.read().map(direct).transpose()?;
        let write = choice.write().map(direct).transpose()?;
        let mut write_catalog = None;
        if let (Some(writer), Some(catalog)) = (choice.write(), choice.write_catalog()) {
            ensure!(
                catalog.caller_function_id() == writer.function_id(),
                "Model State catalog differs from the selected writer's grant"
            );
            let routes = [
                LockedRegistryRoute::from_lock(&self.bundle_lock, writer, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, catalog, budget)?,
            ];
            write_catalog = Some(VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
                &[Some(routes)], budget, &checkpoint, ["privileged", "privileged"],
            )?);
        }
        Ok([read, write, write_catalog])
    }

    /// Verify only the direct captured conversation mutation of the desktop Shell.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn conversation_title_update_bundle(
        &self,
        choice: &OriginalConversationTitleUpdateSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: impl Fn() -> Result<()>,
    ) -> Result<Option<VerifiedOrdinarySavedBundle>> {
        if !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let pin = choice.manage();
        const REVISION: &str = "sha256:8869274e7d77752a9d1e64e274bf82fab48f10b0a7dd5f316cb5cb528a4407aa";
        if pin.contract_revision_digest() != REVISION {
            return Ok(None);
        }
        ensure!(
            pin.caller_function_id() == self.authority.shell_provider_id,
            "conversation title differs from the selected desktop Shell"
        );
        let mut route = LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget)?;
        route.required_idempotency = Some("none");
        Ok(Some(VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
            &[Some([route])],
            budget,
            checkpoint,
            ["privileged"],
        )?))
    }

    /// Verify the original Preferences writer for the selected desktop application.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn ui_preferences_bundle(
        &self,
        choice: &OriginalUiPreferencesSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: impl Fn() -> Result<()>,
    ) -> Result<Option<VerifiedOrdinarySavedBundle>> {
        if !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let pin = choice.write();
        const REVISION: &str = "sha256:828c859e8c2712743194a9ec053fbe6e5e492baeb7ecf1c6a9ac375b08774dd3";
        if pin.contract_revision_digest() != REVISION {
            return Ok(None);
        }
        ensure!(
            pin.caller_function_id() == self.authority.shell_provider_id,
            "Preferences entry differs from the selected desktop Shell"
        );
        let mut route = LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget)?;
        route.required_idempotency = Some("none");
        Ok(Some(VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
            &[Some([route])], budget, checkpoint, ["privileged"],
        )?))
    }

    /// Verify the original owner, both children, and the compiled disclosure policy.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn ui_settings_view_bundle(
        &self,
        choice: &OriginalUiSettingsViewChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: impl Fn() -> Result<()>,
    ) -> Result<Option<VerifiedOrdinarySavedBundle>> {
        if !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let [owner, models, presentation] = choice.pins();
        let revisions = [
            "sha256:bf2a86f5787194c8301e93586e03495ed4b5d2c6537c9227870943754a5f416c",
            "sha256:2604f5c72ce089f2cfcc4c4561c4b7ac04119c64b52ac1f495ac013d1a946658",
            "sha256:d6e1d7af7ba7009863707c15c253dfe43728453b901c6db7c1d33e0861357967",
        ];
        let implementations = [
            "sha256:ccdcab6cea03aca6af9939c9cfc5bc9cbcc61ed9e90e0285e0aa6130b8e2fec8",
            "sha256:a61f6058b3cbdc86fee44d5b43b8570839a47a93d6998fea569da9a2b6d92b6a",
            "sha256:7d2351d8447d19de8afbf49fb140b02cd508e6b9a07be4de3d89571c2c22ca29",
        ];
        for ((pin, revision), implementation) in
            choice.pins().iter().zip(revisions).zip(implementations)
        {
            if pin.contract_revision_digest() != revision
                || pin.function_implementation_digest() != implementation
            {
                return Ok(None);
            }
        }
        let disclosure_policy = Some((
            "runtime/public-settings-fields.v1.json",
            Digest::hash(include_bytes!(
                "../../../tobkiri_runtime/ecosystem/tobkiri_ui_settings_pack/runtime/public-settings-fields.v1.json"
            )),
        ));
        if let Some(anchor) = choice.reviewer_policy_anchor() {
            if anchor.contract_revision_digest() != APPROVAL_POLICY_REVISION
                || anchor.function_implementation_digest() != APPROVAL_POLICY_IMPLEMENTATION
            {
                return Ok(None);
            }
            ensure!(
                anchor.caller_function_id() == "rumi_tool_local_executor_pack.tool-executor.local"
                    && anchor.pack_id() == "rumi_host_authority_bridge_pack"
                    && anchor.function_id()
                        == "rumi_host_authority_bridge_pack.host-authority.approval-policy"
                    && anchor.contract_id() == "tobkiri.action.host.approval-policy.v1"
                    && anchor.operation_id() == "host.action_approval_policy.select"
                    && anchor.variant_id()
                        == "rumi_host_authority_bridge_pack.host-authority.approval-policy.python"
                    && owner.caller_function_id() == anchor.function_id()
                    && owner.function_id() == "tobkiri.ui.settings.read"
                    && models.caller_function_id() == owner.function_id()
                    && presentation.caller_function_id() == owner.function_id(),
                "Reviewer Settings differs from the independently signed caller chain"
            );
            let mut routes = [
                LockedRegistryRoute::from_lock(&self.bundle_lock, anchor, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, owner, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, models, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, presentation, budget)?,
            ];
            for route in &mut routes {
                route.required_idempotency = Some("none");
            }
            routes[1].required_asset = disclosure_policy;
            return Ok(Some(VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
                &[Some(routes)],
                budget,
                checkpoint,
                ["privileged", "privileged", "read", "pure"],
            )?));
        }

        ensure!(
            owner.caller_function_id() == self.authority.shell_provider_id
                && models.caller_function_id() == owner.function_id()
                && presentation.caller_function_id() == owner.function_id(),
            "Settings view differs from the selected desktop grant chain"
        );
        let mut routes = [
            LockedRegistryRoute::from_lock(&self.bundle_lock, owner, budget)?,
            LockedRegistryRoute::from_lock(&self.bundle_lock, models, budget)?,
            LockedRegistryRoute::from_lock(&self.bundle_lock, presentation, budget)?,
        ];
        for route in &mut routes {
            route.required_idempotency = Some("none");
        }
        routes[0].required_asset = disclosure_policy;
        Ok(Some(VerifiedOrdinarySavedBundle::new(self)?.verify_routes(
            &[Some(routes)], budget, checkpoint, ["privileged", "read", "pure"],
        )?))
    }

    /// Bind the original Workflow grant to the actual owner of the desktop launch.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn workflow_messages_bundle<'pin>(
        &self,
        choice: &'pin OriginalWorkflowMessagesChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedWorkflowMessagesBundle<'pin>>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let [entry, messages] = choice.pins();
        ensure!(
            self.authority.shell_provider_id == "shell.tauri.default"
                && entry.caller_function_id() == self.authority.shell_provider_id
                && messages.caller_function_id() == entry.function_id()
                && self.authority.launch.provider_id == CONVERSATION_COMPLETE_APPLICATION_ID,
            "Workflow Messages differs from the selected desktop launch"
        );
        Ok(Some(LockedWorkflowMessagesBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, entry, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, messages, budget)?,
            ],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the installed documents behind the selected presentation caller.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn application_presentation_bundle<'pin>(
        &self,
        choice: &'pin OriginalApplicationPresentationChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedApplicationPresentationBundle<'pin>>> {
        let [caller, presentation] = choice.pins();
        if !self.owns_runtime_pack(presentation.pack_id()) {
            return Ok(None);
        }
        ensure!(
            caller.caller_function_id() == self.authority.shell_provider_id
                && self.authority.shell_provider_id == "shell.tauri.default"
                && presentation.caller_function_id() == caller.function_id(),
            "application presentation callers differ from the selected Shell and caller chain"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(Some(LockedApplicationPresentationBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [from_lock(caller)?, from_lock(presentation)?],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture both original Shell Execute sources and their nested policy grants.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn shell_policy_bundle<'pin>(
        &self,
        choice: &'pin OriginalShellPolicyChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedShellPolicyBundle<'pin>>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
        {
            return Ok(None);
        }
        let chains = choice.pins();
        let [prepare_source, prepare_policy] = &chains[0];
        let [execute_source, execute_policy] = &chains[1];
        ensure!(
            prepare_source.caller_function_id()
                == "rumi_host_authority_bridge_pack.host-authority.interactive-effect"
                && prepare_source.function_id() == "rumi_shell_execute_pack.shell-prepare.service"
                && prepare_policy.caller_function_id() == prepare_source.function_id()
                && prepare_policy.function_id() == "rumi_shell_policy_pack.shell-policy.inspect"
                && execute_source.caller_function_id()
                    == "rumi_host_authority_bridge_pack.host-authority.interactive-effect"
                && execute_source.function_id() == "rumi_shell_execute_pack.shell-execute.service"
                && execute_policy.caller_function_id() == execute_source.function_id()
                && execute_policy.function_id() == "rumi_shell_policy_pack.shell-policy.inspect",
            "Shell Policy sources differ from the selected Shell callers"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(Some(LockedShellPolicyBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                [from_lock(prepare_source)?, from_lock(prepare_policy)?],
                [from_lock(execute_source)?, from_lock(execute_policy)?],
            ],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the selected MCP Gateway and its exact Host connection-call grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn mcp_gateway_bundle<'pin>(
        &self,
        choice: &'pin OriginalMcpGatewayChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedMcpGatewayBundle<'pin>>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let [gateway, host_call] = choice.pins();
        ensure!(
            gateway.caller_function_id() == "rumi_tool_mcp_executor_pack.tool-executor.mcp"
                && gateway.pack_id() == "rumi_mcp_gateway_pack"
                && gateway.function_id() == "rumi_mcp_gateway_pack.mcp-gateway.call"
                && gateway.operation_id() == "rumi_mcp_gateway_pack.mcp-tool-call"
                && gateway.variant_id() == "rumi_mcp_gateway_pack.mcp-gateway.call.python"
                && host_call.caller_function_id() == gateway.function_id()
                && host_call.pack_id() == "tobkiri_mcp_connection_pack"
                && host_call.function_id() == "mcp.connection.call.service"
                && host_call.operation_id() == "mcp.connection.call"
                && host_call.variant_id() == "mcp.connection.call.service.python",
            "MCP Gateway differs from the selected desktop launch or signed call chain"
        );
        Ok(Some(LockedMcpGatewayBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, gateway, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, host_call, budget)?,
            ],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the selected Media Inspect route, File Inspect child, and Workspace metadata edge.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn media_inspect_bundle<'pin>(
        &self,
        choice: &'pin OriginalMediaInspectChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedMediaInspectBundle<'pin>>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let [media_inspect, file_inspect, workspace_resource] = choice.pins();
        ensure!(
            media_inspect.caller_function_id() == "shell.tauri.default"
                && media_inspect.pack_id() == "rumi_media_inspect_service_pack"
                && media_inspect.function_id()
                    == "rumi_media_inspect_service_pack.media-inspect.service"
                && media_inspect.contract_id() == "tobkiri.service.media.inspect.v1"
                && media_inspect.operation_id() == "rumi_media_inspect_service_pack.media-inspect"
                && media_inspect.variant_id()
                    == "rumi_media_inspect_service_pack.media-inspect.service.python"
                && file_inspect.caller_function_id() == media_inspect.function_id()
                && file_inspect.pack_id() == "rumi_file_inspect_pack"
                && file_inspect.function_id() == "rumi_file_inspect_pack.file-inspect.media"
                && file_inspect.contract_id() == "tobkiri.service.file.inspect.v1"
                && file_inspect.operation_id() == "rumi_file_inspect_pack.file-inspect.for-media"
                && file_inspect.variant_id() == "rumi_file_inspect_pack.file-inspect.media.python"
                && workspace_resource.caller_function_id() == file_inspect.function_id()
                && workspace_resource.pack_id() == "rumi_workspace_mount_pack"
                && workspace_resource.function_id()
                    == "rumi_workspace_mount_pack.workspace-mount.resource"
                && workspace_resource.contract_id() == "tobkiri.resource.workspace.v1"
                && workspace_resource.operation_id() == "rumi_workspace_mount_pack.workspace-resource"
                && workspace_resource.variant_id()
                    == "rumi_workspace_mount_pack.workspace-mount.resource.python",
            "Media Inspect differs from the selected Shell callers or signed File Inspect chain"
        );
        Ok(Some(LockedMediaInspectBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, media_inspect, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, file_inspect, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, workspace_resource, budget)?,
            ],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the exact Saved chat File list chain for the installed Harness.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn file_list_bundle<'pin>(
        &self,
        choice: &'pin OriginalFileListChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedFileListBundle<'pin>>> {
        if self.authority.profile_id != "defaults"
            || !self.owns_runtime_pack("defaultspack")
            || self.authority.shell_provider_id != "shell.tauri.default"
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
            || self.authority.launch.provider_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let [broker, executor, tool, file, workspace] = choice.pins();
        let lock = &self.bundle_lock;
        Ok(Some(LockedFileListBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(lock, broker, budget)?,
                LockedRegistryRoute::from_lock(lock, executor, budget)?,
                LockedRegistryRoute::from_lock(lock, tool, budget)?,
                LockedRegistryRoute::from_lock(lock, file, budget)?,
                LockedRegistryRoute::from_lock(lock, workspace, budget)?,
            ],
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the original owned Conversation operation and its Gateway grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn conversation_complete_bundle<'pin>(
        &self,
        choice: &'pin OriginalConversationCompleteChoice<'pin>,
        health: Option<&'pin OriginalRoutePin>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<LockedConversationCompleteBundle<'pin>>> {
        let [conversation, gateway] = choice.pins();
        if !self.owns_runtime_pack(conversation.pack_id())
            || self.authority.application_id != CONVERSATION_COMPLETE_APPLICATION_ID
        {
            return Ok(None);
        }
        let shell_id = self.authority.shell_provider_id.as_str();
        ensure!(
            shell_id == "shell.tauri.default"
                && conversation.caller_function_id() == shell_id
                && gateway.caller_function_id() == conversation.function_id()
                && health.is_none_or(|pin| pin.caller_function_id() == gateway.function_id())
                && self.authority.launch.provider_id == CONVERSATION_COMPLETE_APPLICATION_ID
                && self.authority.launch.entrypoint_digest == choice.application_artifacts()[1],
            "Conversation Complete differs from the selected Shell and Application launch"
        );
        let lock = &self.bundle_lock;
        Ok(Some(LockedConversationCompleteBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(lock, conversation, budget)?,
                LockedRegistryRoute::from_lock(lock, gateway, budget)?,
            ],
            health: health
                .map(|pin| LockedRegistryRoute::from_lock(lock, pin, budget))
                .transpose()?,
            shell_pack: LockedDocument::pack_from_lock(lock, shell_id, budget)?,
            application_pack: LockedDocument::pack_from_lock(
                lock,
                CONVERSATION_COMPLETE_APPLICATION_ID,
                budget,
            )?,
            choice,
            budget: Arc::clone(budget),
        }))
    }

    /// Capture the original resolver's signed documents for every selected Routing role.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn ai_routing_bundle<'pin>(
        &self,
        selection: &'pin OriginalAiRoutingSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 4>> {
        self.ordinary_ai_bundle(
            OriginalModelResolveRole::ALL.map(|role| selection.pins(role)),
            budget,
        )
    }

    /// Capture the normalizer's signed documents independently of the Routing grants.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn stream_result_bundle<'pin>(
        &self,
        selection: &'pin OriginalStreamResultSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1>> {
        self.ordinary_ai_bundle([Some(selection.pins())], budget)
    }

    /// Capture one usage-cost chain using the original signed Bundle document pins.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn usage_cost_bundle<'pin>(
        &self,
        choice: &'pin OriginalUsageCostChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1>> {
        self.ordinary_ai_bundle([Some(choice.pins())], budget)
    }

    /// Capture the signed Bundle documents behind one saved Gateway health grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn gateway_provider_health_bundle<'pin>(
        &self,
        choice: &'pin OriginalGatewayProviderHealthChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedProviderBundle<'pin, 1, 4>> {
        self.gateway_registry_bundle(
            [Some((choice.side_chat(), choice.pins()))],
            choice.is_side_chat(),
            budget,
        )
    }

    /// Capture the reviewer identity and the two signed Gateway and Health grants.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn reviewer_provider_health_bundle<'pin>(
        &self,
        choice: &'pin OriginalReviewerHealthChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedProviderBundle<'pin, 1, 3>> {
        let policy_identity = choice.policy_anchor();
        let [gateway, health] = choice.pins();
        ensure!(
            gateway.caller_function_id() == policy_identity.function_id()
                && health.caller_function_id() == gateway.function_id(),
            "Reviewer Health differs from its selected signed callers"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedSavedProviderBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            side_chat: [None],
            routes: [Some([
                from_lock(policy_identity)?,
                from_lock(gateway)?,
                from_lock(health)?,
            ])],
            effects: ["privileged"; 3],
            budget: Arc::clone(budget),
        })
    }

    /// Capture one tool-intent normalization chain using the original signed Bundle document pins.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn tool_intents_bundle<'pin>(
        &self,
        choice: &'pin OriginalToolIntentsChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1>> {
        self.ordinary_ai_bundle([Some(choice.pins())], budget)
    }

    /// Capture the signed Bundle documents behind one Gateway request-preparation grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn request_prepare_bundle<'pin>(
        &self,
        choice: &'pin OriginalRequestPrepareChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1>> {
        self.ordinary_ai_bundle([Some(choice.pins())], budget)
    }

    /// Capture the signed Bundle documents behind the original Generate failover grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn failover_bundle<'pin>(
        &self,
        choice: &'pin OriginalFailoverChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1>> {
        self.ordinary_ai_bundle([Some(choice.pins())], budget)
    }

    /// Capture the signed Bundle documents through the original Gateway itself.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn saved_gateway_bundle<'pin>(
        &self,
        choice: &'pin OriginalSavedGatewayChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, 1, 3>> {
        let pins = choice.pins();
        self.require_ordinary_ai_callers(pins)?;
        let [turn, orchestration, gateway] = pins;
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedAiRoutingBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [Some([
                from_lock(turn)?,
                from_lock(orchestration)?,
                from_lock(gateway)?,
            ])],
            budget: Arc::clone(budget),
        })
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn ordinary_ai_bundle<'pin, const ROLES: usize>(
        &self,
        selections: [Option<&'pin [OriginalRoutePin; 4]>; ROLES],
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedAiRoutingBundle<'pin, ROLES>> {
        let mut routes = std::array::from_fn(|_| None);
        for (locked, selection) in routes.iter_mut().zip(selections) {
            let Some(pins) = selection else {
                continue;
            };
            self.require_ordinary_ai_callers(pins)?;
            let [turn, orchestration, gateway, child] = pins;
            let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
            *locked = Some([
                from_lock(turn)?,
                from_lock(orchestration)?,
                from_lock(gateway)?,
                from_lock(child)?,
            ]);
        }
        Ok(LockedAiRoutingBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes,
            budget: Arc::clone(budget),
        })
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn require_ordinary_ai_callers(&self, pins: &[OriginalRoutePin]) -> Result<()> {
        ensure!(
            pins.first()
                .is_some_and(|pin| pin.caller_function_id() == self.authority.shell_provider_id)
                && pins
                    .windows(2)
                    .all(|pair| pair[0].function_id() == pair[1].caller_function_id()),
            "old AI operation callers differ from the selected saved chain"
        );
        Ok(())
    }

    /// Capture the Bundle files already pinned by the original signed resolver.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn saved_local_chat_bundle<'pin>(
        &self,
        selections: [Option<&'pin OriginalSavedLocalChatChoice<'_>>; 2],
        via_side_chat: bool,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedProviderBundle<'pin, 2, 5>> {
        let mut side_chat = [None, None];
        let mut routes = [None, None];
        for ((locked, locked_side), selection) in
            routes.iter_mut().zip(&mut side_chat).zip(selections)
        {
            let Some(selection) = selection else {
                continue;
            };
            let pins = selection.pins();
            let side = selection.side_chat();
            let [turn, orchestration, gateway, adapter, registry] = pins;
            ensure!(
                selection.role().is_side_chat() == via_side_chat,
                "old local chat callers differ from the selected saved chain"
            );
            self.require_saved_provider_callers(side, pins, via_side_chat)?;
            let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
            *locked_side = side
                .map(|pin| from_lock(pin).map(|route| [route]))
                .transpose()?;
            *locked = Some([
                from_lock(turn)?,
                from_lock(orchestration)?,
                from_lock(gateway)?,
                from_lock(adapter)?,
                from_lock(registry)?,
            ]);
        }
        ensure!(
            routes.iter().any(Option::is_some),
            "old local chat has no selected role"
        );
        Ok(LockedSavedProviderBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            side_chat,
            routes,
            effects: [
                "privileged",
                "pure",
                "privileged",
                "privileged",
                "privileged",
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed Gateway-to-Registry grants for the selected saved entry point.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn gateway_provider_snapshot_bundle<'pin>(
        &self,
        selections: [Option<&'pin OriginalGatewayProviderSnapshotChoice<'_>>; 4],
        via_side_chat: bool,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedProviderBundle<'pin, 4, 4>> {
        self.gateway_registry_bundle(
            selections.map(|selection| selection.map(|choice| (choice.side_chat(), choice.pins()))),
            via_side_chat,
            budget,
        )
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn gateway_registry_bundle<'pin, const ROLES: usize>(
        &self,
        selections: [Option<SavedGatewayRegistryPins<'pin>>; ROLES],
        via_side_chat: bool,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedProviderBundle<'pin, ROLES, 4>> {
        let mut side_chat = [const { None }; ROLES];
        let mut routes = [const { None }; ROLES];
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        for ((locked, locked_side), selection) in
            routes.iter_mut().zip(&mut side_chat).zip(selections)
        {
            let Some((side, pins)) = selection else {
                continue;
            };
            self.require_saved_provider_callers(side, pins, via_side_chat)?;
            let [turn, orchestration, gateway, registry] = pins;
            *locked = Some([
                from_lock(turn)?,
                from_lock(orchestration)?,
                from_lock(gateway)?,
                from_lock(registry)?,
            ]);
            *locked_side = side
                .map(|pin| from_lock(pin).map(|route| [route]))
                .transpose()?;
        }
        ensure!(
            routes.iter().any(Option::is_some),
            "old Gateway Provider Registry has no selected role"
        );
        Ok(LockedSavedProviderBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            side_chat,
            routes,
            effects: ["privileged", "pure", "privileged", "privileged"],
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed Bundle documents for the selected Workflow and Registry grants.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn workflow_provider_snapshot_bundle<'pin>(
        &self,
        selection: &'pin OriginalWorkflowProviderSnapshotSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedWorkflowProviderSnapshotBundle<'pin>> {
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        let mut entries = [const { None }; OriginalWorkflowSnapshotEntry::ALL.len()];
        for entry in OriginalWorkflowSnapshotEntry::ALL {
            if let Some(pin) = selection.entry(entry) {
                ensure!(
                    pin.caller_function_id() == self.authority.shell_provider_id
                        && self.authority.shell_provider_id == "shell.tauri.default",
                    "Workflow Provider Registry entry differs from the selected desktop Shell"
                );
                entries[entry.index()] = Some([from_lock(pin)?]);
            }
        }
        let mut callers = [const { None }; OriginalWorkflowSnapshotCaller::ALL.len()];
        for caller in OriginalWorkflowSnapshotCaller::ALL {
            let Some((parent, [caller_pin, registry])) = selection.caller(caller) else {
                continue;
            };
            let prefix = parent.unwrap_or(caller_pin);
            ensure!(
                prefix.caller_function_id() == "tobkiri.workflow.provider"
                    && parent
                        .is_none_or(|pin| caller_pin.caller_function_id() == pin.function_id())
                    && registry.caller_function_id() == caller_pin.function_id(),
                "Workflow Provider Registry chain does not match its selected callers"
            );
            let caller_pin = from_lock(caller_pin)?;
            let registry = from_lock(registry)?;
            callers[caller.index()] = Some(match parent {
                Some(parent) => LockedWorkflowProviderSnapshotCaller::Nested([
                    from_lock(parent)?,
                    caller_pin,
                    registry,
                ]),
                None => LockedWorkflowProviderSnapshotCaller::Direct([caller_pin, registry]),
            });
        }
        Ok(LockedWorkflowProviderSnapshotBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            entries,
            callers,
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed Bundle documents for each Registry read entered from the Shell.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn shell_provider_snapshot_bundle<'pin>(
        &self,
        shell: Option<&'pin OriginalShellProviderSnapshotSelection<'_>>,
        model_save: Option<&'pin OriginalModelSaveSelection<'_>>,
        query: Option<&'pin OriginalQueryProviderSnapshotSelection<'_>>,
        model_access: Option<&'pin OriginalModelAccessProviderSnapshotSelection<'_>>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedShellProviderSnapshotBundle<'pin>> {
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        let lock_direct = |pin: &'pin OriginalRoutePin| {
            ensure!(
                pin.caller_function_id() == self.authority.shell_provider_id
                    && self.authority.shell_provider_id == "shell.tauri.default",
                "old Provider Registry caller differs from the selected desktop Shell"
            );
            Ok::<_, anyhow::Error>([from_lock(pin)?])
        };
        let shell_settings = shell
            .map(OriginalShellProviderSnapshotSelection::provider_read)
            .map(lock_direct)
            .transpose()?;
        let model_access_read = model_access
            .and_then(OriginalModelAccessProviderSnapshotSelection::read)
            .map(lock_direct)
            .transpose()?;
        let model_access_catalog = model_access
            .and_then(OriginalModelAccessProviderSnapshotSelection::catalog)
            .map(lock_direct)
            .transpose()?;
        let model_save = model_save
            .map(|selection| {
                let model_manage = selection.model_manage();
                let provider_read = selection.provider_read();
                ensure!(
                    model_manage.caller_function_id() == self.authority.shell_provider_id
                        && provider_read.caller_function_id() == model_manage.function_id(),
                    "old Model Save Provider Registry callers differ from the selected chain"
                );
                Ok::<_, anyhow::Error>([from_lock(model_manage)?, from_lock(provider_read)?])
            })
            .transpose()?;
        let lock_query = |[owner, provider_read]: &'pin [OriginalRoutePin; 2]| {
            ensure!(
                self.authority.shell_provider_id == "shell.tauri.default"
                    && owner.caller_function_id() == self.authority.shell_provider_id
                    && provider_read.caller_function_id() == owner.function_id(),
                "old query Provider Registry callers differ from the selected desktop Shell chain"
            );
            Ok::<_, anyhow::Error>([from_lock(owner)?, from_lock(provider_read)?])
        };
        let model_search = query
            .and_then(OriginalQueryProviderSnapshotSelection::model_search)
            .map(lock_query)
            .transpose()?;
        let command_datasource = query
            .and_then(OriginalQueryProviderSnapshotSelection::command_datasource)
            .map(lock_query)
            .transpose()?;
        Ok(LockedShellProviderSnapshotBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            shell_settings,
            model_save,
            model_search,
            command_datasource,
            model_access_read,
            model_access_catalog,
            budget: Arc::clone(budget),
        })
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn require_saved_provider_callers(
        &self,
        side_chat: Option<&OriginalRoutePin>,
        pins: &[OriginalRoutePin],
        via_side_chat: bool,
    ) -> Result<()> {
        ensure!(
            side_chat.is_some() == via_side_chat
                && pins.first().is_some_and(|turn| {
                    side_chat.unwrap_or(turn).caller_function_id()
                        == self.authority.shell_provider_id
                        && side_chat
                            .is_none_or(|pin| pin.function_id() == turn.caller_function_id())
                })
                && pins
                    .windows(2)
                    .all(|pair| pair[0].function_id() == pair[1].caller_function_id()),
            "old Provider Registry callers differ from the selected saved chain"
        );
        Ok(())
    }

    /// Capture the signed Bundle documents for the selected start caller's grants.
    pub(crate) fn turn_start_bundle<'pin>(
        &self,
        selection: &'pin OriginalSavedTurnStartChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedTurnStartBundle<'pin>> {
        let [turn, lifecycle] = selection.pins();
        let side_chat = selection.side_chat();
        let first = side_chat.unwrap_or(turn);
        ensure!(
            first.caller_function_id() == self.authority.shell_provider_id
                && side_chat.is_none_or(|side| side.function_id() == turn.caller_function_id())
                && lifecycle.caller_function_id() == turn.function_id(),
            "old Turn start callers differ from the selected Shell and caller chain"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedTurnStartBundle {
            application_root: CoreBuffer::copy_from(
                self.application_root.as_os_str().as_bytes(),
                budget,
            )?,
            bundle_root: CoreBuffer::copy_from(self.bundle_root.as_os_str().as_bytes(), budget)?,
            bundle_lock_digest: Digest::parse(&self.bundle_lock.digest)?,
            side_chat: side_chat.map(from_lock).transpose()?,
            routes: [from_lock(turn)?, from_lock(lifecycle)?],
            budget: Arc::clone(budget),
        })
    }

    /// Capture the exact signed Stop Function selected by the desktop Shell.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn turn_cancellation_bundle<'pin>(
        &self,
        choice: &'pin OriginalSavedTurnCancellationChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedTurnCancellationBundle<'pin>> {
        let pin = choice.pin();
        ensure!(
            self.authority.shell_provider_id == "shell.tauri.default"
                && pin.caller_function_id() == self.authority.shell_provider_id,
            "old Turn Stop caller differs from the selected desktop Shell"
        );
        Ok(LockedTurnCancellationBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            route: LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget)?,
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed automatic Scheduler and Broker documents without a guest route.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn job_dispatch_status_bundle<'pin>(
        &self,
        selection: &'pin OriginalJobDispatchStatusChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedJobDispatchStatusBundle<'pin>> {
        let [scheduler, broker] = selection.pins();
        Ok(LockedJobDispatchStatusBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, scheduler, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, broker, budget)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed Bundle documents for the selected Calendar caller.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn calendar_saved_dispatch_bundle<'pin>(
        &self,
        selection: &'pin OriginalCalendarSavedDispatchChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedCalendarSavedJobBundle<'pin>> {
        self.calendar_saved_job_bundle(selection.pins(), selection.manager(), "privileged", budget)
    }

    /// Capture the signed Calendar chain to the pure saved-complete operation.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn calendar_saved_orchestration_bundle<'pin>(
        &self,
        selection: &'pin OriginalCalendarSavedOrchestrationChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedCalendarSavedJobBundle<'pin>> {
        self.calendar_saved_job_bundle(selection.pins(), selection.manager(), "pure", budget)
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    fn calendar_saved_job_bundle<'pin>(
        &self,
        [scheduler, broker, adapter, target]: &'pin [OriginalRoutePin; 4],
        manager: Option<&'pin OriginalRoutePin>,
        target_effect: &'static str,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedCalendarSavedJobBundle<'pin>> {
        if let Some(manager) = manager {
            ensure!(
                manager.caller_function_id() == self.authority.shell_provider_id
                    && manager.function_id() == scheduler.caller_function_id(),
                "manual Calendar caller differs from the selected Shell and Scheduler chain"
            );
        }
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedCalendarSavedJobBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            manager: manager.map(from_lock).transpose()?,
            routes: [
                from_lock(scheduler)?,
                from_lock(broker)?,
                from_lock(adapter)?,
                from_lock(target)?,
            ],
            target_effect,
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed Bundle documents for each settlement caller's chain.
    pub(crate) fn turn_settlement_bundle<'pin>(
        &self,
        selections: [Option<&'pin OriginalSavedTurnSettlementChoice<'_>>; 4],
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedTurnSettlementBundle<'pin>> {
        let mut routes = [None, None, None, None];
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        for (route, selection) in routes.iter_mut().zip(selections) {
            if let Some(selection) = selection {
                let turn = selection.pin();
                let side_chat = selection.side_chat();
                let first = side_chat.unwrap_or(turn);
                ensure!(
                    first.caller_function_id() == self.authority.shell_provider_id
                        && side_chat
                            .is_none_or(|side| side.function_id() == turn.caller_function_id()),
                    "old Turn settlement callers differ from the selected Shell and caller chain"
                );
                *route = Some(LockedTurnSettlementRoute {
                    side_chat: side_chat.map(from_lock).transpose()?,
                    turn: from_lock(turn)?,
                });
            }
        }
        Ok(LockedTurnSettlementBundle {
            application_root: CoreBuffer::copy_from(
                self.application_root.as_os_str().as_bytes(),
                budget,
            )?,
            bundle_root: CoreBuffer::copy_from(self.bundle_root.as_os_str().as_bytes(), budget)?,
            bundle_lock_digest: Digest::parse(&self.bundle_lock.digest)?,
            routes,
            budget: Arc::clone(budget),
        })
    }

    /// Capture locked Bundle documents for each granted completion chain.
    pub(crate) fn conversation_confirmation_bundle<'pin>(
        &self,
        selections: [Option<&'pin OriginalConversationConfirmationChoice<'_>>; 2],
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedConversationConfirmationBundle<'pin>> {
        let mut routes = [None, None];
        for (route, selection) in routes.iter_mut().zip(selections) {
            if let Some(selection) = selection {
                let turn_caller = selection.turn_caller();
                ensure!(
                    selection.side_chat().is_none()
                        && turn_caller.caller_function_id() == self.authority.shell_provider_id,
                    "old Conversation confirmation caller differs from the selected Shell"
                );
                *route = Some([
                    LockedRegistryRoute::from_lock(&self.bundle_lock, turn_caller, budget)?,
                    LockedRegistryRoute::from_lock(
                        &self.bundle_lock,
                        selection.completion(),
                        budget,
                    )?,
                    LockedRegistryRoute::from_lock(
                        &self.bundle_lock,
                        selection.turn_get(),
                        budget,
                    )?,
                ]);
            }
        }
        Ok(LockedConversationConfirmationBundle {
            root: CoreBuffer::copy_from(self.bundle_root.as_os_str().as_bytes(), budget)?,
            routes,
            budget: Arc::clone(budget),
        })
    }

    /// Capture the four installed routes behind one Side Chat confirmation chain.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn side_chat_confirmation_bundle<'pin>(
        &self,
        selection: &'pin OriginalConversationConfirmationChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSideChatConfirmationBundle<'pin>> {
        let side_chat = selection
            .side_chat()
            .context("Side Chat confirmation has no signed Side Chat entry")?;
        let pins = [
            side_chat,
            selection.turn_caller(),
            selection.completion(),
            selection.turn_get(),
        ];
        ensure!(
            side_chat.caller_function_id() == self.authority.shell_provider_id
                && pins
                    .windows(2)
                    .all(|pair| pair[0].function_id() == pair[1].caller_function_id()),
            "Side Chat confirmation callers differ from the selected Shell and caller chain"
        );
        let [side_chat, turn, completion, get] = pins;
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedSideChatConfirmationBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                from_lock(side_chat)?,
                from_lock(turn)?,
                from_lock(completion)?,
                from_lock(get)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture every locked Pack and catalog through the signed append route.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn conversation_append_bundle<'pin>(
        &self,
        selection: &'pin OriginalConversationAppendChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedConversationAppendBundle<'pin>> {
        let side_chat = selection.side_chat();
        let pins = selection.pins();
        let [turn, orchestration, manage] = pins;
        let first = side_chat.unwrap_or(turn);
        ensure!(
            first.caller_function_id() == self.authority.shell_provider_id
                && side_chat.is_none_or(|side| side.function_id() == turn.caller_function_id())
                && pins
                    .windows(2)
                    .all(|pair| pair[0].function_id() == pair[1].caller_function_id()),
            "saved append callers differ from the selected Shell and caller chain"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedConversationAppendBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            side_chat: side_chat.map(from_lock).transpose()?,
            routes: [
                from_lock(turn)?,
                from_lock(orchestration)?,
                from_lock(manage)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture the signed documents behind this exact Side Chat receipt chain.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn side_chat_saved_receipt_bundle<'pin>(
        &self,
        selection: &'pin OriginalSideChatSavedReceiptChoice<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSideChatSavedReceiptBundle<'pin>> {
        let pins = selection.pins();
        let [side_chat, turn, receipt] = pins;
        ensure!(
            side_chat.caller_function_id() == self.authority.shell_provider_id
                && pins
                    .windows(2)
                    .all(|pair| pair[0].function_id() == pair[1].caller_function_id()),
            "Side Chat saved receipt callers differ from the selected Shell and caller chain"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedSideChatSavedReceiptBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [from_lock(side_chat)?, from_lock(turn)?, from_lock(receipt)?],
            budget: Arc::clone(budget),
        })
    }

    /// Capture locked documents from the selected ordinary saved orchestration pins.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn saved_orchestration_bundle<'pin>(
        &self,
        [turn, orchestration]: [&'pin OriginalRoutePin; 2],
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedSavedOrchestrationBundle<'pin>> {
        ensure!(
            turn.caller_function_id() == self.authority.shell_provider_id,
            "old Saved Turn caller differs from the selected Shell"
        );
        let routes = [
            LockedRegistryRoute::from_lock(&self.bundle_lock, turn, budget)?,
            LockedRegistryRoute::from_lock(&self.bundle_lock, orchestration, budget)?,
        ];
        Ok(LockedSavedOrchestrationBundle {
            root: CoreBuffer::copy_from(self.bundle_root.as_os_str().as_bytes(), budget)?,
            routes,
            budget: Arc::clone(budget),
        })
    }

    /// Capture the exact original Shell grant and independently approved execute target.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn remote_provider_publication_bundle<'pin>(
        &self,
        selection: &'pin OriginalRemoteProviderPublicationSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedPrivilegedRegistryBundle<'pin, 2>> {
        let coordinator = selection.coordinator();
        let provider = selection.provider();
        ensure!(
            coordinator.caller_function_id() == self.authority.shell_provider_id
                && self.authority.shell_provider_id == "shell.tauri.default"
                && provider.caller_function_id() == coordinator.function_id(),
            "remote Provider publication differs from the original desktop execution chain"
        );
        Ok(LockedPrivilegedRegistryBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, coordinator, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, provider, budget)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture only the original Shell coordinator and its Model Access prepare grant.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn model_access_effect_bundle<'pin>(
        &self,
        selection: &'pin OriginalModelAccessEffectSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedPrivilegedRegistryBundle<'pin, 2>> {
        let coordinator = selection.coordinator();
        let provider = selection.provider();
        ensure!(
            coordinator.caller_function_id() == self.authority.shell_provider_id
                && self.authority.shell_provider_id == "shell.tauri.default"
                && provider.caller_function_id() == coordinator.function_id(),
            "Model Access effect differs from the original desktop coordinator chain"
        );
        Ok(LockedPrivilegedRegistryBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                LockedRegistryRoute::from_lock(&self.bundle_lock, coordinator, budget)?,
                LockedRegistryRoute::from_lock(&self.bundle_lock, provider, budget)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Bind the approved policy write to the original signed prepare and
    /// execute entries of the same desktop coordinator.
    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn model_access_publication_bundle<'pin>(
        &self,
        selection: &'pin OriginalModelAccessPublicationSelection<'_>,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedPrivilegedRegistryBundle<'pin, 3>> {
        let coordinator = selection.coordinator();
        let prepare = selection.prepare();
        let execute = selection.execute();
        ensure!(
            coordinator.caller_function_id() == self.authority.shell_provider_id
                && prepare.caller_function_id() == coordinator.function_id()
                && execute.caller_function_id() == coordinator.function_id(),
            "Model Access publication differs from the original desktop execution chain"
        );
        let from_lock = |pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget);
        Ok(LockedPrivilegedRegistryBundle {
            source: VerifiedOrdinarySavedBundle::new(self)?,
            routes: [
                from_lock(coordinator)?,
                from_lock(prepare)?,
                from_lock(execute)?,
            ],
            budget: Arc::clone(budget),
        })
    }

    /// Capture Bundle-relative file identities from the original verified lock.
    /// File reads happen after the Core source borrow has ended.
    pub(crate) fn registry_bundle<'pin>(
        &self,
        provider: Option<&'pin OriginalProviderPrepareSelection<'_>>,
        model: Option<&'pin OriginalModelSettingsSelection<'_>>,
        model_resolve: Option<&'pin OriginalModelResolveSelection<'_>>,
        (conversation_read, saved_receipt): (
            Option<&'pin OriginalConversationReadSelection<'_>>,
            Option<&'pin OriginalSavedReceiptSelection<'_>>,
        ),
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<LockedRegistryBundle<'pin>> {
        let provider_prepare = provider
            .map(|selection| {
                ensure!(
                    selection.coordinator().caller_function_id()
                        == self.authority.shell_provider_id,
                    "old Provider prepare coordinator differs from the selected Shell"
                );
                Ok::<_, anyhow::Error>([
                    LockedRegistryRoute::from_lock(
                        &self.bundle_lock,
                        selection.coordinator(),
                        budget,
                    )?,
                    LockedRegistryRoute::from_lock(
                        &self.bundle_lock,
                        selection.provider(),
                        budget,
                    )?,
                ])
            })
            .transpose()?;
        let model_list = model
            .map(|selection| {
                ensure!(
                    selection.model_list().caller_function_id() == self.authority.shell_provider_id,
                    "old Model list caller differs from the selected Shell"
                );
                LockedRegistryRoute::from_lock(&self.bundle_lock, selection.model_list(), budget)
            })
            .transpose()?;
        let mut model_resolve_routes = [None, None, None, None];
        if let Some(selection) = model_resolve {
            use OriginalModelResolveRole::{Generate, QuoteGenerate, QuoteStream, Stream};
            for (locked, role) in
                model_resolve_routes
                    .iter_mut()
                    .zip([QuoteGenerate, QuoteStream, Generate, Stream])
            {
                *locked = selection
                    .pin(role)
                    .map(|pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget))
                    .transpose()?;
            }
        }
        let mut conversation_routes = [None, None, None];
        if let Some(selection) = conversation_read {
            let shell = selection.shell();
            if let Some(shell) = shell {
                ensure!(
                    shell.caller_function_id() == self.authority.shell_provider_id,
                    "old Conversation read caller differs from the selected Shell"
                );
            }
            for (locked, pin) in conversation_routes.iter_mut().zip([
                shell,
                selection.saved_turn(),
                selection.saved_orchestration(),
            ]) {
                *locked = pin
                    .map(|pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget))
                    .transpose()?;
            }
        }
        let mut receipt_routes = [None, None];
        if let Some(selection) = saved_receipt {
            for (locked, role) in receipt_routes.iter_mut().zip(OriginalSavedReceiptRole::ALL) {
                *locked = selection
                    .pin(role)
                    .map(|pin| LockedRegistryRoute::from_lock(&self.bundle_lock, pin, budget))
                    .transpose()?;
            }
        }
        Ok(LockedRegistryBundle {
            root: CoreBuffer::copy_from(self.bundle_root.as_os_str().as_bytes(), budget)?,
            provider_prepare,
            model_list,
            model_resolve: model_resolve_routes,
            conversation_read: conversation_routes,
            saved_receipt: receipt_routes,
            budget: Arc::clone(budget),
        })
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl<const ROUTES: usize> LockedPrivilegedRegistryBundle<'_, ROUTES> {
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged"; ROUTES],
        )
    }
}

impl LockedRegistryBundle<'_> {
    /// Reread and confirm the locked Pack and executable catalog for each pin.
    pub(crate) fn verify(&self, mut checkpoint: impl FnMut() -> Result<()>) -> Result<()> {
        let root = Path::new(OsStr::from_bytes(self.root.as_bytes()));
        if let Some([coordinator, provider]) = &self.provider_prepare {
            coordinator.verify(root, &self.budget, &mut checkpoint, None)?;
            provider.verify(root, &self.budget, &mut checkpoint, None)?;
        }
        if let Some(model_list) = &self.model_list {
            model_list.verify(root, &self.budget, &mut checkpoint, None)?;
        }
        let mut model_resolve = self.model_resolve.iter().flatten();
        if let Some(first) = model_resolve.next() {
            // Every role targets the same locked Model Pack. Check each signed pin
            // against that Pack and catalog, including the role's own operation.
            let pack = first.pack.read(root, &self.budget, &mut checkpoint)?;
            let catalog = first.catalog.read(root, &self.budget, &mut checkpoint)?;
            for route in std::iter::once(first).chain(model_resolve) {
                checkpoint()?;
                route.verify_documents(&pack, &catalog, Some("read"))?;
            }
        }
        verify_privileged_routes(
            self.conversation_read
                .iter()
                .chain(self.saved_receipt.iter())
                .flatten(),
            root,
            &self.budget,
            &mut checkpoint,
        )?;
        checkpoint()
    }
}

impl LockedTurnSettlementBundle<'_> {
    /// Verify each operation and retain the exact documents for each admitted caller.
    pub(crate) fn verify(
        &self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<[Option<VerifiedTurnEntryBundle>; 4]> {
        let bundle_root = Path::new(OsStr::from_bytes(self.bundle_root.as_bytes()));
        verify_privileged_routes(
            self.routes
                .iter()
                .flatten()
                .filter_map(|route| route.side_chat.as_ref()),
            bundle_root,
            &self.budget,
            &mut checkpoint,
        )?;
        verify_privileged_routes(
            self.routes.iter().flatten().map(|route| &route.turn),
            bundle_root,
            &self.budget,
            &mut checkpoint,
        )?;
        checkpoint()?;
        let mut verified = [None, None, None, None];
        for (result, route) in verified.iter_mut().zip(&self.routes) {
            if let Some(route) = route {
                *result = Some(VerifiedTurnEntryBundle::from_routes(
                    &self.application_root,
                    bundle_root,
                    &self.bundle_lock_digest,
                    route.side_chat.as_ref(),
                    &route.turn,
                )?);
            }
        }
        Ok(verified)
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedTurnCancellationBundle<'_> {
    /// Verify the privileged original Stop Function and retain its physical documents.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &[Some([self.route])],
            &self.budget,
            checkpoint,
            ["privileged"],
        )
    }
}

impl LockedTurnStartBundle<'_> {
    /// Verify every original variant and privileged operation for this start caller.
    pub(crate) fn verify(
        &self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedTurnEntryBundle> {
        let bundle_root = Path::new(OsStr::from_bytes(self.bundle_root.as_bytes()));
        if let Some(side_chat) = &self.side_chat {
            side_chat.verify(
                bundle_root,
                &self.budget,
                &mut checkpoint,
                Some("privileged"),
            )?;
        }
        verify_privileged_routes(
            self.routes.iter(),
            bundle_root,
            &self.budget,
            &mut checkpoint,
        )?;
        checkpoint()?;
        let [turn, _] = &self.routes;
        VerifiedTurnEntryBundle::from_routes(
            &self.application_root,
            bundle_root,
            &self.bundle_lock_digest,
            self.side_chat.as_ref(),
            turn,
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedJobDispatchStatusBundle<'_> {
    /// Verify both privileged routes and retain their installed signed documents.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged", "privileged"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedCalendarSavedJobBundle<'_> {
    /// Verify each operation's effects and retain its signed Bundle documents.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        if let Some(manager) = self.manager {
            let [scheduler, broker, adapter, target] = self.routes;
            self.source.verify_routes(
                &[Some([manager, scheduler, broker, adapter, target])],
                &self.budget,
                checkpoint,
                [
                    "privileged",
                    "privileged",
                    "privileged",
                    "privileged",
                    self.target_effect,
                ],
            )
        } else {
            self.source.verify_routes(
                &[Some(self.routes)],
                &self.budget,
                checkpoint,
                ["privileged", "privileged", "privileged", self.target_effect],
            )
        }
    }
}

impl VerifiedTurnEntryDocuments {
    fn from_route(route: &LockedRegistryRoute<'_>) -> Result<Self> {
        Ok(Self {
            pack: (
                route.pack.path.as_str()?.to_owned(),
                route.pack.digest.clone(),
            ),
            catalog: (
                route.catalog.path.as_str()?.to_owned(),
                route.catalog.digest.clone(),
            ),
        })
    }

    fn matches_lock(&self, lock: &VerifiedBundleLock, pack_id: &str) -> bool {
        let (pack_path, pack_digest) = &self.pack;
        let (catalog_path, catalog_digest) = &self.catalog;
        lock.pack_paths.get(pack_id) == Some(pack_path)
            && lock.authority_roles.get(pack_path) == Some(&BundleEntryKind::Pack)
            && lock.authority_digests.get(pack_path).map(String::as_str)
                == Some(pack_digest.as_str())
            && lock.sidecar_digests.get(catalog_path).map(String::as_str)
                == Some(catalog_digest.as_str())
    }
}

impl VerifiedTurnEntryBundle {
    fn from_routes(
        application_root: &CoreBuffer,
        bundle_root: &Path,
        bundle_lock_digest: &Digest,
        side_chat: Option<&LockedRegistryRoute<'_>>,
        turn: &LockedRegistryRoute<'_>,
    ) -> Result<Self> {
        Ok(Self {
            application_root: Path::new(OsStr::from_bytes(application_root.as_bytes())).into(),
            bundle_root: bundle_root.into(),
            bundle_lock_digest: bundle_lock_digest.clone(),
            side_chat: side_chat
                .map(VerifiedTurnEntryDocuments::from_route)
                .transpose()?,
            turn: VerifiedTurnEntryDocuments::from_route(turn)?,
        })
    }

    /// Bind the current signed resolution to the exact installed source used for admission.
    pub(crate) fn require_source(&self, sources: &NativeApplicationSources) -> Result<()> {
        let lock = &sources.bundle_lock;
        ensure!(
            self.application_root == sources.application_root
                && self.bundle_root == sources.bundle_root
                && self.bundle_lock_digest.as_str() == lock.digest
                && sources.authority.shell_provider_id == "shell.tauri.default"
                && self.turn.matches_lock(lock, "rumi_turn_runtime_pack")
                && self
                    .side_chat
                    .as_ref()
                    .is_none_or(|documents| documents.matches_lock(lock, "tobkiri_side_chat_pack")),
            "signed Turn entry source differs from the admitted launch"
        );
        Ok(())
    }

    /// Recheck the locked bytes for every Pack in the admitted caller chain.
    pub(crate) fn revalidate(
        &self,
        budget: &Arc<dyn AllocationBudget>,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let documents = std::iter::once(("bundle.lock.json", &self.bundle_lock_digest)).chain(
            self.side_chat
                .iter()
                .chain(std::iter::once(&self.turn))
                .flat_map(|documents| {
                    [
                        (documents.pack.0.as_str(), &documents.pack.1),
                        (documents.catalog.0.as_str(), &documents.catalog.1),
                    ]
                }),
        );
        for (path, digest) in documents {
            LockedDocument::new(path, digest.as_str(), budget)?.read_bytes(
                &self.bundle_root,
                budget,
                &mut checkpoint,
            )?;
        }
        checkpoint()
    }

    #[cfg(all(test, target_os = "macos", feature = "native-first-setup"))]
    pub(crate) fn fixture(via_side_chat: bool) -> Self {
        Self {
            application_root: PathBuf::new(),
            bundle_root: PathBuf::new(),
            bundle_lock_digest: Digest::hash(b"test Bundle lock"),
            side_chat: via_side_chat.then(|| VerifiedTurnEntryDocuments {
                pack: (String::new(), Digest::hash(b"test Side Chat Pack")),
                catalog: (String::new(), Digest::hash(b"test Side Chat catalog")),
            }),
            turn: VerifiedTurnEntryDocuments {
                pack: (String::new(), Digest::hash(b"test Turn Pack")),
                catalog: (String::new(), Digest::hash(b"test Turn catalog")),
            },
        }
    }
}

impl LockedConversationConfirmationBundle<'_> {
    /// Verify each original variant and its catalog's effect class.
    pub(crate) fn verify(&self, mut checkpoint: impl FnMut() -> Result<()>) -> Result<()> {
        let root = Path::new(OsStr::from_bytes(self.root.as_bytes()));
        // Turn Resource is catalogued as privileged at the operation level.
        // The captured Completion client restricts its use to GET.
        verify_privileged_routes(
            self.routes
                .iter()
                .flatten()
                .flat_map(|[turn, _, get]| [turn, get]),
            root,
            &self.budget,
            &mut checkpoint,
        )?;
        verify_privileged_routes(
            self.routes
                .iter()
                .flatten()
                .map(|[_, completion, _]| completion),
            root,
            &self.budget,
            &mut checkpoint,
        )?;
        checkpoint()
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedSideChatConfirmationBundle<'_> {
    /// Verify and retain the installed Pack and catalog for each grant.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged"; 4],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedSavedOrchestrationBundle<'_> {
    /// Verify the original privileged Turn and pure Orchestration operations.
    pub(crate) fn verify(&self, mut checkpoint: impl FnMut() -> Result<()>) -> Result<()> {
        let root = Path::new(OsStr::from_bytes(self.root.as_bytes()));
        let [turn, orchestration] = &self.routes;
        turn.verify(root, &self.budget, &mut checkpoint, Some("privileged"))?;
        orchestration.verify(root, &self.budget, &mut checkpoint, Some("pure"))?;
        checkpoint()
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedConversationAppendBundle<'_> {
    /// Verify and retain the signed physical documents for the selected append caller.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        let [turn, orchestration, manage] = self.routes;
        if let Some(side_chat) = self.side_chat {
            self.source.verify_routes(
                &[Some([side_chat, turn, orchestration, manage])],
                &self.budget,
                checkpoint,
                ["privileged", "privileged", "pure", "privileged"],
            )
        } else {
            self.source.verify_routes(
                &[Some([turn, orchestration, manage])],
                &self.budget,
                checkpoint,
                ["privileged", "pure", "privileged"],
            )
        }
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedSideChatSavedReceiptBundle<'_> {
    /// Verify the grant chain and retain the physical source for subsequent reads.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged"; 3],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl<const ROLES: usize, const PINS: usize> LockedSavedProviderBundle<'_, ROLES, PINS> {
    /// Verify each role against the selected Packs, including Side Chat for its own entry.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        let source =
            self.source
                .verify_routes(&self.routes, &self.budget, &mut checkpoint, self.effects)?;
        if self.side_chat.iter().any(Option::is_some) {
            return source.verify_routes(&self.side_chat, &self.budget, checkpoint, ["privileged"]);
        }
        Ok(source)
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedShellProviderSnapshotBundle<'_> {
    /// Verify and retain the documents behind each original caller's own grant.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<[Option<VerifiedOrdinarySavedBundle>; 6]> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        let mut verify_direct = |routes: Option<[LockedRegistryRoute<'_>; 1]>| {
            routes
                .map(|routes| {
                    self.source.clone().verify_routes(
                        &[Some(routes)],
                        &self.budget,
                        &mut checkpoint,
                        ["privileged"],
                    )
                })
                .transpose()
        };
        let shell_settings = verify_direct(self.shell_settings)?;
        let model_access_read = verify_direct(self.model_access_read)?;
        let model_access_catalog = verify_direct(self.model_access_catalog)?;
        let mut verify_nested = |routes: Option<[LockedRegistryRoute<'_>; 2]>| {
            routes
                .map(|routes| {
                    self.source.clone().verify_routes(
                        &[Some(routes)],
                        &self.budget,
                        &mut checkpoint,
                        ["privileged"; 2],
                    )
                })
                .transpose()
        };
        Ok([
            shell_settings,
            verify_nested(self.model_save)?,
            verify_nested(self.model_search)?,
            verify_nested(self.command_datasource)?,
            model_access_read,
            model_access_catalog,
        ])
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedWorkflowProviderSnapshotBundle<'_> {
    /// Verify the shared Workflow Pack once and retain each caller's own signed documents.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedWorkflowProviderSnapshotRoutes> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        let prefix = self.source.verify_routes(
            &self.entries,
            &self.budget,
            &mut checkpoint,
            ["privileged"],
        )?;
        let mut callers = [const { None }; OriginalWorkflowSnapshotCaller::ALL.len()];
        for (verified, caller) in callers.iter_mut().zip(self.callers) {
            let Some(caller) = caller else {
                continue;
            };
            *verified = Some(match caller {
                LockedWorkflowProviderSnapshotCaller::Direct(routes) => {
                    prefix.clone().verify_routes(
                        &[Some(routes)],
                        &self.budget,
                        &mut checkpoint,
                        ["privileged"; 2],
                    )?
                }
                LockedWorkflowProviderSnapshotCaller::Nested(routes) => {
                    prefix.clone().verify_routes(
                        &[Some(routes)],
                        &self.budget,
                        &mut checkpoint,
                        ["privileged"; 3],
                    )?
                }
            });
        }
        Ok((self.entries.each_ref().map(Option::is_some), callers))
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl<const ROLES: usize> LockedAiRoutingBundle<'_, ROLES> {
    /// Verify each role against the signed Turn, Orchestration, Gateway, and AI operation Packs.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &self.routes,
            &self.budget,
            checkpoint,
            ["privileged", "pure", "privileged", "privileged"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedAiRoutingBundle<'_, 1, 3> {
    /// Verify the signed Turn, Orchestration and Gateway Packs for this role.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &self.routes,
            &self.budget,
            checkpoint,
            ["privileged", "pure", "privileged"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedApplicationPresentationBundle<'_> {
    /// Prove the original caller's signed read and its effect-free nested operation.
    pub(crate) fn verify(
        self,
        checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged", "pure"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedShellPolicyBundle<'_> {
    /// Verify both source Packs and both independent nested policy grants.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        let mut source = self.source;
        source.revalidate(&self.budget, &mut checkpoint)?;
        let [prepare, execute] = self.routes;
        source.verify_routes(
            &[Some(prepare), Some(execute)],
            &self.budget,
            checkpoint,
            ["privileged", "read"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedMcpGatewayBundle<'_> {
    /// Verify the original PackVM gateway and its privileged Host call separately.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        let source = self.source;
        source.revalidate(&self.budget, &mut checkpoint)?;
        let [gateway, host_call] = self.routes;
        let source = source.verify_routes(
            &[Some([gateway])],
            &self.budget,
            &mut checkpoint,
            ["external_effect"],
        )?;
        source.verify_routes(
            &[Some([host_call])],
            &self.budget,
            checkpoint,
            ["privileged"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedMediaInspectBundle<'_> {
    /// Verify the read route, privileged File Inspect call, and privileged Workspace metadata call.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        let source = self.source;
        source.revalidate(&self.budget, &mut checkpoint)?;
        let [media_inspect, file_inspect, workspace_resource] = self.routes;
        let source = source.verify_routes(
            &[Some([media_inspect])],
            &self.budget,
            &mut checkpoint,
            ["read"],
        )?;
        let source = source.verify_routes(
            &[Some([file_inspect])],
            &self.budget,
            &mut checkpoint,
            ["privileged"],
        )?;
        source.verify_routes(
            &[Some([workspace_resource])],
            &self.budget,
            checkpoint,
            ["privileged"],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedFileListBundle<'_> {
    /// Verify each original executable and Pack record in the received chain.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            checkpoint,
            ["privileged"; 5],
        )
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedWorkflowMessagesBundle<'_> {
    /// Physically read the selected Bundle lock and both original executable catalogs and Packs.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        let mut source = self.source;
        source.revalidate(&self.budget, &mut checkpoint)?;
        for (route, effect, version, implementation_path) in [
            (
                &self.routes[0],
                "privileged",
                "4.0.0",
                "runtime/provider.py",
            ),
            (&self.routes[1], "pure", "1.0.0", "runtime/messages.py"),
        ] {
            let root = &source.bundle_root;
            let pack = route.pack.read(root, &self.budget, &mut checkpoint)?;
            let catalog = route.catalog.read(root, &self.budget, &mut checkpoint)?;
            checkpoint()?;
            route.verify_documents(&pack, &catalog, Some(effect))?;
            let variant = unique_row(&catalog, "variants", "variant_id", route.pin.variant_id())?;
            let operation = unique_row(
                &variant,
                "operations",
                "operation_id",
                route.pin.operation_id(),
            )?;
            ensure!(
                text_matches(&variant, "implementation_path", implementation_path)
                    && text_matches(&operation, "contract_version", version),
                "Workflow Messages original implementation or contract version differs"
            );
            for document in [&route.pack, &route.catalog] {
                source
                    .documents
                    .push((document.path.as_str()?.to_owned(), document.digest.clone()));
            }
        }
        checkpoint()?;
        Ok(source)
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl LockedConversationCompleteBundle<'_> {
    /// Prove the original pure Conversation operation and its privileged Gateway child.
    pub(crate) fn verify(
        self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<VerifiedOrdinarySavedBundle> {
        self.source.revalidate(&self.budget, &mut checkpoint)?;
        let mut source = self.source.verify_routes(
            &[Some(self.routes)],
            &self.budget,
            &mut checkpoint,
            ["pure", "privileged"],
        )?;
        if let Some(health) = self.health {
            source = source.verify_routes(
                &[Some([health])],
                &self.budget,
                &mut checkpoint,
                ["privileged"],
            )?;
        }
        for (document, pack_id, kind, [artifact, executable]) in [
            (
                self.shell_pack,
                "shell.tauri.default",
                "shell",
                self.choice.shell_artifacts(),
            ),
            (
                self.application_pack,
                CONVERSATION_COMPLETE_APPLICATION_ID,
                "application",
                self.choice.application_artifacts(),
            ),
        ] {
            let pack = document.read(&source.bundle_root, &self.budget, &mut checkpoint)?;
            let identity = pack
                .get_key("pack")
                .context("missing locked launch Pack identity")?;
            let function = unique_row(&pack, "functions", "id", pack_id)?;
            ensure!(
                text_matches(&identity, "id", pack_id)
                    && text_matches(&identity, "kind", kind)
                    && text_matches(&identity, "artifact_digest", artifact)
                    && text_matches(&function, "implementation_digest", executable),
                "Conversation Complete differs from the signed Shell or Application Pack"
            );
            source
                .documents
                .push((document.path.as_str()?.to_owned(), document.digest));
        }
        checkpoint()?;
        Ok(source)
    }
}

#[cfg(all(target_os = "macos", feature = "native-first-setup"))]
impl VerifiedOrdinarySavedBundle {
    fn verify_routes<const N: usize>(
        mut self,
        routes: &[Option<[LockedRegistryRoute<'_>; N]>],
        budget: &Arc<dyn AllocationBudget>,
        mut checkpoint: impl FnMut() -> Result<()>,
        effects: [&str; N],
    ) -> Result<Self> {
        for (index, effect) in effects.into_iter().enumerate() {
            verify_locked_routes(
                routes.iter().flatten().map(|routes| &routes[index]),
                &self.bundle_root,
                budget,
                &mut checkpoint,
                effect,
            )?;
        }
        checkpoint()?;
        let first = routes
            .iter()
            .flatten()
            .next()
            .context("saved proof has no route")?;
        self.documents.reserve(2 * first.len());
        for route in first {
            for document in [&route.pack, &route.catalog] {
                self.documents
                    .push((document.path.as_str()?.to_owned(), document.digest.clone()));
            }
        }
        Ok(self)
    }
}

fn verify_privileged_routes<'a>(
    routes: impl Iterator<Item = &'a LockedRegistryRoute<'a>>,
    root: &Path,
    budget: &Arc<dyn AllocationBudget>,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    verify_locked_routes(routes, root, budget, checkpoint, "privileged")
}

fn verify_locked_routes<'a>(
    mut routes: impl Iterator<Item = &'a LockedRegistryRoute<'a>>,
    root: &Path,
    budget: &Arc<dyn AllocationBudget>,
    checkpoint: &mut impl FnMut() -> Result<()>,
    effect: &str,
) -> Result<()> {
    if let Some(first) = routes.next() {
        let pack = first.pack.read(root, budget, checkpoint)?;
        let catalog = first.catalog.read(root, budget, checkpoint)?;
        for route in std::iter::once(first).chain(routes) {
            checkpoint()?;
            ensure!(
                route.pack.digest == first.pack.digest
                    && route.catalog.digest == first.catalog.digest,
                "legacy Registry routes select different Bundle documents"
            );
            route.verify_documents(&pack, &catalog, Some(effect))?;
        }
    }
    Ok(())
}

struct LockedRegistryRoute<'pin> {
    pin: &'pin OriginalRoutePin,
    pack: LockedDocument,
    catalog: LockedDocument,
    required_idempotency: Option<&'static str>,
    required_asset: Option<(&'static str, Digest)>,
}

impl<'pin> LockedRegistryRoute<'pin> {
    fn from_lock(
        lock: &VerifiedBundleLock,
        pin: &'pin OriginalRoutePin,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Self> {
        let pack_id = pin.pack_id();
        let (catalog_path, catalog_digest) = lock
            .sidecar_digests
            .iter()
            .find(|(path, _)| {
                // The Bundle verifier already enforced each catalog's path and Pack identity.
                path.strip_prefix("packs/")
                    .and_then(|name| name.strip_suffix(".executables.v4.json"))
                    == Some(pack_id)
            })
            .context("legacy Registry executable catalog is absent from the accepted Bundle")?;
        Ok(Self {
            pin,
            pack: LockedDocument::pack_from_lock(lock, pack_id, budget)?,
            catalog: LockedDocument::new(catalog_path, catalog_digest, budget)?,
            required_idempotency: None,
            required_asset: None,
        })
    }

    fn verify(
        &self,
        root: &Path,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: &mut impl FnMut() -> Result<()>,
        effect_class: Option<&str>,
    ) -> Result<()> {
        let pack = self.pack.read(root, budget, checkpoint)?;
        let catalog = self.catalog.read(root, budget, checkpoint)?;
        self.verify_documents(&pack, &catalog, effect_class)
    }

    fn verify_documents(
        &self,
        pack: &CoreValue,
        catalog: &CoreValue,
        effect_class: Option<&str>,
    ) -> Result<()> {
        let pin = self.pin;
        let pack_identity = pack
            .get_key("pack")
            .context("missing locked Pack identity")?;
        let integrity = pack
            .get_key("integrity")
            .context("missing locked Pack integrity")?;
        let source_identity = integrity.get_key("source_identity");
        // The original Bundle verifier checked the catalog's closed schema and digest,
        // and only allowed a materialization alias on source-bound projections.
        let canonical_catalog_digest = catalog
            .get_key("materialization_catalog_digest")
            .filter(|value| value.as_str().is_some())
            .or_else(|| catalog.get_key("catalog_digest"));
        ensure!(
            text_matches(&pack_identity, "id", pin.pack_id())
                && text_matches(&pack_identity, "artifact_digest", pin.artifact_digest())
                && text_matches(catalog, "pack_id", pin.pack_id())
                && source_identity
                    .as_ref()
                    .and_then(CoreValue::as_str)
                    .is_some_and(|source| { text_matches(catalog, "source_identity", source) })
                && canonical_catalog_digest
                    .as_ref()
                    .and_then(CoreValue::as_str)
                    == Some(pin.executable_catalog_digest()),
            "legacy Registry Pack or canonical catalog identity differs from the selected pin"
        );
        let sidecar = unique_row(pack, "artifacts", "path", "executables.v4.json")?;
        ensure!(
            text_matches(&sidecar, "kind", "sidecar")
                && text_matches(&sidecar, "digest", self.catalog.digest.as_str()),
            "legacy Registry Pack does not commit the selected locked catalog bytes"
        );

        if let Some((path, digest)) = &self.required_asset {
            let asset = unique_row(pack, "artifacts", "path", path)?;
            ensure!(
                text_matches(&asset, "kind", "asset")
                    && text_matches(&asset, "digest", digest.as_str()),
                "legacy Registry Pack does not commit the required compiled asset"
            );
        }
        let function = unique_row(pack, "functions", "id", pin.function_id())?;
        let provider = unique_row(pack, "provider_catalog", "provider_id", pin.function_id())?;
        let operation = unique_row(
            pack,
            "operation_catalog",
            "operation_id",
            pin.operation_id(),
        )?;
        let contract = unique_row(pack, "contracts", "contract_id", pin.contract_id())?;
        let variant = unique_row(catalog, "variants", "variant_id", pin.variant_id())?;
        let variant_operation =
            unique_row(&variant, "operations", "operation_id", pin.operation_id())?;
        if let Some(effect_class) = effect_class {
            ensure!(
                text_matches(&variant_operation, "effect_class", effect_class),
                "legacy Registry executable operation effect differs from the selected route"
            );
        }
        if let Some(idempotency) = self.required_idempotency {
            ensure!(
                text_matches(&variant_operation, "idempotency", idempotency),
                "legacy Registry executable idempotency differs from the selected route"
            );
        }
        let implementation_path = variant.get_key("implementation_path");
        let implementation = unique_row(
            pack,
            "artifacts",
            "path",
            implementation_path
                .as_ref()
                .and_then(CoreValue::as_str)
                .context("missing locked executable path")?,
        )?;

        let matches = |row: &CoreValue, fields: &[(&str, &str)]| {
            fields
                .iter()
                .all(|(key, expected)| text_matches(row, key, expected))
        };
        let operation_id = pin.operation_id();
        let contract_id = pin.contract_id();
        let revision = pin.contract_revision_digest();
        let implementation_digest = pin.function_implementation_digest();
        ensure!(
            matches(
                &function,
                &[
                    ("implementation_digest", implementation_digest),
                    ("contract_revision_digest", revision),
                    ("isolation", pin.domain_kind()),
                ]
            ) && matches(
                &provider,
                &[
                    ("owner", pin.pack_id()),
                    ("contract_reference", contract_id)
                ]
            ) && matches(
                &operation,
                &[
                    ("owner", pin.pack_id()),
                    ("contract_reference", contract_id),
                    ("provider_id", pin.function_id()),
                ]
            ) && matches(
                &variant,
                &[
                    ("function_id", pin.function_id()),
                    ("implementation_digest", implementation_digest),
                    ("platform", pin.platform()),
                    ("architecture", pin.architecture()),
                    ("runtime_abi", pin.runtime_abi()),
                    ("backend", pin.backend()),
                    ("execution_kind", pin.execution_kind()),
                ]
            ) && matches(
                &implementation,
                &[("kind", "executable"), ("digest", implementation_digest)]
            ) && matches(
                &variant_operation,
                &[("contract_id", contract_id), ("revision_digest", revision)]
            ) && text_matches(&contract, "revision_digest", revision)
                && [&function, &provider, &contract].into_iter().all(|row| {
                    row.get_key("operations").and_then(|value| {
                        Some(
                            value
                                .array()?
                                .iter()
                                .filter(|item| item.as_str() == Some(operation_id))
                                .count(),
                        )
                    }) == Some(1)
                }),
            "legacy Registry Pack or variant does not match the selected function and operation"
        );
        Ok(())
    }
}

struct LockedDocument {
    path: CoreBuffer,
    digest: Digest,
}

impl LockedDocument {
    fn pack_from_lock(
        lock: &VerifiedBundleLock,
        pack_id: &str,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Self> {
        let path = lock
            .pack_paths
            .get(pack_id)
            .filter(|path| lock.authority_roles.get(*path) == Some(&BundleEntryKind::Pack))
            .context("legacy Registry Pack is absent from the accepted Bundle authority")?;
        let digest = lock
            .authority_digests
            .get(path)
            .context("legacy Registry Pack is missing its accepted Bundle digest")?;
        Self::new(path, digest, budget)
    }

    fn new(path: &str, digest: &str, budget: &Arc<dyn AllocationBudget>) -> Result<Self> {
        Ok(Self {
            path: CoreBuffer::copy_from(path.as_bytes(), budget)?,
            digest: Digest::parse(digest)?,
        })
    }

    fn read(
        &self,
        root: &Path,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: &mut impl FnMut() -> Result<()>,
    ) -> Result<CoreValue> {
        let path = self.path.as_str()?;
        let bytes = self.read_bytes(root, budget, checkpoint)?;
        CoreValue::parse_guest(bytes.as_bytes(), budget)
            .with_context(|| format!("could not decode locked Bundle entry {path}"))
    }

    fn read_bytes(
        &self,
        root: &Path,
        budget: &Arc<dyn AllocationBudget>,
        checkpoint: &mut impl FnMut() -> Result<()>,
    ) -> Result<CoreBuffer> {
        checkpoint()?;
        let path = self.path.as_str()?;
        let mut failure = None;
        let bytes = read_relative_with(
            root,
            path,
            MAX_CANONICAL_JSON_BYTES as u64,
            |reader, size| {
                let bytes = CoreBuffer::write_exact(size as usize, budget, |target| {
                    for chunk in target.chunks_mut(8192) {
                        if let Err(error) =
                            checkpoint().and_then(|()| reader.read_exact(chunk).map_err(Into::into))
                        {
                            failure = Some(error);
                            return Err(AllocationError::Invalid);
                        }
                    }
                    Ok(())
                })
                .map_err(|_| CanonError::Limit("legacy Registry Bundle input"))?;
                Ok(bytes)
            },
        );
        if let Some(error) = failure {
            return Err(error);
        }
        let bytes = bytes.with_context(|| format!("could not read locked Bundle entry {path}"))?;
        checkpoint()?;
        ensure!(
            Digest::hash(bytes.as_bytes()) == self.digest,
            "locked Bundle digest changed: {path}"
        );
        Ok(bytes)
    }
}

fn text_matches(value: &CoreValue, key: &str, expected: &str) -> bool {
    value.get_key(key).as_ref().and_then(CoreValue::as_str) == Some(expected)
}

fn unique_row(value: &CoreValue, list: &str, key: &str, id: &str) -> Result<CoreValue> {
    let rows = value
        .get_key(list)
        .with_context(|| format!("missing locked {list}"))?;
    let rows = rows
        .array()
        .with_context(|| format!("invalid locked {list}"))?;
    let mut rows = rows.iter().filter(|row| text_matches(row, key, id));
    let row = rows
        .next()
        .with_context(|| format!("missing selected row in locked {list}"))?;
    if rows.next().is_some() {
        bail!("ambiguous selected row in locked {list}");
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, time::SystemTime};
    use tobkiri_core::AllocationRequest;

    struct TestBudget;

    impl AllocationBudget for TestBudget {
        fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn side_chat_turn_entry_revalidates_both_packs_and_the_bundle_lock() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-turn-start-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let root_path = root.0.canonicalize().unwrap();
        let bundle_lock = "bundle.lock.json";
        let turn_pack = "packs/rumi_turn_runtime_pack.json";
        let turn_catalog = "packs/rumi_turn_runtime_pack.executables.v4.json";
        let side_pack = "packs/tobkiri_side_chat_pack.json";
        let side_catalog = "packs/tobkiri_side_chat_pack.executables.v4.json";
        let paths = [
            bundle_lock,
            turn_pack,
            turn_catalog,
            side_pack,
            side_catalog,
        ];
        for path in paths {
            fs::write(root_path.join(path), path).unwrap();
        }
        let document = |path: &str| (path.to_owned(), Digest::hash(path.as_bytes()));
        let ordinary = VerifiedTurnEntryBundle {
            application_root: root_path.clone(),
            bundle_root: root_path.clone(),
            bundle_lock_digest: Digest::hash(bundle_lock.as_bytes()),
            side_chat: None,
            turn: VerifiedTurnEntryDocuments {
                pack: document(turn_pack),
                catalog: document(turn_catalog),
            },
        };
        let side_chat = VerifiedTurnEntryBundle {
            side_chat: Some(VerifiedTurnEntryDocuments {
                pack: document(side_pack),
                catalog: document(side_catalog),
            }),
            ..ordinary.clone()
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for path in paths {
            side_chat.revalidate(&budget, || Ok(())).unwrap();
            fs::write(root_path.join(path), b"changed").unwrap();
            let error = side_chat.revalidate(&budget, || Ok(())).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("locked Bundle digest changed: {path}")
            );
            assert_eq!(
                ordinary.revalidate(&budget, || Ok(())).is_ok(),
                [side_pack, side_catalog].contains(&path)
            );
            fs::write(root_path.join(path), path).unwrap();
        }
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn saved_tool_policy_calculator_pins_match_all_original_executable_catalogs() {
        let operations = [
            "rumi_turn_runtime_pack.turn-saved",
            "saved_complete",
            "rumi_tool_broker_pack.tool-invoke",
            "rumi_tool_local_executor_pack.tool-local-execute",
            "host.action_approval_policy.select",
            "rumi_default_tools_pack.calculator-evaluate",
            "tobkiri_side_chat_pack.side-chat-turn",
        ];
        let catalogs: [&[u8]; SAVED_CALCULATOR_SOURCES.len() + 1] = [
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_turn_runtime_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/tobkiri_conversation_orchestration_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_tool_broker_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_tool_local_executor_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_host_authority_bridge_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/rumi_default_tools_pack.executables.v4.json"),
            include_bytes!("../../../tobkiri_runtime/ecosystem/defaultspack/v4/packs/tobkiri_side_chat_pack.executables.v4.json"),
        ];
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        for ((((revision, implementation), operation_id), effect), bytes) in
            SAVED_CALCULATOR_SOURCES
                .into_iter()
                .chain([SAVED_CALCULATOR_SIDE_CHAT_SOURCE])
                .zip(operations)
                .zip(SAVED_CALCULATOR_EFFECTS.into_iter().chain(["privileged"]))
                .zip(catalogs)
        {
            let catalog = CoreValue::parse_guest(bytes, &budget).unwrap();
            let variants = catalog.get_key("variants").unwrap();
            let variants = variants.array().unwrap();
            let mut matching = variants.iter().filter_map(|variant| {
                unique_row(&variant, "operations", "operation_id", operation_id)
                    .ok()
                    .map(|operation| (variant, operation))
            });
            let (variant, operation) = matching.next().unwrap();
            assert!(matching.next().is_none());
            assert!(text_matches(
                &variant,
                "implementation_digest",
                implementation
            ));
            assert!(text_matches(&operation, "revision_digest", revision));
            assert!(text_matches(&operation, "effect_class", effect));
            assert!(text_matches(
                &operation,
                "idempotency",
                SAVED_CALCULATOR_IDEMPOTENCY
            ));
        }
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn ordinary_gateway_bundles_revalidate_only_their_own_documents_and_bundle_lock() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-stream-bundle-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let bundle_lock = "bundle.lock.json";
        let normalizer = "packs/rumi_ai_stream_pack.executables.v4.json";
        let usage = "packs/rumi_ai_usage_pack.executables.v4.json";
        let routing = "packs/rumi_ai_routing_pack.executables.v4.json";
        for path in [bundle_lock, normalizer, usage, routing] {
            fs::write(root.0.join(path), path).unwrap();
        }
        let proof = |document: &str| VerifiedOrdinarySavedBundle {
            application_root: root.0.clone(),
            bundle_root: root.0.canonicalize().unwrap(),
            bundle_lock_digest: Digest::hash(bundle_lock.as_bytes()),
            documents: vec![(document.to_owned(), Digest::hash(document.as_bytes()))],
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        fs::write(root.0.join(routing), b"changed").unwrap();

        for (selected, unrelated) in [(normalizer, usage), (usage, normalizer)] {
            let bundle = proof(selected);
            fs::write(root.0.join(unrelated), b"changed").unwrap();
            bundle.revalidate(&budget, || Ok(())).unwrap();
            fs::write(root.0.join(unrelated), unrelated).unwrap();
            for document in [selected, bundle_lock] {
                fs::write(root.0.join(document), b"changed").unwrap();
                let error = bundle.revalidate(&budget, || Ok(())).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("locked Bundle digest changed: {document}")
                );
                fs::write(root.0.join(document), document).unwrap();
            }
        }
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn remote_provider_publication_bundle_revalidates_its_execute_sources_and_lock() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-remote-provider-publication-source-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let paths = [
            "bundle.lock.json",
            "packs/coordinator.pack.json",
            "packs/coordinator.executables.json",
            "packs/provider-execute.pack.json",
            "packs/provider-execute.executables.json",
        ];
        for path in paths {
            fs::write(root.0.join(path), path).unwrap();
        }
        let source = VerifiedOrdinarySavedBundle {
            application_root: root.0.clone(),
            bundle_root: root.0.canonicalize().unwrap(),
            bundle_lock_digest: Digest::hash(paths[0].as_bytes()),
            documents: paths[1..]
                .iter()
                .map(|path| ((*path).into(), Digest::hash(path.as_bytes())))
                .collect(),
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        source.revalidate(&budget, || Ok(())).unwrap();
        for path in paths {
            fs::write(root.0.join(path), b"changed").unwrap();
            assert!(source.revalidate(&budget, || Ok(())).is_err(), "{path}");
            fs::write(root.0.join(path), path).unwrap();
        }
        assert!(source
            .revalidate(&budget, || anyhow::bail!("ended owner"))
            .is_err());
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn model_access_effect_bundle_revalidates_both_original_sources_and_lock() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-model-access-effect-source-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let paths = [
            "bundle.lock.json",
            "packs/coordinator.pack.json",
            "packs/coordinator.executables.json",
            "packs/provider.pack.json",
            "packs/provider.executables.json",
        ];
        for path in paths {
            fs::write(root.0.join(path), path).unwrap();
        }
        let source = VerifiedOrdinarySavedBundle {
            application_root: root.0.clone(),
            bundle_root: root.0.canonicalize().unwrap(),
            bundle_lock_digest: Digest::hash(paths[0].as_bytes()),
            documents: paths[1..]
                .iter()
                .map(|path| ((*path).into(), Digest::hash(path.as_bytes())))
                .collect(),
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        source.revalidate(&budget, || Ok(())).unwrap();
        for path in paths {
            fs::write(root.0.join(path), b"changed").unwrap();
            assert!(source.revalidate(&budget, || Ok(())).is_err(), "{path}");
            fs::write(root.0.join(path), path).unwrap();
        }
        assert!(source
            .revalidate(&budget, || anyhow::bail!("ended owner"))
            .is_err());
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn shell_policy_verified_bundle_revalidates_both_selected_sources() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-shell-policy-source-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let root_path = root.0.canonicalize().unwrap();
        let bundle_lock = "bundle.lock.json";
        let documents = [
            "packs/rumi_shell_execute_pack.json",
            "packs/rumi_shell_execute_pack.executables.v4.json",
            "packs/rumi_shell_policy_pack.json",
            "packs/rumi_shell_policy_pack.executables.v4.json",
        ];
        for path in std::iter::once(bundle_lock).chain(documents) {
            fs::write(root_path.join(path), path).unwrap();
        }
        let proof = VerifiedOrdinarySavedBundle {
            application_root: root_path.clone(),
            bundle_root: root_path.clone(),
            bundle_lock_digest: Digest::hash(bundle_lock.as_bytes()),
            documents: documents
                .iter()
                .map(|path| ((*path).to_owned(), Digest::hash(path.as_bytes())))
                .collect(),
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        proof.revalidate(&budget, || Ok(())).unwrap();

        for path in std::iter::once(bundle_lock).chain(documents) {
            fs::write(root_path.join(path), b"changed").unwrap();
            assert_eq!(
                proof
                    .revalidate(&budget, || Ok(()))
                    .unwrap_err()
                    .to_string(),
                format!("locked Bundle digest changed: {path}")
            );
            fs::write(root_path.join(path), path).unwrap();
        }

        fs::remove_file(root_path.join(documents[3])).unwrap();
        assert!(proof.revalidate(&budget, || Ok(())).is_err());
    }

    #[cfg(all(target_os = "macos", feature = "native-first-setup"))]
    #[test]
    fn job_dispatch_status_bundle_revalidates_its_prefix_and_lock_without_saved_guests() {
        struct Root(PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Root(std::env::temp_dir().join(format!(
            "tobkiri-job-dispatch-status-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        fs::create_dir_all(root.0.join("packs")).unwrap();
        let root_path = root.0.canonicalize().unwrap();
        let bundle_lock = "bundle.lock.json";
        let documents = [
            "packs/rumi_scheduler_runtime_pack.json",
            "packs/rumi_scheduler_runtime_pack.executables.v4.json",
            "packs/rumi_job_action_broker_pack.json",
            "packs/rumi_job_action_broker_pack.executables.v4.json",
        ];
        for path in std::iter::once(bundle_lock).chain(documents) {
            fs::write(root_path.join(path), path).unwrap();
        }
        let proof = VerifiedOrdinarySavedBundle {
            application_root: root_path.clone(),
            bundle_root: root_path.clone(),
            bundle_lock_digest: Digest::hash(bundle_lock.as_bytes()),
            documents: documents
                .iter()
                .map(|path| ((*path).to_owned(), Digest::hash(path.as_bytes())))
                .collect(),
        };
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        // No adapter, Turn, or Wasm receipt is installed in this fixture.
        proof.revalidate(&budget, || Ok(())).unwrap();
        for path in std::iter::once(bundle_lock).chain(documents) {
            fs::write(root_path.join(path), b"changed").unwrap();
            assert_eq!(
                proof
                    .revalidate(&budget, || Ok(()))
                    .unwrap_err()
                    .to_string(),
                format!("locked Bundle digest changed: {path}")
            );
            fs::write(root_path.join(path), path).unwrap();
        }
        let cancelled = proof.revalidate(&budget, || bail!("status source cancelled"));
        assert_eq!(
            cancelled.unwrap_err().to_string(),
            "status source cancelled"
        );
        let selected = root_path.join(documents[0]);
        fs::remove_file(&selected).unwrap();
        symlink(root_path.join(documents[1]), selected).unwrap();
        assert!(proof.revalidate(&budget, || Ok(())).is_err());
    }

    #[test]
    fn locked_document_rejects_replacement_and_preserves_checkpoint_failure() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tobkiri-locked-provider-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("selected.json");
        let original = br#"{"pin":"original"}"#;
        fs::write(&path, original).unwrap();
        let budget: Arc<dyn AllocationBudget> = Arc::new(TestBudget);
        let document =
            LockedDocument::new("selected.json", Digest::hash(original).as_str(), &budget).unwrap();

        let value = document.read(&root, &budget, &mut || Ok(())).unwrap();
        assert!(text_matches(&value, "pin", "original"));
        let mut checks = 0;
        let cancelled = document.read(&root, &budget, &mut || {
            checks += 1;
            ensure!(checks < 2, "inspection cancelled");
            Ok(())
        });
        assert_eq!(cancelled.unwrap_err().to_string(), "inspection cancelled");

        fs::write(&path, br#"{"pin":"modified"}"#).unwrap();
        assert!(document
            .read(&root, &budget, &mut || Ok(()))
            .unwrap_err()
            .to_string()
            .contains("digest changed"));
        let other = root.join("other.json");
        fs::write(&other, original).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        let symlink = document.read(&root, &budget, &mut || Ok(()));
        fs::remove_dir_all(&root).unwrap();
        assert!(symlink.is_err());
    }
}

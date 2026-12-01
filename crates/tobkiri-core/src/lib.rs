//! In-process Core and Session facade shared by desktop and terminal hosts.

#[cfg(unix)]
pub use tobkiri_canon::files::read_relative_with;
pub use tobkiri_canon::{
    AllocationBudget, AllocationError, AllocationKind, AllocationRequest, CanonError, CanonValue,
    CoreBuffer, CoreBufferBuilder, CoreRef, CoreValue, Digest, MAX_BYTES, Variant, digest, encode,
    ids, parse,
};
pub use tobkiri_flow::{CoreStream, RunEvent, RunEventKind, RunHandle, StepError};
pub use tobkiri_gate::{
    ApprovalAnswer, ApprovalPrompt, ApprovalReviewBatch, EffectRequest, GateError, HostError,
    HostIo, NativeSetupInvocation, PermissionSet, Risk, TrustedPrompt, UiEmbed,
};
pub use tobkiri_store::ProfileCommitProgress;
/// Generic Pack authoring and verification functions exposed by Core.
pub mod pack {
    pub use tobkiri_manifest::source::SourceCatalog;
    pub use tobkiri_manifest::{
        PackManifest, PackSignature, RuntimeSpec, ShapeKind, VerifiedPack, build_tpk,
        generate_manifest, parse_manifest, sign_manifest, verify_directory, verify_tpk,
        verify_tpk_reader_in_catalog,
    };
}
/// Structural Profile parsing exposed by the Core facade.
pub mod profile {
    pub use tobkiri_profile::{
        ConflictReport, Profile, PublishedProfile, compile, parse_profile, parse_published,
    };
}

mod admission;
mod capacity;
mod completion;
mod consumed_entry_terminal;
mod core;
mod error;
mod execution_frames;
mod filesystem_registry;
mod funded_arc;
mod housekeeping;
mod inputs;
mod journal;
#[cfg(unix)]
mod native_declared_artifact;
/// Opt-in native coordination candidate, separate from the product route.
#[cfg(feature = "native-shared-state")]
#[doc(hidden)]
pub mod native_flight;
/// Opt-in Host job-lifetime candidate; actual Pack callback binding is pending.
#[cfg(feature = "native-shared-state")]
#[doc(hidden)]
pub mod native_job;
mod native_profile_review;
#[cfg(unix)]
mod native_provider_registry;
mod native_setup_archives;
#[cfg(feature = "native-shared-state")]
mod native_state_registry;
mod outcomes;
#[cfg(test)]
mod policy_tests;
mod process_authorization;
mod process_catalog;
mod profile_review;
mod profile_save_review;
mod profiles;
mod repair;
mod runtime_owner;
mod session;
#[cfg(test)]
mod test_support;
mod tracked_stream;
mod ui_operation_delivery;
mod ui_operation_preparation;

pub use core::{
    Core, CoreConfig, NativeProfileSaveCheckpoint, ProfileRecoveryStatus, ProfileStartBinding,
};
pub use error::CoreError;
pub use execution_frames::UiOperationPublishAttempt;
pub use filesystem_registry::{FilesystemRights, FilesystemRoot};
pub use journal::AuditRunJournal;
#[cfg(unix)]
pub use native_declared_artifact::{
    LegacyConversationParentRead, LegacyConversationReadCandidate, LegacyConversationRecheck,
    LegacyProviderRegistryRead, LegacyRegistryRead, NativeArtifactDeclaration, NativeArtifactError,
    NativeArtifactInspection, NativeDeclaredArtifactSource, OriginalRegistryDocument,
    PreparedLegacyConversationRecheck,
};
#[cfg(unix)]
pub use native_provider_registry::{NativeProviderRegistry, NativeRegistry};
pub use native_setup_archives::NativeSetupArchives;
pub use process_catalog::ProcessRegistrationError;
pub use profile_review::{
    FilesystemPermissionReview, PermissionReview, ProfileReview, ProfileReviewCapacity,
    ProfileReviewConflict, ProfileReviewError, ProfileReviewIdentity, ProfileReviewPack,
    ProfileReviewPackLimit, ReviewedTarget, SecretPermissionReview, StoragePermissionReview,
    TargetReviewStatus, UserOriginReview,
};
pub use profile_save_review::ProfileSavePrecondition;
pub use repair::{RepairBinding, RepairOffer};
pub use runtime_owner::RuntimeOwner;
pub use session::{
    NativeInput, NativeInputCompletion, NativeInputEvent, NativeInputRouteResult,
    NativeInputRouteStatus, NativeInputRunHandle, NativeInputStatus, Session, UI_STREAM_MAX_BATCH,
    UiAttachment, UiCallResult, UiInvokeRequest, UiOperationCloseControl, UiOperationCloseHandle,
    UiStreamCleanupControl, UiStreamCleanupOwner,
};
pub use ui_operation_preparation::{UiOperationPreparation, UiOperationTermination};

/// Immutable verified source bytes retaining their original Core load charge.
pub use tobkiri_manifest::source::SourceBytes as VerifiedSourceBytes;

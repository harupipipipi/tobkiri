//! Fixed native entry points for the original Profile Registries.
use super::{NativeSetupStore, NativeState, entry::ensure_active};
use crate::owned_values::core_to_val;
use anyhow::{Context, Result, bail, ensure};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, io, sync::Arc};
use tobkiri_canon::{
    AllocationBudget, AllocationError, AllocationKind, AllocationRequest, CoreBuffer, CoreRef,
    CoreValue, ids::ShapeRef,
};
use tobkiri_gate::ControlKind;
use tobkiri_manifest::{
    Cardinality, RuntimeSpec, ShapeKind, VerifiedPack, WitFunction, WitType, source::StagedArtifact,
};
use wasmtime::component::types::{ComponentFunc, ComponentInstance, ComponentItem, Type};
use wasmtime::component::{BudgetedBox, BudgetedString, BudgetedVec, Component, Linker, Val};
use wasmtime::{Engine, Store};

#[path = "native_legacy_registry/model_access_publication.rs"]
mod model_access_publication;
pub use model_access_publication::verify_legacy_provider_model_access_publication_declaration;
use model_access_publication::{MODEL_ACCESS_PUBLICATION, model_access_publication_rejection};

const PROVIDER_PACK: &str = "local.provider-registry";
const MODEL_PACK: &str = "local.model-registry";
const CONVERSATION_PACK: &str = "local.saved-conversation";
const FLOW: &str = "tobkiri:core/flow@1.2.0";
const CLOCK: &str = "tobkiri:core/clock@1.2.0";
const NOW_MS: &str = "now-ms";
const PROFILE: &str = "current-profile";
const CALLBACK: &str = "invoke-callback";
const OBSERVE_ID: u64 = 1;
const ERROR_CODES: [&str; 9] = [
    "denied",
    "approval-required",
    "cancelled",
    "not-found",
    "invalid",
    "limit-exceeded",
    "conflict",
    "unavailable",
    "internal",
];
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
const MAX_COMPONENT_BYTES: u64 = 4 * 1024 * 1024;

struct RegistryExport {
    pack: &'static str,
    shape: &'static str,
    interface: &'static str,
    function: &'static str,
    error_subject: &'static str,
    parameters: &'static [&'static str],
    reads: u8,
    clock: RegistryClock,
}

#[derive(Clone, Copy)]
enum RegistryClock {
    None,
    Required,
    ForReplacement,
    WallMilliseconds(u8),
}

const PREPARE: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-configuration-live@1.0",
    interface: "local:provider-registry/legacy-configuration-live@1.0.0",
    function: "prepare-local",
    error_subject: "legacy Provider prepare",
    parameters: &["request", "observe"],
    reads: 2,
    clock: RegistryClock::None,
};
const PREPARE_PUBLIC: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-public-configuration-live@1.0",
    interface: "local:provider-registry/legacy-public-configuration-live@1.0.0",
    function: "prepare-public",
    error_subject: "legacy public Provider prepare",
    parameters: &["request", "request-digest", "observe"],
    reads: 2,
    clock: RegistryClock::None,
};
const REMOTE_PROTOCOLS: [&str; 2] = ["openai-compatible", "anthropic"];
const VALIDATE_COMMIT: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-configuration-commit@1.0",
    interface: "local:provider-registry/legacy-configuration-commit@1.0.0",
    function: "validate-local",
    error_subject: "legacy Provider prepare",
    parameters: &["request", "plan", "observe"],
    reads: 3,
    clock: RegistryClock::None,
};
const STAGE_COMMIT: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-configuration-apply@1.0",
    interface: "local:provider-registry/legacy-configuration-apply@1.0.0",
    function: "stage-local",
    error_subject: "legacy Provider prepare",
    parameters: &["request", "plan", "observe"],
    reads: 4,
    clock: RegistryClock::Required,
};
const REMOTE_PROVIDER_PUBLICATION: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-remote-publication@1.0",
    interface: "local:provider-registry/legacy-remote-publication@1.0.0",
    function: "stage-remote",
    error_subject: "legacy remote Provider publication proposal",
    parameters: &[
        "prepared-record",
        "credential-handle",
        "expected-revision",
        "document",
    ],
    reads: 0,
    clock: RegistryClock::WallMilliseconds(1),
};
const PROVIDER_SNAPSHOT: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-resource@1.0",
    interface: "local:provider-registry/legacy-resource@1.0.0",
    function: "snapshot",
    error_subject: "legacy Provider Registry snapshot",
    parameters: &["document", "settings-projection"],
    reads: 0,
    clock: RegistryClock::None,
};
const PROVIDER_HEALTH: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-health@1.0",
    interface: "local:provider-registry/legacy-health@1.0.0",
    function: "health",
    error_subject: "legacy Provider Registry health",
    parameters: &["document"],
    reads: 0,
    clock: RegistryClock::None,
};
const MODEL_ACCESS_PROJECTION: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.model-access-projection@1.0",
    interface: "local:provider-registry/model-access-projection@1.0.0",
    function: "project",
    error_subject: "legacy Provider Model Access projection",
    parameters: &["document", "request"],
    reads: 0,
    clock: RegistryClock::None,
};
const MODEL_ACCESS_EFFECT: RegistryExport = RegistryExport {
    pack: PROVIDER_PACK,
    shape: "local.provider-registry.legacy-model-access-effect@1.0",
    interface: "local:provider-registry/legacy-model-access-effect@1.0.0",
    function: "validate-pending-effect",
    error_subject: "legacy Provider Model Access approval data",
    parameters: &["request", "plan"],
    reads: 0,
    clock: RegistryClock::None,
};
const MODEL_LIST: RegistryExport = RegistryExport {
    pack: MODEL_PACK,
    shape: "local.model-registry.legacy-settings@1.0",
    interface: "local:model-registry/legacy-settings@1.0.0",
    function: "list-models",
    error_subject: "legacy Model Registry list",
    parameters: &["document"],
    reads: 0,
    clock: RegistryClock::None,
};
const MODEL_RESOLVE: RegistryExport = RegistryExport {
    pack: MODEL_PACK,
    shape: "local.model-registry.legacy-resolve@1.0",
    interface: "local:model-registry/legacy-resolve@1.0.0",
    function: "resolve",
    error_subject: "legacy Model Registry resolve",
    parameters: &["document", "identifier"],
    reads: 0,
    clock: RegistryClock::None,
};
const MODEL_SAVE: RegistryExport = RegistryExport {
    pack: MODEL_PACK,
    shape: "local.model-registry.legacy-save@1.0",
    interface: "local:model-registry/legacy-save@1.0.0",
    function: "stage-model",
    error_subject: "legacy Model Registry save",
    parameters: &["request", "provider", "observe"],
    reads: 1,
    clock: RegistryClock::ForReplacement,
};
const CONVERSATION_GET: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-read@1.0",
    interface: "local:saved-conversation/legacy-read@1.0.0",
    function: "get",
    error_subject: "legacy Conversation read",
    parameters: &["document", "conversation-id"],
    reads: 0,
    clock: RegistryClock::None,
};
const CONVERSATION_LIST: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-list@1.0",
    interface: "local:saved-conversation/legacy-list@1.0.0",
    function: "list",
    error_subject: "legacy Conversation list",
    parameters: &["document"],
    reads: 0,
    clock: RegistryClock::None,
};
const CONVERSATION_LIST_PRESENTATION: RegistryExport = RegistryExport {
    shape: "local.saved-conversation.legacy-list-presentation@1.0",
    interface: "local:saved-conversation/legacy-list-presentation@1.0.0",
    ..CONVERSATION_LIST
};
const CONVERSATION_LINKED_CONTEXT: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-linked-context@1.0",
    interface: "local:saved-conversation/legacy-linked-context@1.0.0",
    function: "get",
    error_subject: "legacy Conversation linked context read",
    parameters: &["document", "conversation-id"],
    reads: 0,
    clock: RegistryClock::None,
};
const CONVERSATION_RECEIPT: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-receipt@1.0",
    interface: "local:saved-conversation/legacy-receipt@1.0.0",
    function: "get",
    error_subject: "legacy Conversation saved receipt read",
    parameters: &["document", "turn-id"],
    reads: 0,
    clock: RegistryClock::None,
};
const CONVERSATION_CONFIRMATION: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-confirmation@1.0",
    interface: "local:saved-conversation/legacy-confirmation@1.0.0",
    function: "confirm",
    error_subject: "legacy Conversation completion confirmation",
    parameters: &["document", "turn"],
    reads: 0,
    clock: RegistryClock::None,
};
const CONVERSATION_APPEND: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-append@1.0",
    interface: "local:saved-conversation/legacy-append@1.0.0",
    function: "append",
    error_subject: "legacy Conversation append",
    parameters: &["document", "request"],
    reads: 0,
    clock: RegistryClock::WallMilliseconds(3),
};
const CONVERSATION_TITLE_UPDATE: RegistryExport = RegistryExport {
    pack: CONVERSATION_PACK,
    shape: "local.saved-conversation.legacy-title-update@1.0",
    interface: "local:saved-conversation/legacy-title-update@1.0.0",
    function: "propose",
    error_subject: "legacy Conversation title update",
    parameters: &["document", "request"],
    reads: 0,
    clock: RegistryClock::WallMilliseconds(1),
};

enum LegacyProviderOperation<'a> {
    Prepare,
    Validate(&'a CoreValue),
    Stage(&'a CoreValue),
}

enum RegistryInput<'a> {
    Provider {
        request: &'a CoreValue,
        plan: Option<&'a CoreValue>,
        read: LegacyProviderRegistryRead,
    },
    ProviderPublic {
        request: &'a CoreValue,
        digest: &'a str,
        read: LegacyProviderRegistryRead,
    },
    LockedProviderPublication {
        subject: &'a str,
        update: &'a str,
        expected_revision: &'a str,
        document: Option<&'a str>,
    },
    ProviderSnapshot {
        document: Option<&'a str>,
        settings_projection: bool,
    },
    ModelAccessProjection {
        document: Option<&'a str>,
        request: &'a str,
    },
    ModelAccessEffect {
        request: &'a str,
        plan: &'a str,
    },
    DocumentOnly(Option<&'a str>),
    DocumentLookup {
        document: Option<&'a str>,
        identifier: &'a str,
    },
    ConversationStage {
        document: &'a str,
        request: &'a str,
    },
    ModelSave {
        request: &'a CoreValue,
        provider: &'a CoreValue,
        read: LegacyRegistryRead,
    },
}

/// A closed domain error from a legacy Registry operation. Only fixed codes
/// leave the guest boundary, keeping Registry data out of errors and logs.
#[derive(Debug)]
pub struct LegacyRegistryError {
    code: &'static str,
    subject: &'static str,
    public_prepare_code: Option<&'static str>,
    model_access_effect_code: Option<&'static str>,
    conversation_title_update_code: Option<&'static str>,
    conversation_title_update_preclock: bool,
    remote_provider_publication_code: Option<&'static str>,
    remote_provider_publication_preclock: bool,
    model_access_publication_code: Option<&'static str>,
    model_access_publication_preclock: bool,
}

impl LegacyRegistryError {
    /// Reuse the closed nominal provider code when an authenticated native
    /// Registry read used the ordinary Session dispatch.
    pub fn from_session_reply(error: &tobkiri_flow::StepError) -> Option<Self> {
        let (code, public_message) = crate::dispatch::public_provider_failure(&error.code)?;
        (error.message == public_message).then_some(Self {
            code,
            subject: "Session Registry read",
            public_prepare_code: None,
            model_access_effect_code: None,
            conversation_title_update_code: None,
            conversation_title_update_preclock: false,
            remote_provider_publication_code: None,
            remote_provider_publication_preclock: false,
            model_access_publication_code: None,
            model_access_publication_preclock: false,
        })
    }

    /// The typed Core ABI code returned by the fixed entry point.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// The fixed source failure for a live public Provider prepare export.
    pub fn public_prepare_code(&self) -> Option<&'static str> {
        self.public_prepare_code
    }

    /// The fixed rejection reason from the Model Access DATA validator.
    pub fn model_access_effect_code(&self) -> Option<&'static str> {
        self.model_access_effect_code
    }

    /// The fixed source or compatibility rejection from title proposal.
    pub fn conversation_title_update_code(&self) -> Option<&'static str> {
        self.conversation_title_update_code
    }

    /// An explicit title compatibility or size rejection before its clock read.
    pub fn conversation_title_update_needs_original_owner(&self) -> bool {
        self.conversation_title_update_preclock
    }

    /// The fixed source or capacity rejection of the remote Provider proposal.
    pub fn remote_provider_publication_code(&self) -> Option<&'static str> {
        self.remote_provider_publication_code
    }

    /// Compatibility selection proved by a fixed remote rejection and the
    /// original clock allowance remaining unused.
    pub fn remote_provider_publication_needs_original_owner(&self) -> bool {
        self.remote_provider_publication_preclock
    }

    /// The fixed reason for the original locked Model Access proposal.
    pub fn model_access_publication_code(&self) -> Option<&'static str> {
        self.model_access_publication_code
    }

    /// The guest explicitly declined this domain while its clock was unused.
    pub fn model_access_publication_needs_original_owner(&self) -> bool {
        self.model_access_publication_preclock
    }
}

impl fmt::Display for LegacyRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} returned {}", self.subject, self.code)
    }
}

impl std::error::Error for LegacyRegistryError {}

/// Trusted native reader of the original Profile's fixed legacy Registry.
/// The supplied budget owns the bytes returned to the isolated guest.
pub type LegacyRegistryRead =
    Box<dyn FnMut(&Arc<dyn AllocationBudget>) -> Result<Option<CoreBuffer>> + Send>;

pub use LegacyRegistryRead as LegacyProviderRegistryRead;

/// Verify the private read-only Provider Registry declaration from the receipt.
pub fn verify_legacy_provider_snapshot_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &PROVIDER_SNAPSHOT)?;
    declared_registry_function(pack, &PROVIDER_SNAPSHOT)?;
    Ok(())
}

/// Verify the separate read-only declaration for a sanitized Provider request.
pub fn verify_legacy_provider_public_prepare_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &PREPARE_PUBLIC)?;
    declared_registry_function(pack, &PREPARE_PUBLIC)?;
    Ok(())
}

/// Verify the exact private declaration of the post-credential save proposal.
pub fn verify_legacy_remote_provider_publication_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &REMOTE_PROVIDER_PUBLICATION)?;
    declared_registry_function(pack, &REMOTE_PROVIDER_PUBLICATION)?;
    Ok(())
}

/// Verify the private read-only Provider Registry health declaration from the receipt.
pub fn verify_legacy_provider_health_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &PROVIDER_HEALTH)?;
    declared_registry_function(pack, &PROVIDER_HEALTH)?;
    Ok(())
}

/// Verify the private Model Access projection declaration of the receipt-bound Registry Pack.
pub fn verify_legacy_provider_model_access_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &MODEL_ACCESS_PROJECTION)?;
    declared_registry_function(pack, &MODEL_ACCESS_PROJECTION)?;
    Ok(())
}

/// Verify the exact private declaration for Model Access approval DATA.
pub fn verify_legacy_provider_model_access_effect_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &MODEL_ACCESS_EFFECT)?;
    declared_registry_function(pack, &MODEL_ACCESS_EFFECT)?;
    Ok(())
}

/// Verify a receipt-checked Pack's fixed Model Save declaration at Launch.
/// The native invocation still checks the Component's actual imports and export.
pub fn verify_legacy_model_save_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &MODEL_SAVE)?;
    declared_registry_function(pack, &MODEL_SAVE)?;
    Ok(())
}

/// Check the receipt-verified declaration for fixed, private Model resolution.
/// Verify the actual Component ABI independently when it is invoked.
pub fn verify_legacy_model_resolve_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &MODEL_RESOLVE)?;
    declared_registry_function(pack, &MODEL_RESOLVE)?;
    Ok(())
}

/// Check the receipt-verified declaration for the fixed Conversation read.
/// The actual Component ABI is checked independently at invocation.
pub fn verify_legacy_conversation_read_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_GET)?;
    declared_registry_function(pack, &CONVERSATION_GET)?;
    Ok(())
}

/// Check the separate, read-only Conversation list declared by the signed archive.
pub fn verify_legacy_conversation_list_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_LIST)?;
    declared_registry_function(pack, &CONVERSATION_LIST)?;
    Ok(())
}

/// Verify the optional projection export on the same read-only owner component.
pub fn verify_legacy_conversation_list_presentation_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_LIST_PRESENTATION)?;
    declared_registry_function(pack, &CONVERSATION_LIST_PRESENTATION)?;
    Ok(())
}

/// Check the fixed private linked context declaration separately from GET.
pub fn verify_legacy_conversation_linked_context_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_LINKED_CONTEXT)?;
    declared_registry_function(pack, &CONVERSATION_LINKED_CONTEXT)?;
    Ok(())
}

/// Check the fixed saved receipt declaration independently from Conversation GET.
pub fn verify_legacy_conversation_receipt_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_RECEIPT)?;
    declared_registry_function(pack, &CONVERSATION_RECEIPT)?;
    Ok(())
}

/// Check the fixed completion confirmation declaration independently from the
/// read and receipt ports. Invocation also checks the executable ABI.
pub fn verify_legacy_conversation_confirmation_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_CONFIRMATION)?;
    declared_registry_function(pack, &CONVERSATION_CONFIRMATION)?;
    Ok(())
}

/// Check the fixed legacy Conversation append declaration. Invocation also
/// checks the executable ABI before lending data or time to the component.
pub fn verify_legacy_conversation_append_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_APPEND)?;
    declared_registry_function(pack, &CONVERSATION_APPEND)?;
    Ok(())
}

/// Verify the receipt-checked private title proposal declaration.
pub fn verify_legacy_conversation_title_update_declaration(pack: &VerifiedPack) -> Result<()> {
    declared_registry_component(pack, &CONVERSATION_TITLE_UPDATE)?;
    declared_registry_function(pack, &CONVERSATION_TITLE_UPDATE)?;
    Ok(())
}

pub(super) struct LiveObservations {
    read: LegacyProviderRegistryRead,
    count: u8,
    limit: u8,
    clock_pending: bool,
}

impl<T: Send + 'static> NativeSetupStore<T> {
    /// Read each original Registry document only when the fixed planner has
    /// reached that read. The reader never receives a guest path or operation.
    pub async fn invoke_live_legacy_provider_prepare(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        read: LegacyProviderRegistryRead,
    ) -> Result<CoreValue> {
        self.invoke_live_legacy_provider(
            pack,
            profile_id,
            request,
            LegacyProviderOperation::Prepare,
            read,
        )
        .await
    }

    /// Prepare credential-free Provider DATA with two fresh Registry reads.
    /// The caller validates the full original request and retains its digest.
    pub async fn invoke_live_legacy_provider_public_prepare(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        digest: &str,
        read: LegacyProviderRegistryRead,
    ) -> Result<CoreValue> {
        ensure!(
            digest.strip_prefix("sha256:").is_some_and(|raw| {
                raw.len() == 64
                    && raw
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }),
            "legacy Provider original request digest differs"
        );
        let result = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &PREPARE_PUBLIC,
                RegistryInput::ProviderPublic {
                    request,
                    digest,
                    read,
                },
            )
            .await?;
        ensure!(
            result.get_key("request_digest").is_some_and(
                |bound| matches!(bound.inspect(), CoreRef::Str(value) if value == digest)
            ),
            "legacy Provider prepare reply changed the request digest"
        );
        Ok(result)
    }

    /// Revalidate a frozen plan and its final prepare-save record using the
    /// original Registry. This Store cannot commit data or grant authority.
    pub async fn validate_live_legacy_provider_commit(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        plan: &CoreValue,
        read: LegacyProviderRegistryRead,
    ) -> Result<CoreValue> {
        self.invoke_live_legacy_provider(
            pack,
            profile_id,
            request,
            LegacyProviderOperation::Validate(plan),
            read,
        )
        .await
    }

    /// Stage the exact legacy document for a trusted writer that supplies the
    /// fourth observation under the original Registry lock. The guest has no
    /// publication capability. The writer owns the final lease and CAS check.
    pub async fn stage_live_legacy_provider_commit(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        plan: &CoreValue,
        read: LegacyProviderRegistryRead,
    ) -> Result<CoreValue> {
        self.invoke_live_legacy_provider(
            pack,
            profile_id,
            request,
            LegacyProviderOperation::Stage(plan),
            read,
        )
        .await
    }

    async fn invoke_live_legacy_provider(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        operation: LegacyProviderOperation<'_>,
        read: LegacyProviderRegistryRead,
    ) -> Result<CoreValue> {
        let (export, plan) = match operation {
            LegacyProviderOperation::Prepare => (&PREPARE, None),
            LegacyProviderOperation::Validate(plan) => (&VALIDATE_COMMIT, Some(plan)),
            LegacyProviderOperation::Stage(plan) => (&STAGE_COMMIT, Some(plan)),
        };
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            export,
            RegistryInput::Provider {
                request,
                plan,
                read,
            },
        )
        .await
    }

    /// Project the active Profile's saved connections or redacted settings from
    /// the native caller's fixed, physical Provider Registry observation.
    pub async fn read_legacy_provider_snapshot(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        settings_projection: bool,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &PROVIDER_SNAPSHOT,
            RegistryInput::ProviderSnapshot {
                document,
                settings_projection,
            },
        )
        .await
    }

    /// Project health from the original Provider Registry without guest I/O.
    pub async fn read_legacy_provider_health(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &PROVIDER_HEALTH,
            RegistryInput::DocumentOnly(document),
        )
        .await
    }

    /// Apply one Model Access phase to the native caller's physical Registry observation.
    pub async fn project_legacy_provider_model_access(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        request: &str,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &MODEL_ACCESS_PROJECTION,
            RegistryInput::ModelAccessProjection { document, request },
        )
        .await
    }

    /// Check a frozen Model Access request and plan in a Store with only traps
    /// for host imports. The caller retains the exact original bytes.
    pub async fn validate_legacy_provider_model_access_effect(
        &mut self,
        pack: &VerifiedPack,
        request: &str,
        plan: &str,
    ) -> Result<()> {
        let reply = self
            .invoke_legacy_registry(
                pack,
                None,
                &MODEL_ACCESS_EFFECT,
                RegistryInput::ModelAccessEffect { request, plan },
            )
            .await?;
        ensure!(
            matches!(reply.inspect(), CoreRef::Bool(true)),
            "Model Access validation acknowledgement differs"
        );
        Ok(())
    }

    /// Project the saved Model Settings from the original owner's file bytes.
    /// The native caller distinguishes a physically absent file from JSON null.
    pub async fn list_legacy_model_settings(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &MODEL_LIST,
            RegistryInput::DocumentOnly(document),
        )
        .await
    }

    /// Resolve an identifier from the original owner's file without granting
    /// storage, Provider access, or credentials to the guest.
    /// Only the admitted native caller receives the private owner result.
    pub async fn resolve_legacy_model(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        identifier: &str,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &MODEL_RESOLVE,
            RegistryInput::DocumentLookup {
                document,
                identifier,
            },
        )
        .await
    }

    /// Stage a Model Registry save from a trusted narrowed Provider snapshot
    /// and the original Model document while the native caller holds its lock.
    /// A successful no-op neither supplies a replacement nor observes a clock.
    pub async fn stage_live_legacy_model_save(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        request: &CoreValue,
        provider: &CoreValue,
        read: LegacyRegistryRead,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &MODEL_SAVE,
            RegistryInput::ModelSave {
                request,
                provider,
                read,
            },
        )
        .await
    }

    /// Project one original Conversation record without granting storage to the guest.
    pub async fn get_legacy_conversation(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        conversation_id: &str,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &CONVERSATION_GET,
            RegistryInput::DocumentLookup {
                document,
                identifier: conversation_id,
            },
        )
        .await
    }

    /// Project the original ordered Conversation snapshot without granting storage.
    pub async fn list_legacy_conversations(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &CONVERSATION_LIST,
            RegistryInput::DocumentOnly(document),
        )
        .await
    }

    /// Return the owner snapshot and its optional HTTP projection in one call.
    pub async fn present_legacy_conversation_list(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &CONVERSATION_LIST_PRESENTATION,
            RegistryInput::DocumentOnly(document),
        )
        .await
    }

    /// Project a child and its stored parent's context from the same document.
    pub async fn get_legacy_linked_conversation_context(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        conversation_id: &str,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &CONVERSATION_LINKED_CONTEXT,
            RegistryInput::DocumentLookup {
                document,
                identifier: conversation_id,
            },
        )
        .await
    }

    /// Read one original saved receipt without exposing storage or settlement.
    pub async fn get_legacy_saved_receipt(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: Option<&str>,
        turn_id: &str,
    ) -> Result<CoreValue> {
        self.invoke_legacy_registry(
            pack,
            Some(profile_id),
            &CONVERSATION_RECEIPT,
            RegistryInput::DocumentLookup {
                document,
                identifier: turn_id,
            },
        )
        .await
    }

    /// Stage a completion confirmation against the original Conversation owner
    /// document and the durable Turn record read by the host. The native caller
    /// owns any publication of the staged replacement.
    pub async fn stage_legacy_conversation_confirmation(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: &str,
        turn: &str,
    ) -> Result<CoreValue> {
        let reply = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &CONVERSATION_CONFIRMATION,
                RegistryInput::ConversationStage {
                    document,
                    request: turn,
                },
            )
            .await?;
        validate_conversation_stage_reply(&reply, true)?;
        Ok(reply)
    }

    /// Propose a remote Registry save after the caller checked the credential
    /// receipt. This Store only borrows public DATA and a single clock read.
    pub async fn stage_legacy_remote_provider_publication(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        prepared_record: &str,
        credential_handle: &str,
        expected_revision: &str,
        document: Option<&str>,
    ) -> Result<CoreValue> {
        let reply = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &REMOTE_PROVIDER_PUBLICATION,
                RegistryInput::LockedProviderPublication {
                    subject: prepared_record,
                    update: credential_handle,
                    expected_revision,
                    document,
                },
            )
            .await?;
        validate_locked_provider_proposal(&reply, "legacy remote Provider save proposal")?;
        Ok(reply)
    }

    /// Stage one append against the original owner document held by the
    /// native caller. The component can propose bytes for publication.
    pub async fn stage_legacy_conversation_append(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: &str,
        request: &str,
    ) -> Result<CoreValue> {
        let reply = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &CONVERSATION_APPEND,
                RegistryInput::ConversationStage { document, request },
            )
            .await?;
        validate_conversation_stage_reply(&reply, false)?;
        Ok(reply)
    }

    /// Propose a title-only replacement from the owner's exact locked DATA.
    /// The fixed Profile and one wall-clock observation are the only host inputs.
    pub async fn stage_legacy_conversation_title_update(
        &mut self,
        pack: &VerifiedPack,
        profile_id: &str,
        document: &str,
        request: &str,
    ) -> Result<CoreValue> {
        let reply = self
            .invoke_legacy_registry(
                pack,
                Some(profile_id),
                &CONVERSATION_TITLE_UPDATE,
                RegistryInput::ConversationStage { document, request },
            )
            .await?;
        validate_conversation_stage_reply(&reply, false)?;
        Ok(reply)
    }

    async fn invoke_legacy_registry(
        &mut self,
        pack: &VerifiedPack,
        profile_id: Option<&str>,
        export: &RegistryExport,
        input: RegistryInput<'_>,
    ) -> Result<CoreValue> {
        let store = self
            .store
            .as_mut()
            .context("native Setup Store was retired")?;
        let state = store.data_mut();
        ensure_active(state)?;
        state.claim_component()?;

        let artifact = declared_registry_component(pack, export)?;
        let function = declared_registry_function(pack, export)?;
        let abi_matches = match &input {
            RegistryInput::Provider { plan, .. } => {
                request_abi(&function.params[0].1)
                    && (plan.is_none() || function.params[1].1 == WitType::Json)
                    && function
                        .params
                        .last()
                        .is_some_and(|(_, ty)| *ty == WitType::CallbackHandle)
            }
            RegistryInput::DocumentOnly(_) => optional_string(&function.params[0].1),
            RegistryInput::ProviderPublic { .. }
            | RegistryInput::LockedProviderPublication { .. }
            | RegistryInput::ModelSave { .. }
            | RegistryInput::ProviderSnapshot { .. }
            | RegistryInput::ModelAccessProjection { .. }
            | RegistryInput::ModelAccessEffect { .. }
            | RegistryInput::DocumentLookup { .. }
            | RegistryInput::ConversationStage { .. } => true,
        };
        ensure!(
            abi_matches,
            "legacy Registry declared parameter ABI differs"
        );

        let owners = state.owners.clone();
        ensure!(
            profile_id.is_some() == (export.shape != MODEL_ACCESS_EFFECT.shape),
            "legacy Registry invocation Profile differs"
        );
        let profile = profile_id
            .map(|profile_id| profile_input(profile_id, &owners))
            .transpose()?;
        let length = artifact.len();
        // Retain conservative native compilation/instance metadata funding
        // until the actual Store owning the compiled code has been destroyed.
        let compilation_bytes = length * 8 + 1024 * 1024;
        self.component_control = Some(
            state
                .invocation
                .control()
                .reserve(ControlKind::Load, compilation_bytes)?,
        );
        let bytes = read_component(artifact, &owners)?;
        ensure_active(store.data_mut())?;
        let engine = self._engine.engine();
        let component = Component::new(engine, bytes.as_bytes())
            .map_err(anyhow::Error::from)
            .context("compile verified legacy Provider component")?;
        drop(bytes);
        let image = component.image_range();
        ensure!(
            image.end.addr() - image.start.addr() <= usize::try_from(compilation_bytes)?,
            "legacy Provider compiled image exceeds its envelope"
        );
        ensure_active(store.data_mut())?;
        // Validate both the hashed WIT shape and the actual executable's type
        // before instantiating anything or accepting an invocation of the host.
        if export.shape == CONVERSATION_LINKED_CONTEXT.shape {
            let original = declared_registry_function(pack, &CONVERSATION_GET)?;
            verify_registry_export(engine, &component, &original.params, &CONVERSATION_GET)?;
        }
        let linker = registry_linker(engine, &component, &function.params, export, &owners)?;
        let document_parameters;
        let two_parameters;
        let locked_publication_parameters;
        let without_plan;
        let with_plan;
        let (values, read): (&[Val], _) = match input {
            RegistryInput::Provider {
                request,
                plan,
                read,
            } => {
                let request = core_to_val(request, &function.params[0].1, &owners)?;
                let observe = observe_handle(&owners)?;
                let values: &[Val] = if let Some(plan) = plan {
                    with_plan = [
                        request,
                        core_to_val(plan, &function.params[1].1, &owners)?,
                        observe,
                    ];
                    &with_plan
                } else {
                    without_plan = [request, observe];
                    &without_plan
                };
                (values, Some(read))
            }
            RegistryInput::ProviderPublic {
                request,
                digest,
                read,
            } => {
                with_plan = [
                    core_to_val(request, &function.params[0].1, &owners)?,
                    Val::String(BudgetedString::copy_from(digest, owners.component(), 1)?),
                    observe_handle(&owners)?,
                ];
                (&with_plan, Some(read))
            }
            RegistryInput::LockedProviderPublication {
                subject,
                update,
                expected_revision,
                document,
            } => {
                locked_publication_parameters = [
                    raw_document(subject, &owners)?,
                    raw_document(update, &owners)?,
                    raw_document(expected_revision, &owners)?,
                    optional_document(document, &owners)?,
                ];
                (&locked_publication_parameters, None)
            }
            RegistryInput::DocumentOnly(document) => {
                document_parameters = [optional_document(document, &owners)?];
                (&document_parameters, None)
            }
            RegistryInput::ProviderSnapshot {
                document,
                settings_projection,
            } => {
                two_parameters = [
                    optional_document(document, &owners)?,
                    Val::Bool(settings_projection),
                ];
                (&two_parameters, None)
            }
            RegistryInput::ModelAccessProjection { document, request } => {
                two_parameters = [
                    optional_document(document, &owners)?,
                    raw_document(request, &owners)?,
                ];
                (&two_parameters, None)
            }
            RegistryInput::ModelAccessEffect { request, plan } => {
                two_parameters = [
                    raw_document(request, &owners)?,
                    raw_document(plan, &owners)?,
                ];
                (&two_parameters, None)
            }
            RegistryInput::DocumentLookup {
                document,
                identifier,
            } => {
                let id = BudgetedString::copy_from(identifier, owners.component(), 1)?;
                two_parameters = [optional_document(document, &owners)?, Val::String(id)];
                (&two_parameters, None)
            }
            RegistryInput::ConversationStage { document, request } => {
                ensure!(
                    request.len() <= MAX_DOCUMENT_BYTES,
                    "{} input exceeds its limit",
                    export.error_subject,
                );
                two_parameters = [
                    raw_document(document, &owners)?,
                    Val::String(BudgetedString::copy_from(request, owners.component(), 1)?),
                ];
                (&two_parameters, None)
            }
            RegistryInput::ModelSave {
                request,
                provider,
                read,
            } => {
                with_plan = [
                    core_to_val(request, &function.params[0].1, &owners)?,
                    core_to_val(provider, &function.params[1].1, &owners)?,
                    observe_handle(&owners)?,
                ];
                (&with_plan, Some(read))
            }
        };
        store.host_allocation_budget(owners.component().clone());
        let (reply, reads, clock_pending, clock_remaining) =
            call_registry(store, &linker, &component, profile, values, read, export).await?;
        ensure_active(store.data_mut())?;
        let reply = decode_reply(
            reply.as_slice(),
            pack.manifest.permissions.wasm.output_bytes,
            export,
            reads,
            clock_remaining,
            &owners,
        );
        ensure_active(store.data_mut())?;
        let reply = reply?;
        if export.shape == REMOTE_PROVIDER_PUBLICATION.shape
            || export.shape == CONVERSATION_TITLE_UPDATE.shape
            || export.shape == MODEL_ACCESS_PUBLICATION.shape
        {
            ensure!(
                clock_remaining == Some(0),
                "{} omitted its clock",
                export.error_subject
            );
        }
        if returns_owner_result(export) {
            let owner = reply
                .get_key("owner_result")
                .context("missing legacy owner result")?;
            let CoreRef::Obj(fields) = reply.inspect() else {
                bail!("legacy owner result differs");
            };
            let valid_fields = fields.len() == 1
                || (export.shape == CONVERSATION_LINKED_CONTEXT.shape
                    && fields.len() == 2
                    && fields.get("parent_read").is_some_and(owner_json))
                || (export.shape == CONVERSATION_LIST_PRESENTATION.shape
                    && fields.len() == 2
                    && fields.get("presentation").is_some_and(owner_json));
            ensure!(
                valid_fields && owner_json(owner),
                "legacy owner result differs"
            );
        }
        let expected_clock_pending = match export.clock {
            RegistryClock::None | RegistryClock::Required | RegistryClock::WallMilliseconds(_) => {
                false
            }
            RegistryClock::ForReplacement => validate_model_save_reply(&reply)?,
        };
        ensure!(
            reads == export.reads && clock_pending == expected_clock_pending,
            "legacy Registry observations differ from the fixed operation"
        );
        Ok(reply)
    }
}

fn validate_conversation_stage_reply(reply: &CoreValue, allow_no_op: bool) -> Result<()> {
    let CoreRef::Obj(fields) = reply.inspect() else {
        bail!("legacy Conversation stage must return an object");
    };
    ensure!(fields.len() == 2, "legacy Conversation stage fields differ");
    let owner = fields
        .get("owner_result")
        .context("missing legacy Conversation stage owner result")?;
    ensure!(
        matches!(owner.inspect(), CoreRef::Str(value) if value.starts_with('{') && value.ends_with('}')),
        "legacy Conversation stage owner result must enclose an object"
    );
    let document = fields
        .get("next_document")
        .context("missing legacy Conversation stage next document")?;
    match document.inspect() {
        CoreRef::Null if allow_no_op => Ok(()),
        CoreRef::Str(value) if value.starts_with('{') && value.ends_with('}') => Ok(()),
        _ => bail!("legacy Conversation stage next document differs"),
    }
}

fn validate_model_save_reply(reply: &CoreValue) -> Result<bool> {
    let CoreRef::Obj(fields) = reply.inspect() else {
        bail!("legacy Model Registry stage must return an object");
    };
    ensure!(
        fields.len() == 3,
        "legacy Model Registry stage fields differ"
    );
    let result = reply
        .get_key("result")
        .context("missing Model Settings result")?;
    ensure!(
        matches!(result.inspect(), CoreRef::Obj(_)),
        "legacy Model Settings result must be an object"
    );
    let owner = reply
        .get_key("owner_result")
        .context("missing Model owner result")?;
    // The owner reply remains opaque to the Core DATA codec.
    ensure!(
        matches!(owner.inspect(), CoreRef::Str(value) if value.starts_with('{') && value.ends_with('}')),
        "legacy Model owner result must enclose an object"
    );
    let document = reply
        .get_key("document")
        .context("missing Model Registry stage document")?;
    match document.inspect() {
        CoreRef::Null => Ok(true),
        CoreRef::Str(value) if value.ends_with('\n') => Ok(false),
        _ => bail!("legacy Model Registry stage document differs"),
    }
}

fn declared_registry_component<'a>(
    pack: &'a VerifiedPack,
    export: &RegistryExport,
) -> Result<&'a StagedArtifact> {
    ensure!(
        pack.manifest.id.as_str() == export.pack,
        "legacy Registry Pack identity differs"
    );
    let RuntimeSpec::Wasm {
        component,
        core_modules,
        ..
    } = &pack.manifest.runtime
    else {
        bail!("legacy Registry Pack must use Wasm");
    };
    ensure!(
        core_modules.is_empty(),
        "legacy Registry Pack declares external core modules"
    );
    let artifact = pack
        .files
        .get(component)
        .context("verified legacy Registry component missing")?;
    ensure!(
        !artifact.is_empty() && artifact.len() <= MAX_COMPONENT_BYTES,
        "legacy Registry component size exceeds its envelope"
    );
    Ok(artifact)
}

fn declared_registry_function<'a>(
    pack: &'a VerifiedPack,
    export: &RegistryExport,
) -> Result<&'a WitFunction> {
    let shape = ShapeRef::parse(export.shape)?;
    ensure!(
        pack.manifest.ports.provides.iter().any(|port| {
            port.shape == shape.name && port.version == shape.version && !port.optional
        }),
        "legacy Registry Pack does not provide the fixed port"
    );
    let mut shapes = pack
        .shapes
        .iter()
        .filter(|definition| definition.reference == shape);
    let definition = shapes.next().context("legacy Registry shape missing")?;
    ensure!(
        shapes.next().is_none()
            && definition.kind == ShapeKind::Port
            && definition.functions.len() == 1
            && definition.streams.is_empty()
            && definition.callbacks.is_empty(),
        "legacy Registry shape differs"
    );
    let function = definition
        .functions
        .iter()
        .find_map(|(operation, function)| {
            (operation.as_str() == export.function).then_some(function)
        })
        .context("legacy Registry operation missing")?;
    ensure!(
        function
            .params
            .iter()
            .map(|(name, _)| name.as_str())
            .eq(export.parameters.iter().copied())
            && valid_declared_result(function.result.as_ref()),
        "legacy Registry declared function ABI differs"
    );
    if export.shape == MODEL_SAVE.shape {
        ensure!(
            function.params[0].1 == WitType::Json
                && function.params[1].1 == WitType::Json
                && function.params[2].1 == WitType::CallbackHandle,
            "legacy Model Registry save parameter ABI differs"
        );
    }
    if export.shape == PREPARE_PUBLIC.shape {
        ensure!(
            definition.cardinality == Cardinality::One
                && public_request_abi(&function.params[0].1)
                && function.params[1].1 == WitType::String
                && function.params[2].1 == WitType::CallbackHandle,
            "legacy public Provider prepare parameter ABI differs"
        );
    }
    if export.shape == REMOTE_PROVIDER_PUBLICATION.shape {
        ensure!(
            definition.cardinality == Cardinality::One
                && function.params[0].1 == WitType::Json
                && function.params[1].1 == WitType::String
                && function.params[2].1 == WitType::Json
                && optional_string(&function.params[3].1),
            "legacy remote Provider publication parameter ABI differs"
        );
    }
    if export.shape == MODEL_ACCESS_PUBLICATION.shape {
        ensure!(
            definition.cardinality == Cardinality::One
                && function.params[0].1 == WitType::String
                && function.params[1].1 == WitType::Json
                && function.params[2].1 == WitType::Json
                && optional_string(&function.params[3].1),
            "legacy Model Access publication parameter ABI differs"
        );
    }
    let document_list = [
        CONVERSATION_LIST.shape,
        CONVERSATION_LIST_PRESENTATION.shape,
    ]
    .contains(&export.shape);
    if returns_owner_result(export) && !document_list {
        let expected_second = match export.shape {
            shape if shape == PROVIDER_SNAPSHOT.shape => WitType::Bool,
            shape if shape == MODEL_ACCESS_PROJECTION.shape => WitType::Json,
            _ => WitType::String,
        };
        ensure!(
            optional_string(&function.params[0].1) && function.params[1].1 == expected_second,
            "legacy owner lookup parameter ABI differs"
        );
    }
    if export.shape == MODEL_ACCESS_PROJECTION.shape {
        ensure!(
            definition.cardinality == Cardinality::One,
            "legacy Model Access projection requires a single provider"
        );
    }
    if export.shape == MODEL_ACCESS_EFFECT.shape {
        ensure!(
            definition.cardinality == Cardinality::One
                && function.params.iter().all(|(_, ty)| *ty == WitType::Json),
            "legacy Model Access validation parameter ABI differs"
        );
    }
    if export.shape == PROVIDER_HEALTH.shape || document_list {
        ensure!(
            definition.cardinality == Cardinality::One && optional_string(&function.params[0].1),
            "{} parameter ABI or cardinality differs",
            export.error_subject,
        );
    }
    if [
        CONVERSATION_CONFIRMATION.shape,
        CONVERSATION_APPEND.shape,
        CONVERSATION_TITLE_UPDATE.shape,
    ]
    .contains(&export.shape)
    {
        ensure!(
            function.params.iter().all(|(_, ty)| *ty == WitType::String),
            "legacy Conversation stage parameter ABI differs"
        );
    }
    if [CONVERSATION_APPEND.shape, CONVERSATION_TITLE_UPDATE.shape].contains(&export.shape) {
        ensure!(
            definition.cardinality == Cardinality::One,
            "{} requires a single provider",
            export.error_subject,
        );
    }
    Ok(function)
}

fn returns_owner_result(export: &RegistryExport) -> bool {
    [
        CONVERSATION_GET.shape,
        CONVERSATION_LIST.shape,
        CONVERSATION_LIST_PRESENTATION.shape,
        CONVERSATION_LINKED_CONTEXT.shape,
        CONVERSATION_RECEIPT.shape,
        MODEL_RESOLVE.shape,
        PROVIDER_SNAPSHOT.shape,
        MODEL_ACCESS_PROJECTION.shape,
    ]
    .contains(&export.shape)
}

fn owner_json(value: CoreValue) -> bool {
    matches!(value.inspect(), CoreRef::Str(value) if value.starts_with('{') && value.ends_with('}'))
}

fn validate_locked_provider_proposal(reply: &CoreValue, subject: &str) -> Result<()> {
    let CoreRef::Obj(fields) = reply.inspect() else {
        bail!("{subject} is not an object");
    };
    ensure!(
        fields.len() == 2
            && fields.get("owner_result").is_some_and(owner_json)
            && fields.get("document").is_some_and(|document| {
                matches!(document.inspect(), CoreRef::Str(text)
                    if text.starts_with('{') && text.ends_with("}\n"))
            }),
        "{subject} differs"
    );
    Ok(())
}

fn optional_document(document: Option<&str>, owners: &crate::AllocationOwners) -> Result<Val> {
    let Some(document) = document else {
        return Ok(Val::Option(None));
    };
    Ok(Val::Option(Some(BudgetedBox::new(
        raw_document(document, owners)?,
        owners.component(),
        0,
    )?)))
}

fn raw_document(document: &str, owners: &crate::AllocationOwners) -> Result<Val> {
    ensure!(
        document.len() <= MAX_DOCUMENT_BYTES,
        "legacy owner document exceeds its limit"
    );
    Ok(Val::String(BudgetedString::copy_from(
        document,
        owners.component(),
        1,
    )?))
}

fn observe_handle(owners: &crate::AllocationOwners) -> Result<Val> {
    let owner = owners.component();
    let field = (
        BudgetedString::copy_from("id", owner, 1)?,
        Val::U64(OBSERVE_ID),
    );
    Ok(Val::Record(BudgetedVec::from_iter(
        [field].into_iter(),
        owner,
        0,
    )?))
}

fn profile_input(profile_id: &str, owners: &crate::AllocationOwners) -> Result<CoreBuffer> {
    let mut bytes = profile_id.bytes();
    ensure!(
        profile_id.len() <= 128
            && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "legacy Provider Profile identity is invalid"
    );
    Ok(CoreBuffer::copy_from(
        profile_id.as_bytes(),
        owners.graph(),
    )?)
}

pub(super) fn read_component(
    artifact: &tobkiri_manifest::source::StagedArtifact,
    owners: &crate::AllocationOwners,
) -> Result<CoreBuffer> {
    let length = usize::try_from(artifact.len())?;
    Ok(artifact.inspect(|input| {
        let mut failure = None;
        let bytes = CoreBuffer::write_exact(length, owners.graph(), |out| {
            if let Err(error) = input.read_exact(out) {
                failure = Some(error);
                return Err(AllocationError::Invalid);
            }
            Ok(())
        });
        if let Some(error) = failure {
            return Err(error.into());
        }
        bytes.map_err(|error| tobkiri_manifest::ManifestError::Invalid(error.to_string()))
    })?)
}

fn verify_registry_export(
    engine: &Engine,
    component: &Component,
    parameters: &[(String, WitType)],
    export: &RegistryExport,
) -> Result<()> {
    let ty = component.component_type();
    let interface = instance_type(ty.get_export(engine, export.interface).map(|item| item.ty))?;
    let function = function_type(
        interface
            .get_export(engine, export.function)
            .map(|item| item.ty),
    )?;
    ensure!(
        function.params().len() == parameters.len() && valid_result(&function),
        "legacy Provider prepare ABI differs"
    );
    for ((name, actual), (declared_name, declared_type)) in function.params().zip(parameters) {
        ensure!(
            name == declared_name && valid_parameter(&actual, declared_type),
            "legacy Provider prepare parameter ABI differs"
        );
    }
    Ok(())
}

fn registry_linker<T: Send + 'static>(
    engine: &Engine,
    component: &Component,
    parameters: &[(String, WitType)],
    export: &RegistryExport,
    owners: &crate::AllocationOwners,
) -> Result<Linker<NativeState<T>>> {
    if export.shape == MODEL_ACCESS_EFFECT.shape {
        verify_registry_export(engine, component, parameters, export)?;
        let mut linker = Linker::new(engine);
        linker.define_unknown_imports_as_traps(component)?;
        return Ok(linker);
    }
    let ty = component.component_type();
    let flow = instance_type(ty.get_import(engine, FLOW).map(|item| item.ty))?;
    let profile = function_type(flow.get_export(engine, PROFILE).map(|item| item.ty))?;
    ensure!(
        profile.params().len() == 0 && valid_result(&profile),
        "legacy Provider current-profile ABI differs"
    );
    verify_registry_export(engine, component, parameters, export)?;
    if export.reads != 0 {
        let callback = function_type(flow.get_export(engine, CALLBACK).map(|item| item.ty))?;
        let mut arguments = callback.params();
        ensure!(
            arguments
                .next()
                .is_some_and(|(name, ty)| name == "c" && is_callback_handle(&ty))
                && arguments.next() == Some(("args", Type::String))
                && arguments.next().is_none()
                && valid_result(&callback),
            "legacy Provider observation callback ABI differs"
        );
    }
    let mut linker = Linker::new(engine);
    linker.define_unknown_imports_as_traps(component)?;
    // Each replaced instance starts with a fresh definition map. All other
    // imports keep their trap bindings, including the clock for other roles.
    linker.allow_shadowing(true);
    let mut replacement = linker.instance(FLOW)?;
    for (name, import) in flow.exports(engine) {
        match import.ty {
            ComponentItem::ComponentFunc(_) if name == PROFILE => {
                replacement.func_new_owned(
                    name,
                    owners.component(),
                    |mut cx, _, args, output| {
                        let state = cx.data_mut();
                        ensure_active(state).map_err(wasmtime::Error::from_anyhow)?;
                        let ([], [result]) = (args, output) else {
                            return Err(wasmtime::Error::msg(
                                "legacy Provider current-profile argument mismatch",
                            ));
                        };
                        let profile = state.registry_profile.take().ok_or_else(|| {
                            wasmtime::Error::msg(
                                "legacy Provider current-profile is outside its admitted call",
                            )
                        })?;
                        let owner = state.owners.component();
                        let text = profile.as_str().map_err(|_| {
                            wasmtime::Error::msg("legacy Provider Profile is not UTF-8")
                        })?;
                        let value = Val::String(BudgetedString::copy_from(text, owner, 1)?);
                        *result = Val::Result(Ok(Some(BudgetedBox::new(value, owner, 0)?)));
                        ensure_active(state).map_err(wasmtime::Error::from_anyhow)
                    },
                )?;
            }
            ComponentItem::ComponentFunc(_) if name == CALLBACK && export.reads != 0 => {
                replacement.func_new_owned(
                    name,
                    owners.component(),
                    |mut cx, _, args, output| {
                        observe_registry(cx.data_mut(), args, output)
                            .map_err(wasmtime::Error::from_anyhow)
                    },
                )?;
            }
            ComponentItem::ComponentFunc(_) => {
                replacement.func_new_owned(name, owners.component(), |_, _, _, _| {
                    Err(wasmtime::Error::msg(
                        "legacy Provider flow capability is unavailable",
                    ))
                })?;
            }
            ComponentItem::Type(_) => {}
            _ => bail!("legacy Provider flow import contains an unsupported item"),
        }
    }
    if matches!(export.clock, RegistryClock::WallMilliseconds(_)) {
        let clock = instance_type(ty.get_import(engine, CLOCK).map(|item| item.ty))?;
        link_append_clock(&mut linker, engine, clock, owners)?;
    }
    Ok(linker)
}

fn link_append_clock<T: Send + 'static>(
    linker: &mut Linker<NativeState<T>>,
    engine: &Engine,
    clock: ComponentInstance,
    owners: &crate::AllocationOwners,
) -> Result<()> {
    let now = function_type(clock.get_export(engine, NOW_MS).map(|item| item.ty))?;
    ensure!(
        now.params().len() == 0 && now.results().eq([Type::U64]),
        "legacy Conversation append clock ABI differs"
    );
    let mut replacement = linker.instance(CLOCK)?;
    for (name, import) in clock.exports(engine) {
        match import.ty {
            ComponentItem::ComponentFunc(_) if name == NOW_MS => {
                replacement.func_new_owned(
                    name,
                    owners.component(),
                    |mut cx, _, args, output| {
                        append_now_ms(cx.data_mut(), args, output)
                            .map_err(wasmtime::Error::from_anyhow)
                    },
                )?;
            }
            ComponentItem::ComponentFunc(_) => {
                replacement.func_new_owned(name, owners.component(), |_, _, _, _| {
                    Err(wasmtime::Error::msg(
                        "legacy Conversation append clock capability is unavailable",
                    ))
                })?;
            }
            ComponentItem::Type(_) => {}
            _ => bail!("legacy Conversation append clock import contains an unsupported item"),
        }
    }
    Ok(())
}

fn append_now_ms<T: 'static>(
    state: &mut NativeState<T>,
    args: &[Val],
    output: &mut [Val],
) -> Result<()> {
    ensure_active(state)?;
    let ([], [result]) = (args, output) else {
        bail!("legacy Conversation append clock signature differs");
    };
    ensure!(
        state.registry_profile.is_none(),
        "legacy Conversation append clock requires the admitted Profile"
    );
    let remaining = state
        .registry_clock_remaining
        .as_mut()
        .context("legacy Conversation append clock is outside its admitted call")?;
    *remaining = remaining
        .checked_sub(1)
        .context("legacy Conversation append clock allowance exhausted")?;
    state.owners.graph().reserve(AllocationRequest {
        kind: AllocationKind::Temporary,
        bytes: 0,
        elements: 0,
        depth: 0,
        work: 1,
    })?;
    *result = Val::U64(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?);
    ensure_active(state)
}

fn observe_registry<T>(state: &mut NativeState<T>, args: &[Val], output: &mut [Val]) -> Result<()> {
    ensure_active(state)?;
    let ([Val::Record(handle), Val::String(arguments)], [result]) = (args, output) else {
        bail!("legacy Provider observation arguments differ");
    };
    ensure!(
        matches!(handle.as_slice(), [(name, Val::U64(OBSERVE_ID))] if name.as_str() == "id")
            && state.registry_profile.is_none(),
        "legacy Provider observation is outside its admitted call"
    );
    let mut observations = state
        .provider_prepare_reads
        .take()
        .context("legacy Provider observations are unavailable")?;
    if arguments.as_str() == "\"clock\"" {
        ensure!(
            observations.clock_pending && observations.count == observations.limit,
            "legacy Provider clock is outside its admitted mutation staging"
        );
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let owner = state.owners.component();
        let value = Val::String(BudgetedString::copy_from(&seconds.to_string(), owner, 1)?);
        *result = Val::Result(Ok(Some(BudgetedBox::new(value, owner, 0)?)));
        ensure_active(state)?;
        observations.clock_pending = false;
        state.provider_prepare_reads = Some(observations);
        return Ok(());
    }
    ensure!(
        arguments.as_str() == "null" && observations.count < observations.limit,
        "legacy Provider observations are exhausted"
    );
    let document = (observations.read)(state.owners.graph())
        .map_err(|_| anyhow::anyhow!("legacy Provider Registry read failed"))?;
    ensure_active(state)?;
    let owner = state.owners.component();
    let value = match document {
        Some(document) => {
            ensure!(
                document.len() <= MAX_DOCUMENT_BYTES,
                "legacy Provider observation exceeds its limit"
            );
            // JSON quoting keeps an absent file distinct from a present raw
            // document containing null, and preserves raw order and syntax.
            let mut encoded = CoreBuffer::builder(state.owners.graph(), document.len() * 6 + 2);
            let text = document.as_str()?;
            encoded.write_chunk(document.len() * 6 + 2, |output| {
                let mut writer = io::Cursor::new(output);
                serde_json::to_writer(&mut writer, text).map_err(|_| AllocationError::Invalid)?;
                usize::try_from(writer.position()).map_err(|_| AllocationError::Overflow)
            })?;
            let encoded = encoded.finish()?;
            BudgetedString::copy_from(encoded.as_str()?, owner, 1)?
        }
        None => BudgetedString::copy_from("null", owner, 1)?,
    };
    *result = Val::Result(Ok(Some(BudgetedBox::new(Val::String(value), owner, 0)?)));
    ensure_active(state)?;
    observations.count += 1;
    state.provider_prepare_reads = Some(observations);
    Ok(())
}

fn instance_type(item: Option<ComponentItem>) -> Result<ComponentInstance> {
    match item {
        Some(ComponentItem::ComponentInstance(instance)) => Ok(instance),
        _ => bail!("legacy Provider instance ABI differs"),
    }
}

fn function_type(item: Option<ComponentItem>) -> Result<ComponentFunc> {
    match item {
        Some(ComponentItem::ComponentFunc(function)) if !function.async_() => Ok(function),
        _ => bail!("legacy Provider function ABI differs"),
    }
}

fn valid_result(function: &ComponentFunc) -> bool {
    let mut results = function.results();
    if results.len() != 1 {
        return false;
    }
    let Some(Type::Result(result)) = results.next() else {
        return false;
    };
    let Some(Type::Record(error)) = result.err() else {
        return false;
    };
    let mut fields = error.fields();
    let (Some(code), Some(message)) = (fields.next(), fields.next()) else {
        return false;
    };
    result.ok() == Some(Type::String)
        && code.name == "code"
        && matches!(code.ty, Type::Enum(cases) if cases.names().eq(ERROR_CODES))
        && message.name == "message"
        && message.ty == Type::String
        && fields.next().is_none()
}

fn optional_string(ty: &WitType) -> bool {
    matches!(ty, WitType::Option(inner) if **inner == WitType::String)
}

fn valid_declared_result(result: Option<&WitType>) -> bool {
    let Some(WitType::Result {
        ok: Some(ok),
        err: Some(error),
    }) = result
    else {
        return false;
    };
    let WitType::Record(fields) = error.as_ref() else {
        return false;
    };
    let [code, message] = fields.as_slice() else {
        return false;
    };
    **ok == WitType::Json
        && code.name == "code"
        && matches!(&code.ty, WitType::Enum(cases) if cases.iter().map(String::as_str).eq(ERROR_CODES))
        && message.name == "message"
        && message.ty == WitType::String
}

fn request_abi(ty: &WitType) -> bool {
    let WitType::Record(fields) = ty else {
        return false;
    };
    let [name, tail @ ..] = fields.as_slice() else {
        return false;
    };
    name.name == "connection-name" && name.ty == WitType::String && connection_endpoint_abi(tail)
}

fn public_request_abi(ty: &WitType) -> bool {
    let WitType::Record(fields) = ty else {
        return false;
    };
    let [name, protocol, tail @ ..] = fields.as_slice() else {
        return false;
    };
    name.name == "connection-name"
        && name.ty == WitType::String
        && protocol.name == "protocol"
        && matches!(&protocol.ty, WitType::Enum(cases)
            if cases.iter().map(String::as_str).eq(REMOTE_PROTOCOLS))
        && connection_endpoint_abi(tail)
}

fn connection_endpoint_abi(fields: &[tobkiri_manifest::WitField]) -> bool {
    let [endpoint, catalog, display, capabilities] = fields else {
        return false;
    };
    endpoint.name == "endpoint"
        && endpoint.ty == WitType::String
        && catalog.name == "catalog-provider-id"
        && optional_string(&catalog.ty)
        && display.name == "display-name"
        && optional_string(&display.ty)
        && capabilities.name == "capabilities"
        && matches!(&capabilities.ty, WitType::Option(list) if matches!(list.as_ref(), WitType::List(inner) if **inner == WitType::String))
}

fn valid_parameter(actual: &Type, declared: &WitType) -> bool {
    match (actual, declared) {
        (Type::String, WitType::String | WitType::Json) | (Type::Bool, WitType::Bool) => true,
        (Type::Option(actual), WitType::Option(declared)) => {
            valid_parameter(&actual.ty(), declared)
        }
        (Type::List(actual), WitType::List(declared)) => valid_parameter(&actual.ty(), declared),
        (Type::Enum(actual), WitType::Enum(declared)) => {
            actual.names().eq(declared.iter().map(String::as_str))
        }
        (actual, WitType::CallbackHandle) => is_callback_handle(actual),
        (Type::Record(actual), WitType::Record(declared)) => {
            let fields = actual.fields();
            fields.len() == declared.len()
                && fields
                    .zip(declared)
                    .all(|(a, d)| a.name == d.name && valid_parameter(&a.ty, &d.ty))
        }
        _ => false,
    }
}

fn is_callback_handle(ty: &Type) -> bool {
    matches!(ty, Type::Record(record) if record.fields().map(|f| (f.name, f.ty)).eq([("id", Type::U64)]))
}

async fn call_registry<T: Send + 'static>(
    store: &mut Store<NativeState<T>>,
    linker: &Linker<NativeState<T>>,
    component: &Component,
    profile: Option<CoreBuffer>,
    parameters: &[Val],
    read: Option<LegacyProviderRegistryRead>,
    export: &RegistryExport,
) -> Result<(BudgetedVec<Val>, u8, bool, Option<u8>)> {
    let instance = linker
        .instantiate_async(&mut *store, component)
        .await
        .map_err(anyhow::Error::from)
        .context("instantiate verified legacy Provider component")?;
    let interface = instance
        .get_export_index(&mut *store, None, export.interface)
        .context("legacy Provider configuration instance export missing")?;
    let function = instance
        .get_export_index(&mut *store, Some(&interface), export.function)
        .and_then(|index| instance.get_func(&mut *store, index))
        .context("legacy Provider configuration function export missing")?;
    ensure_active(store.data_mut())?;
    store.data_mut().registry_profile = profile;
    let expects_clock = matches!(
        export.clock,
        RegistryClock::Required | RegistryClock::ForReplacement
    );
    store.data_mut().registry_clock_remaining = match export.clock {
        RegistryClock::WallMilliseconds(limit) => Some(limit),
        _ => None,
    };
    store.data_mut().provider_prepare_reads = read.map(|read| LiveObservations {
        read,
        count: 0,
        limit: export.reads,
        clock_pending: expects_clock,
    });
    let result = function.call_async_owned(&mut *store, parameters).await;
    let clock_remaining = store.data_mut().registry_clock_remaining.take();
    let read_profile = store.data_mut().registry_profile.take().is_none();
    let (reads, clock_pending) = store
        .data_mut()
        .provider_prepare_reads
        .take()
        .map_or((0, expects_clock), |read| (read.count, read.clock_pending));
    let result = result
        .map_err(anyhow::Error::from)
        .context("execute verified legacy Provider prepare")?;
    ensure!(
        read_profile,
        "legacy Provider prepare omitted current-profile"
    );
    Ok((result, reads, clock_pending, clock_remaining))
}

fn decode_reply(
    values: &[Val],
    max_bytes: u64,
    export: &RegistryExport,
    reads: u8,
    clock_remaining: Option<u8>,
    owners: &crate::AllocationOwners,
) -> Result<CoreValue> {
    match values {
        [Val::Result(Ok(Some(value)))] => {
            let Val::String(text) = value.as_ref() else {
                bail!("legacy Provider prepare reply type differs")
            };
            ensure!(
                text.as_str().len() as u64 <= max_bytes,
                "legacy Provider prepare reply is too large"
            );
            Ok(CoreValue::parse_guest(
                text.as_str().as_bytes(),
                owners.graph(),
            )?)
        }
        [Val::Result(Err(Some(value)))] => {
            let Val::Record(fields) = value.as_ref() else {
                bail!("legacy Provider prepare error type differs")
            };
            let [(_, Val::Enum(code)), (_, Val::String(message))] = fields.as_slice() else {
                bail!("legacy Provider prepare error fields differ")
            };
            ensure!(
                code.as_str().len().saturating_add(message.as_str().len()) as u64 <= max_bytes,
                "legacy Provider prepare error is too large"
            );
            let code = ERROR_CODES
                .into_iter()
                .find(|candidate| *candidate == code.as_str())
                .context("legacy Provider prepare error code differs")?;
            let remote_provider_publication_code =
                remote_provider_publication_rejection(export, code, message.as_str());
            let (model_access_publication_code, model_access_publication_preclock) =
                model_access_publication_rejection(export, code, message.as_str(), clock_remaining);
            let conversation_title_update_code =
                conversation_title_update_rejection(export, code, message.as_str());
            let conversation_title_update_preclock = clock_remaining == Some(1)
                && matches!(
                    conversation_title_update_code,
                    Some("conversation-title-requires-legacy-owner" | "conversation-title-limit")
                );
            let remote_provider_publication_preclock = clock_remaining == Some(1)
                && matches!(
                    remote_provider_publication_code,
                    Some(
                        "provider-remote-publication-requires-owner"
                            | "provider-remote-publication-limit"
                    )
                );
            Err(LegacyRegistryError {
                code,
                subject: export.error_subject,
                public_prepare_code: public_prepare_rejection(
                    export,
                    reads,
                    code,
                    message.as_str(),
                ),
                model_access_effect_code: model_access_effect_rejection(
                    export,
                    code,
                    message.as_str(),
                ),
                conversation_title_update_code,
                conversation_title_update_preclock,
                remote_provider_publication_code,
                remote_provider_publication_preclock,
                model_access_publication_code,
                model_access_publication_preclock,
            }
            .into())
        }
        _ => bail!("legacy Provider prepare reply differs"),
    }
}

fn public_prepare_rejection(
    export: &RegistryExport,
    reads: u8,
    code: &str,
    reason: &str,
) -> Option<&'static str> {
    if export.shape != PREPARE_PUBLIC.shape || reads > export.reads {
        return None;
    }
    [
        ("conflict", 2, "provider-prepare-revision-stale"),
        ("invalid", 2, "provider-prepare-route-changed"),
        ("denied", 1, "provider-prepare-profile-invalid"),
        ("invalid", 1, "provider-prepare-store-version-invalid"),
        ("invalid", 1, "provider-prepare-store-invalid"),
        ("invalid", 1, "provider-prepare-record-invalid"),
        ("invalid", 1, "provider-prepare-model-access-invalid"),
    ]
    .into_iter()
    .find_map(|(kind, minimum_reads, detail)| {
        (code == kind && reads >= minimum_reads && reason == detail).then_some(detail)
    })
}

fn model_access_effect_rejection(
    export: &RegistryExport,
    code: &str,
    message: &str,
) -> Option<&'static str> {
    if export.shape != MODEL_ACCESS_EFFECT.shape {
        return None;
    }
    [
        ("invalid", "model-access-effect-invalid"),
        ("invalid", "model-access-effect-canonical"),
        ("limit-exceeded", "model-access-effect-input-limit"),
    ]
    .into_iter()
    .find_map(|(kind, detail)| (code == kind && message == detail).then_some(detail))
}

fn conversation_title_update_rejection(
    export: &RegistryExport,
    code: &str,
    message: &str,
) -> Option<&'static str> {
    if export.shape != CONVERSATION_TITLE_UPDATE.shape {
        return None;
    }
    [
        ("invalid", "conversation-title-request-invalid"),
        ("invalid", "conversation-title-identifier-invalid"),
        ("not-found", "conversation-title-target-missing"),
        ("not-found", "conversation-title-parent-missing"),
        ("conflict", "conversation-title-revision-stale"),
        ("invalid", "conversation-title-context-link-invalid"),
        ("invalid", "conversation-title-context-identity-invalid"),
        ("invalid", "conversation-title-context-parent-differs"),
        ("invalid", "conversation-title-self-parent"),
        ("invalid", "conversation-title-document-invalid"),
        ("unavailable", "conversation-title-requires-legacy-owner"),
        ("limit-exceeded", "conversation-title-limit"),
        ("unavailable", "conversation-title-resource"),
    ]
    .into_iter()
    .find_map(|(kind, detail)| (code == kind && message == detail).then_some(detail))
}

fn remote_provider_publication_rejection(
    export: &RegistryExport,
    code: &str,
    message: &str,
) -> Option<&'static str> {
    if export.shape != REMOTE_PROVIDER_PUBLICATION.shape {
        return None;
    }
    [
        ("invalid", "provider-remote-publication-source-value-error"),
        ("conflict", "provider-remote-publication-source-conflict"),
        ("internal", "provider-remote-publication-source-failure"),
        ("unavailable", "provider-remote-publication-requires-owner"),
        ("limit-exceeded", "provider-remote-publication-limit"),
        ("unavailable", "provider-remote-publication-resource"),
        ("unavailable", "provider-remote-publication-clock"),
    ]
    .into_iter()
    .find_map(|(kind, detail)| (code == kind && message == detail).then_some(detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tobkiri_canon::AllocationRequest;

    struct FixtureBudget;

    impl AllocationBudget for FixtureBudget {
        fn reserve(&self, _: AllocationRequest) -> Result<(), AllocationError> {
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn public_prepare_rejection_preserves_only_closed_live_source_codes() {
        let route = "provider-prepare-route-changed";
        assert_eq!(
            public_prepare_rejection(&PREPARE_PUBLIC, 2, "invalid", route),
            Some(route)
        );
        assert_eq!(
            public_prepare_rejection(&PREPARE_PUBLIC, 1, "invalid", route),
            None
        );
        assert_eq!(
            public_prepare_rejection(&PREPARE_PUBLIC, 2, "denied", route),
            None
        );
        assert_eq!(
            public_prepare_rejection(&PREPARE, 2, "invalid", route),
            None
        );
        assert_eq!(
            public_prepare_rejection(&PREPARE_PUBLIC, 2, "invalid", "private document contents"),
            None
        );
        assert_eq!(
            public_prepare_rejection(
                &PREPARE_PUBLIC,
                0,
                "denied",
                "provider-prepare-profile-invalid"
            ),
            None
        );
        assert_eq!(
            public_prepare_rejection(
                &PREPARE_PUBLIC,
                1,
                "denied",
                "provider-prepare-profile-invalid"
            ),
            Some("provider-prepare-profile-invalid")
        );
    }

    #[test]
    fn public_provider_request_rejects_key_fields_and_a_local_protocol() {
        use tobkiri_manifest::WitField;
        let field = |name: &str, ty| WitField {
            name: name.into(),
            ty,
        };
        let cases = REMOTE_PROTOCOLS.map(String::from).to_vec();
        let fields = vec![
            field("connection-name", WitType::String),
            field("protocol", WitType::Enum(cases.clone())),
            field("endpoint", WitType::String),
            field(
                "catalog-provider-id",
                WitType::Option(Box::new(WitType::String)),
            ),
            field("display-name", WitType::Option(Box::new(WitType::String))),
            field(
                "capabilities",
                WitType::Option(Box::new(WitType::List(Box::new(WitType::String)))),
            ),
        ];
        assert!(public_request_abi(&WitType::Record(fields.clone())));
        assert!(!request_abi(&WitType::Record(fields.clone())));

        let mut with_key = fields.clone();
        with_key.push(field("key-value", WitType::String));
        assert!(!public_request_abi(&WitType::Record(with_key)));

        let mut with_local_protocol = fields;
        let mut mixed_cases = cases;
        mixed_cases.push("local-openai-compatible".into());
        with_local_protocol[1].ty = WitType::Enum(mixed_cases);
        assert!(!public_request_abi(&WitType::Record(with_local_protocol)));
    }

    #[test]
    fn confirmation_requires_the_closed_reply_and_preserves_opaque_json() -> Result<()> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(FixtureBudget);
        let owner = r#"{"revision": 12345678901234567890, "detail": -0.0}"#;
        let document = r#"{"z": "会話", "a": []}"#;
        let encoded = serde_json::to_vec(&serde_json::json!({
            "owner_result": owner,
            "next_document": document,
        }))?;
        let staged = CoreValue::parse_guest(&encoded, &budget)?;
        validate_conversation_stage_reply(&staged, true)?;
        let result = staged.get_key("owner_result").unwrap();
        assert!(matches!(result.inspect(), CoreRef::Str(value) if value == owner));
        let next = staged.get_key("next_document").unwrap();
        assert!(matches!(next.inspect(), CoreRef::Str(value) if value == document));

        let no_op =
            CoreValue::parse_guest(br#"{"owner_result":"{}","next_document":null}"#, &budget)?;
        validate_conversation_stage_reply(&no_op, true)?;

        for invalid in [
            &br#"{"owner_result":"{}"}"#[..],
            br#"{"owner_result":{},"next_document":null}"#,
            br#"{"owner_result":"{}","next_document":{}}"#,
            br#"{"owner_result":"{}","next_document":"null"}"#,
            br#"{"owner_result":"{}","next_document":null,"extra":null}"#,
        ] {
            let invalid = CoreValue::parse_guest(invalid, &budget)?;
            assert!(validate_conversation_stage_reply(&invalid, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn append_requires_a_replacement_and_preserves_owner_bytes() -> Result<()> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(FixtureBudget);
        let owner = r#"{"receipt":{"value":-0.0}}"#;
        let document = r#"{"messages": [{"text": "会話", "value": 12345678901234567890}]}"#;
        let encoded = serde_json::to_vec(&serde_json::json!({
            "owner_result": owner,
            "next_document": document,
        }))?;
        let staged = CoreValue::parse_guest(&encoded, &budget)?;
        validate_conversation_stage_reply(&staged, false)?;
        let result = staged.get_key("owner_result").unwrap();
        let next = staged.get_key("next_document").unwrap();
        assert!(matches!(result.inspect(), CoreRef::Str(value) if value == owner));
        assert!(matches!(next.inspect(), CoreRef::Str(value) if value == document));

        let no_op =
            CoreValue::parse_guest(br#"{"owner_result":"{}","next_document":null}"#, &budget)?;
        assert!(validate_conversation_stage_reply(&no_op, false).is_err());
        Ok(())
    }
}

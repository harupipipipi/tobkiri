"""Assemble the live Pack v4 composition from one active snapshot."""

from __future__ import annotations

from core_runtime.native_generation_budget import (
    NativeGenerationBudgetTemplate, capture_native_generation_budget,
    owner_startup_generation_budget_template,
)

import contextvars
import hashlib
import json
import math
import os
import re
import secrets
import stat
import threading
import time
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import AbstractContextManager, contextmanager, nullcontext
from dataclasses import dataclass, replace
from datetime import datetime
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, Protocol
from weakref import WeakValueDictionary

if TYPE_CHECKING:
    from tobkiri_host.native_saved_orchestration import SavedMessagesBuilder

    from core_runtime.native_provider_prepare_ipc import (
        CalendarSavedCaller,
        SavedLocalChatRole,
        SavedOrchestrationCaller,
    )

from core_runtime.capture_guard_traversal_v4 import (
    _capture_guard_traversal,
    _check_shared_capture,
)
from core_runtime.profile_operation_timing import (
    profile_operation_phase,
    timed_profile_reader,
)

from tobkiri_host.acceptance_receipts import AcceptanceReceiptPort
from tobkiri_host.admission import (
    AdmissionEstimate,
    DurableResourceLedger,
    FairAdmissionQueue,
    QueueScope,
    ResourceAmount,
    ResourceReservation,
    dead_owner_reservation_ids,
)
from tobkiri_host.artifact_materialization import capture_materialized_artifact
from tobkiri_host.artifact_compiler import compile_pack_root
from tobkiri_host.authority_approval_window import (
    AuthorityApprovalWindowController,
)
from tobkiri_host.backends import (
    BackendRegistry, BackendStatus, ExecutionBackend, NativeWasmBinding,
)
from tobkiri_host.broker import (
    AdmissionTicket,
    NestedCancellationProof,
    RequestAdmissionPort,
    RequestEnvelope,
)
from tobkiri_host.chat_approval_continuation import (
    ChatApprovalContinuationController,
)
from tobkiri_host.composition import AuthorityCeilings
from tobkiri_host.contracts import (
    AdapterPlanner,
    ResolvedOperationBinding,
    StructuralAdapter,
)
from tobkiri_host.effects import InMemoryReconciliationStore
from tobkiri_host.errors import BackendUnavailableError, ResourceExhaustedError
from tobkiri_host.interactive_effects import (
    LateBoundInteractiveEffectPort,
    PendingEffectController,
)
from tobkiri_host.materialization import MaterializationCoordinator
from tobkiri_host.model_search import ModelSearchController
from tobkiri_host.models import (
    ArtifactVariant,
    ContractOperation,
    EffectClass,
    ExecutionKind,
    FunctionArtifact,
    OpaqueAuthorityRef,
    PackageKind,
    PackArtifact,
    RequestContext,
    require_digest,
)
from tobkiri_host.operation_cancellation import (
    CancellationObservation,
    OwnedCancellationBinding,
    OwnedCancellationHandles,
    nested_cancellation_proof_for,
)
from tobkiri_host.packvm_bridge_budget import PackVMBridgeBudgetRegistry
from tobkiri_host.ports import (
    AuthorityApprovalWindowOpenCommand,
    InteractiveApprovalGetQuery,
)
from tobkiri_host.runtime import ProductionRuntimeV4, V4DispatchSession
from tobkiri_host.workspace_mutation import (
    HostWorkspaceMutationPort,
    WorkspaceMutationBinding,
    WorkspaceMutationCoordinator,
)
from tobkiri_protocol.canonical import MAX_SAFE_INTEGER, canonical_digest, canonical_json
from tobkiri_protocol.data_codec import digest_payload
from tobkiri_protocol.errors import ProtocolError
from tobkiri_protocol.platform_artifact import verify_platform_artifact
from tobkiri_protocol.saved_conversation import (
    SAVED_CONVERSATION_CONTRACT,
    SAVED_CONVERSATION_OPERATION,
    validate_saved_conversation_input,
)
from tobkiri_protocol.secure_persistence import (
    SecureDirectory,
    SecurePersistenceError,
)

from core_runtime.local_model_authority import (
    LOCAL_REGISTRY_CONTRACT,
    LocalModelInvocationBinding,
    LocalModelRequest,
    capture_local_model_binding,
    create_local_model_transport,
)
from core_runtime.dispatch_diagnostics import log_nested_dispatch_failure
from core_runtime.captured_wake_v4 import (
    CapturedWakeDeclarationV4, CapturedWakeDriverV4, LateBoundWakePortV4,
    close_captured_wake_drivers_v4,
)
from core_runtime.production_wake_binding_v4 import bind_production_wake_v4

from ..authority.pack_approval_binding import pack_approval_snapshot_digest
from ..authority.v4 import (
    ApprovalRecord,
    AuthorityDenied,
    AuthorityMode,
    AuthorityScope,
    AuthorityStore,
    DomainBoundary,
    ExecutionDomain,
    FunctionPrincipal,
    GrantLifetime,
    GrantRecord,
    HostExtensionTrustRecord,
    ProviderAuthorityRecord,
    authority_digest,
)
from ..credential_transport import (
    AuthorizedEnvelopeCredentialTransport,
    CredentialMaterialStoreFactory,
)
from ..external_pack_catalog_v4 import resolve_admitted_pack_roots
from ..global_contract_dispatch import (
    GlobalContractClient,
    GlobalContractInvocationError,
)
from ..host_provider_backend_v4 import (
    CapturedHostPackDataV4,
    ExactHostProviderBackendV4,
    HostProviderCaptureContextV4,
    HostProviderContributionV4,
    HostProviderFactoryV4,
    HostProviderInvocationContextV4,
    ProviderConfigurationPublication,
    ProviderConfigurationPublicationDenied,
    ProviderModelAccessPublication,
    HostPublicationUnconfirmed,
    HostSavedTurnSettlementConflict,
    HostSavedTurnSettlementUnconfirmed,
    SavedConversationConfirmationPort,
    SavedMessageAppendPort,
    SavedGuidanceStopPreparation,
    SavedTurnCancellationPort,
    SavedTurnSettlementPort,
)
from ..host_provider_data_v4 import HostProviderDataCaptureV4
from ..invocation_scope_v4 import (
    CapturedInvocationScopeV4, ParentInvocationScopesV4,
    assert_dispatched_invocation, execution_session_id,
)
from ..host_provider_hooks_v4 import (
    accepted_host_provider_entry, load_host_provider_factory,
)
from ..interactive_effect_coordinator import (
    INTERACTIVE_EFFECT_COORDINATOR_CONTRACT_ID,
    INTERACTIVE_EFFECT_COORDINATOR_OPERATION_ID,
    INTERACTIVE_EFFECT_SPECS,
    CapturedInteractiveEffectRoute,
    HostInteractiveEffectService,
)
from ..pack_catalog_backend_v4 import (
    PackControlBackendV4,
)
from ..pack_control_v4 import (
    CONTROL_PRESENTATION_CONTRACT,
    PACK_CONTROL_CONTRACT,
    RuntimeSurfaceFactory,
    capture_pack_control_session,
    capture_valid_pack_approval,
    capture_valid_pack_approvals,
)
from ..panel_auth import (
    PanelAuthBinding,
    PanelAuthManager,
    get_panel_auth_manager,
)
from ..model_settings_native_v4 import (
    CONTRACT as NATIVE_MODEL_SETTINGS_CONTRACT,
    FUNCTION as NATIVE_MODEL_SETTINGS_FUNCTION,
    MINIMUM_MEMORY as NATIVE_MODEL_SETTINGS_MEMORY,
    OPERATION as NATIVE_MODEL_SETTINGS_OPERATION,
    PACK as NATIVE_MODEL_SETTINGS_PACK,
    SAVE_CONTRACT as _MODEL_SAVE_CONTRACT,
    SAVE_FUNCTION as _MODEL_SAVE_FUNCTION,
    SAVE_OPERATION as _MODEL_SAVE_OPERATION,
    current_model_save_http_scope,
    current_model_settings_http_scope,
    model_settings_presenter_input,
    publication_possible as model_save_publication_possible,
)
from ..ui_settings_view_native_v4 import (
    CATALOG_FUNCTION as _UI_SETTINGS_CATALOG_FUNCTION,
    CATALOG_OPERATION as _UI_SETTINGS_CATALOG_OPERATION,
    CONTRACT as _UI_SETTINGS_VIEW_CONTRACT,
    MINIMUM_MEMORY as NATIVE_UI_SETTINGS_VIEW_MEMORY,
    PACK as _UI_SETTINGS_VIEW_PACK,
    SETTINGS_FUNCTION as _UI_SETTINGS_FUNCTION,
    SETTINGS_OPERATION as _UI_SETTINGS_OPERATION,
    NativeUiSettingsViewFailure,
    NativeUiSettingsViewRequest,
    NativeUiSettingsViewRole,
    NativeUiSettingsViewTransport,
    NativeUiSettingsViewUnsupported,
    current_ui_settings_view_http_scope,
)
from ..ui_preferences_native_v4 import (
    CONTRACT as NATIVE_UI_PREFERENCES_CONTRACT,
    FUNCTION as NATIVE_UI_PREFERENCES_FUNCTION,
    MINIMUM_MEMORY as NATIVE_UI_PREFERENCES_MEMORY,
    OPERATION as NATIVE_UI_PREFERENCES_OPERATION,
    PACK as NATIVE_UI_PREFERENCES_PACK,
    NativeUiPreferencesFailure,
    NativeUiPreferencesPublicationUnconfirmed,
    NativeUiPreferencesRequest,
    NativeUiPreferencesTransport,
    NativeUiPreferencesUnsupported,
    current_ui_preferences_http_scope,
    publication_possible as ui_preferences_publication_possible,
)
from ..ui_model_state_native_v4 import (
    MINIMUM_MEMORY as NATIVE_UI_MODEL_STATE_MEMORY,
    PACK as NATIVE_UI_MODEL_STATE_PACK,
    READ_CONTRACT as NATIVE_UI_MODEL_STATE_READ_CONTRACT,
    READ_FUNCTION as NATIVE_UI_MODEL_STATE_READ_FUNCTION,
    READ_OPERATION as NATIVE_UI_MODEL_STATE_READ_OPERATION,
    STRATEGY_CATALOG_CONTRACT as NATIVE_STRATEGY_CATALOG_CONTRACT,
    STRATEGY_CATALOG_OPERATION as NATIVE_STRATEGY_CATALOG_OPERATION,
    WRITE_CONTRACT as NATIVE_UI_MODEL_STATE_WRITE_CONTRACT,
    WRITE_FUNCTION as NATIVE_UI_MODEL_STATE_WRITE_FUNCTION,
    WRITE_OPERATION as NATIVE_UI_MODEL_STATE_WRITE_OPERATION,
    NativeUiModelStateFailure,
    NativeUiModelStateRecoveredConflict,
    NativeUiModelStateRecoveredInvalid,
    NativeUiModelStatePublicationUnconfirmed,
    NativeUiModelStateRequest,
    NativeUiModelStateTransport,
    NativeUiModelStateUnsupported,
    current_ui_model_state_http_scope,
    confirmed_publication_rejection as ui_model_state_recovered_rejection,
    publication_possible as ui_model_state_publication_possible,
)
from ..provider_prepare_native_v4 import (
    CONTRACT as NATIVE_PROVIDER_PREPARE_CONTRACT,
    EXECUTE_FUNCTION as NATIVE_PROVIDER_EXECUTE_FUNCTION,
    EXECUTE_OPERATION as NATIVE_PROVIDER_EXECUTE_OPERATION,
    FUNCTION as NATIVE_PROVIDER_PREPARE_FUNCTION,
    OPERATION as NATIVE_PROVIDER_PREPARE_OPERATION,
    NativeProviderPrepareBorrow,
    NativeProviderPreparePlanner,
    invoke_native_provider_prepare,
    PUBLIC_PREPARE_SOURCE_ERRORS,
    public_prepare_source_error,
    is_keyless_local,
)
from ..conversation_list_native_v4 import current_conversation_read_http_scope
from ..conversation_title_native_v4 import (
    CONTRACT as CONVERSATION_TITLE_CONTRACT,
    FUNCTION as CONVERSATION_TITLE_FUNCTION,
    OPERATION as CONVERSATION_TITLE_OPERATION,
    PACK as CONVERSATION_TITLE_PACK,
    current_conversation_title_http_scope,
    confirmed_publication_rejection as conversation_title_replacement_reported,
    NativeConversationTitleReplacementReported,
    publication_possible as conversation_title_publication_possible,
)
from ..host_provider_backend_v4 import HostInvocationEvidenceReferenceV4
from ..invocation_evidence import (
    BoundInvocationEvidence, EvidenceBinding, InvocationEvidenceRegistry,
)
from ..workflow_v4.attempt_port import (
    LateBoundWorkflowAttemptPortV4, WorkflowAttemptServiceConfigV4,
    create_workflow_attempt_service_v4,
)
from ..workflow_v4.production_capture import capture_workflow_port_assembly_v4
from ..workflow_v4.evidence import EVIDENCE_KIND as WORKFLOW_EVIDENCE_KIND


_MODEL_PROVIDER_CONTRACT = "tobkiri.resource.ai.provider.registry.v1"
_MODEL_PROVIDER_OPERATION = "rumi_provider_registry_pack.provider-registry-resource"
_MODEL_PROVIDER_FUNCTION = "rumi_provider_registry_pack.provider-registry.resource"
_PROVIDER_HEALTH_CONTRACT = "tobkiri.resource.ai.provider.health.v1"
_PROVIDER_HEALTH_OPERATION = "rumi_provider_registry_pack.provider-registry-health"
_PROVIDER_HEALTH_FUNCTION = "rumi_provider_registry_pack.provider-registry.health"


def _allow_unsigned_development_shell(catalog: Any) -> bool:
    """Allow only the generated checkout Shell to omit a macOS signature."""

    if os.environ.get("RUMI_ENVIRONMENT") != "development":
        return False
    runtime_root = Path(__file__).resolve().parents[2]
    configured_app = os.environ.get("RUMI_APP_DIR")
    artifact_root = catalog.artifact_root
    if artifact_root is None:
        return False
    expected_artifacts = (
        runtime_root.parent
        / "tobkiri_launcher"
        / "src-tauri"
        / "target"
        / "dev-defaults"
        / "platform-artifacts"
    )
    bundled_artifacts = (
        runtime_root / "bundled" / "dev-defaults" / "platform-artifacts"
    )
    try:
        checkout_artifacts_match = (
            expected_artifacts.is_dir()
            and not expected_artifacts.is_symlink()
            and artifact_root.resolve(strict=True)
            == expected_artifacts.resolve(strict=True)
        )
        bundled_artifacts_match = (
            bundled_artifacts.is_dir()
            and not bundled_artifacts.is_symlink()
            and artifact_root.resolve(strict=True)
            == bundled_artifacts.resolve(strict=True)
        )
        configured_app_matches = (
            configured_app is not None
            and Path(configured_app).resolve(strict=True)
            == runtime_root.resolve(strict=True)
        )
        return configured_app_matches and (
            checkout_artifacts_match or bundled_artifacts_match
        )
    except OSError:
        return False


_CONTROL_CONTRACTS = {PACK_CONTROL_CONTRACT, CONTROL_PRESENTATION_CONTRACT}
_PACKVM_BRIDGE_PROTOCOL = "io.tobkiri.packvm.bridge.v1"
_PACKVM_BRIDGE_MAX_REQUEST_BYTES = 64 * 1024
_PACKVM_BRIDGE_MAX_RESULT_BYTES = 512 * 1024
_PACKVM_BRIDGE_MAX_HOPS = 16
# Keep resource-axis defaults aligned with the bounded admission queue.  A
# request reservation remains held while a verified provider performs a
# nested Host dispatch, so ResourceAmount's constructor defaults of one slot
# would reject valid nested work before the queue bounds are reached.
_DEFAULT_RUNTIME_RESOURCE_SLOTS = 256
_DEFAULT_PROFILE_RESOURCE_SLOTS = 64
_REQUESTED_EDGE_AUTHORITY_MODES = frozenset({"profile_grant", "interactive_only"})


class ActivationSnapshotLoader(Protocol):
    """Application-provided verification of the persisted activation snapshot."""

    def __call__(
        self,
        *,
        active: object,
        workspace: Path,
        profile_id: str,
        authority_store: AuthorityStore,
        catalog: object,
    ) -> object:
        """Load the active snapshot using the app's verified Profile store."""


class CapabilityBindingSnapshotFactory(Protocol):
    """Application-owned capability snapshot projection for control reads."""

    def __call__(
        self,
        binding: object,
        *,
        session: object,
        catalog: Mapping[str, object],
    ) -> Mapping[str, object]:
        """Return a serializable capability snapshot bound to this dispatch."""


class CapabilityBindingSelector(Protocol):
    """Application-owned selection of its capability HTTP binding."""

    def __call__(self, bindings: tuple[object, ...]) -> object | None:
        """Return one immutable application capability binding or ``None``."""


@dataclass(frozen=True)
class _CapturedPlanEdge:
    """One Profile edge joined to its signed plan and verified target."""

    key: tuple[str, str, str, str, str, str]
    binding_key: tuple[str, str, str]
    edge: Mapping[str, Any]
    binding: Mapping[str, Any]
    resolved_binding: ResolvedOperationBinding
    caller: FunctionPrincipal
    target: FunctionPrincipal
    ceilings: AuthorityCeilings
    authority_mode: str


@dataclass(frozen=True)
class _CalendarSavedJobRoute:
    """The signed Lifecycle edge and its exact retained Calendar ancestry."""

    caller: CalendarSavedCaller
    edges: tuple[_CapturedPlanEdge, ...]


@dataclass(frozen=True)
class _CalendarStatusBorrow:
    """One retained occurrence emitted by the original live Job Broker."""

    parent: CapturedInvocationScopeV4
    route: _CalendarSavedJobRoute
    occurrence_digest: str
    claimed: Callable[[], bool]
    closed: threading.Event


@dataclass(frozen=True)
class _CalendarSavedInputExchange:
    """One child invocation's input, retained only inside Host dispatch."""

    parent: RequestEnvelope
    route: _CalendarSavedJobRoute
    source: Mapping[str, Any]
    accepted: Mapping[str, Any] | None
    guard: Callable[[], None]
    claim: Callable[[], bool]
    publication_possible: threading.Event


@dataclass(frozen=True)
class _MediaWorkspaceRoute:
    media: _CapturedPlanEdge
    file: _CapturedPlanEdge
    workspace: _CapturedPlanEdge
    native_effects: frozenset[str]
    native_workspace: bool


@dataclass(frozen=True)
class _MediaWorkspaceExchange:
    """Borrow the live Workspace lease while the original File Host reads."""

    parent: RequestEnvelope
    media: RequestEnvelope
    edge: _CapturedPlanEdge
    list_request: Mapping[str, Any]
    inspect: Callable[[], Mapping[str, Any]]
    native_effect: str | None
    native_workspace: bool
    claim: Callable[[], bool]
    closed: threading.Event
    result: list[Mapping[str, Any]]


@dataclass(frozen=True)
class _NativeSavedFileExchange:
    """Keep one admitted File effect inside its live Workspace list."""

    file: RequestEnvelope
    ancestors: tuple[RequestEnvelope, ...]
    effect: Literal["read", "list", "search"]
    request: Mapping[str, Any]
    workspace: Mapping[str, Any]
    inspect: Callable[[], Mapping[str, Any]]
    assert_file_current: Callable[[], None]
    claim: Callable[[], bool]
    closed: threading.Event
    result: list[Mapping[str, Any]]


@dataclass(frozen=True)
class _CalendarTurnStart:
    """The exact retained input and live branch for one Calendar invocation."""

    parent: RequestEnvelope
    route: _CalendarSavedJobRoute
    turn_id: str
    source_key: str | None
    borrow: Callable[[str], tuple[str, str]]
    guard_liveness: Callable[[], str]
    recheck_source: Callable[[], None]
    publication_pending: threading.Event
    confirm_native_claim: Callable[[str], None]
    claimed_input: Callable[[], str | None]
    claim_orchestration: Callable[[], bool]


@dataclass(frozen=True)
class _CalendarOrchestration:
    start: _CalendarTurnStart
    ancestors: tuple[RequestEnvelope, ...]
    accepted_digest: str
    proof: NestedCancellationProof


@dataclass(frozen=True)
class _CalendarSavedCalculatorProof:
    caller: CalendarSavedCaller
    start: _CalendarTurnStart
    guest_scope: CapturedInvocationScopeV4
    accepted_digest: str
    source_digest: str | None
    proof: NestedCancellationProof
    route_ancestors: tuple[RequestEnvelope, ...]


@dataclass(frozen=True)
class _SavedLocalChatRoute:
    role: SavedLocalChatRole
    adapter: _CapturedPlanEdge
    registry: _CapturedPlanEdge
    parents: tuple[_CapturedPlanEdge, ...]
    via_side_chat: bool


_PRESENTATION_OPERATION = (
    "tobkiri.resource.application.presentation.v1", "defaultspack.presentation.read",
)
_CALENDAR_STATUS_BROKER_ARTIFACT = (
    "sha256:f1415993d9f045421361a3047e23fc33c842c4efc4dbb3c5b31c3767e073cba6"
)
_CALENDAR_STATUS_SCHEDULER_ARTIFACT = (
    "sha256:f57f61bebd9d6c66efeb0e805cb806a69be2f710484d504e8d02290844058702"
)
_PRESENTATION_FUNCTION = "defaultspack.application-presentation"
_PRESENTATION_IMPLEMENTATION = (
    "sha256:7d2351d8447d19de8afbf49fb140b02cd508e6b9a07be4de3d89571c2c22ca29"
)
_PRESENTATION_CONTRACT_REVISION = (
    "sha256:d6e1d7af7ba7009863707c15c253dfe43728453b901c6db7c1d33e0861357967"
)
_UI_PRESENTATION_CALLER_IMPLEMENTATION = (
    "sha256:ccdcab6cea03aca6af9939c9cfc5bc9cbcc61ed9e90e0285e0aa6130b8e2fec8"
)
_UI_PRESENTATION_CALLER_CONTRACT_REVISION = (
    "sha256:bf2a86f5787194c8301e93586e03495ed4b5d2c6537c9227870943754a5f416c"
)
_UI_SETTINGS_VIEW_OPERATIONS: dict[NativeUiSettingsViewRole, tuple[str, str]] = {
    "settings": (_UI_SETTINGS_FUNCTION, _UI_SETTINGS_OPERATION),
    "full-catalog": (_UI_SETTINGS_CATALOG_FUNCTION, _UI_SETTINGS_CATALOG_OPERATION),
    "reviewer-settings": (_UI_SETTINGS_FUNCTION, _UI_SETTINGS_OPERATION),
}
_UI_SETTINGS_MODEL_REVISION = (
    "sha256:2604f5c72ce089f2cfcc4c4561c4b7ac04119c64b52ac1f495ac013d1a946658"
)
_UI_SETTINGS_MODEL_IMPLEMENTATION = (
    "sha256:a61f6058b3cbdc86fee44d5b43b8570839a47a93d6998fea569da9a2b6d92b6a"
)
_APPROVAL_POLICY_CAPABILITIES_PACK = "rumi_host_authority_bridge_pack"
_APPROVAL_POLICY_CAPABILITIES_FUNCTION = (
    f"{_APPROVAL_POLICY_CAPABILITIES_PACK}.host-authority.approval-policy-capabilities"
)
_APPROVAL_POLICY_CAPABILITIES = (
    "tobkiri.resource.host.approval-policy-capabilities.v1",
    "host.action_approval_policy.capabilities",
)
_APPROVAL_POLICY_CAPABILITIES_REVISION = (
    "sha256:424e4fb00eaa1220c7eabf950c8d26c6f06b7a9b7ec693c02844d775f2f85292"
)
_APPROVAL_POLICY_CAPABILITIES_IMPLEMENTATION = (
    "sha256:5734d955d52d8a99d80c4e60781140a0a80114059f1573b29475fad1bf83453b"
)
_PRESENTATION_CALLERS = (
    (
        "settings", _UI_SETTINGS_FUNCTION, _UI_SETTINGS_OPERATION,
        _UI_PRESENTATION_CALLER_IMPLEMENTATION, _UI_PRESENTATION_CALLER_CONTRACT_REVISION,
    ),
    (
        "catalog", _UI_SETTINGS_CATALOG_FUNCTION, _UI_SETTINGS_CATALOG_OPERATION,
        _UI_PRESENTATION_CALLER_IMPLEMENTATION, _UI_PRESENTATION_CALLER_CONTRACT_REVISION,
    ),
    (
        "commands", "rumi_command_protocol_pack.catalog.read", "command.catalog.read",
        "sha256:8dd434e9c80333d5a5c16d0a3d00da643a08d2a3d8a22b7149b3b71c503faca0",
        "sha256:5c4331eb18c513f72b57ae7310400710fed18cecf2d99f9b068bb04ba6f5c391",
    ),
)
_CONVERSATION_FUNCTION = "defaultspack.conversation"
_CONVERSATION_IMPLEMENTATION = (
    "sha256:28f40236e26209bc3360cd59618291f5b98be5354ea70d0f39d2dbbaef86d793"
)
_CONVERSATION_REVISION = (
    "sha256:4ab185713b507f4cece1a3fadadcd9b8ed0918f66570d9d6d7b3b22f0ebca59a"
)
_CONVERSATION_GATEWAY_REVISION = (
    "sha256:39eddd13b6cfae773c5f2e31705f8f073b42e54d0160f49918f87b8eeb63d768"
)


class _UnavailablePackVmBackend:
    """Exact fail-closed registration for one missing PackVM backend."""

    def __init__(self, backend_id: str) -> None:
        self.status = BackendStatus(
            backend_id=backend_id,
            execution_kind=ExecutionKind.PACK_VM,
            platform="any",
            backend_digest=canonical_digest(
                {
                    "backend": backend_id,
                    "state": "authenticated-supervisor-unavailable",
                }
            ),
            production_enabled=False,
            conformance_only=True,
            unavailable_reason=(
                "authenticated PackVM supervisor is not registered for the selected backend"
            ),
        )

    def materialize(self, binding: Any, reservation_id: str) -> Any:
        del binding, reservation_id
        raise BackendUnavailableError(self.status.unavailable_reason or "backend unavailable")

    def invoke(self, request: object) -> object:
        del request
        raise BackendUnavailableError(self.status.unavailable_reason or "backend unavailable")

    def cancel(self, request_id: str) -> None:
        del request_id

    def terminate(self, domain_id: str) -> None:
        del domain_id


def _authenticated_packvm_backend(
    backend_factory: Callable[[], ExecutionBackend | None] | None = None,
) -> ExecutionBackend | None:
    """Admit only a composition-verified production PackVM backend."""

    if backend_factory is None:
        return None

    try:
        backend = backend_factory()
        status = getattr(backend, "status", None)
        if (
            backend is None
            or status is None
            or getattr(status, "execution_kind", None) is not ExecutionKind.PACK_VM
            or getattr(status, "production_enabled", None) is not True
            or getattr(status, "conformance_only", None) is not False
            or not str(getattr(status, "backend_digest", "")).startswith("sha256:")
        ):
            return None
        return backend
    except Exception:
        # This is a capability promotion boundary.  The Host must remain
        # unavailable when any direct-VZ evidence, identity, or constructor
        # check cannot be established; no alternate VM substrate is eligible.
        return None


class _NoAdapterExecution:
    def execute(self, adapter: StructuralAdapter, payload: Mapping[str, Any]) -> Mapping[str, Any]:
        raise RuntimeError(f"unexpected structural adapter: {adapter.adapter_id}")


@dataclass(frozen=True)
class _PlanAdmissionEstimate(AdmissionEstimate):
    """Keep the signed binding's original charge available before any native work."""

    native_floor_bytes: int = 0

    def preferred_charge(self) -> ResourceAmount:
        if self.native_floor_bytes <= self.backend_overhead_bytes:
            return self.charge()
        return replace(self, backend_overhead_bytes=self.native_floor_bytes).charge()


class _PlanAdmission(RequestAdmissionPort):
    """Plan-bound Host admission with measured, durable reservations."""

    def __init__(
        self,
        *,
        profile_id: str,
        activation_id: str,
        plan: Mapping[str, Any],
        state_path: Path,
        native_bindings: tuple[
            tuple[
                ResolvedOperationBinding, int,
                Callable[[RequestContext, Mapping[str, Any]], bool],
            ], ...
        ] = (),
        confirmed_supervisor_release: Callable[
            [Mapping[str, str], tuple[ResourceReservation, ...]], tuple[str, ...]
        ]
        | None = None,
    ) -> None:
        self._profile_id = profile_id
        self._plan_digest = str(plan["plan_digest"])
        self._native_bindings: dict[str, list[tuple[
            ResolvedOperationBinding, int,
            Callable[[RequestContext, Mapping[str, Any]], bool],
        ]]] = {}
        for rule in native_bindings:
            binding_id = _admission_binding_id(rule[0])
            self._native_bindings.setdefault(binding_id, []).append(rule)
        self._native_reservations: dict[str, ResourceReservation] = {}
        self._native_lock = threading.RLock()
        policy = _admission_mapping(plan.get("admission_policy"))
        host_memory = _host_memory_bytes()
        runtime_limit = _positive_int(
            policy.get("runtime_limit_bytes"),
            default=max(host_memory, 64 * 1024 * 1024),
        )
        guard = _nonnegative_int(
            policy.get("host_free_guard_bytes"),
            default=max(16 * 1024 * 1024, runtime_limit // 10),
        )
        if guard >= runtime_limit:
            raise AuthorityDenied("Host admission free-resource guard exceeds runtime limit")
        profile_limit = _positive_int(
            policy.get("profile_limit_bytes"),
            default=runtime_limit - guard,
        )
        self._ledger = DurableResourceLedger(
            runtime_limit=ResourceAmount(
                memory_bytes=runtime_limit,
                process_slots=_DEFAULT_RUNTIME_RESOURCE_SLOTS,
                start_slots=_DEFAULT_RUNTIME_RESOURCE_SLOTS,
            ),
            host_free_guard=ResourceAmount(
                memory_bytes=guard,
                process_slots=0,
                start_slots=0,
            ),
            profile_limits={
                profile_id: ResourceAmount(
                    memory_bytes=profile_limit,
                    process_slots=_DEFAULT_PROFILE_RESOURCE_SLOTS,
                    start_slots=_DEFAULT_PROFILE_RESOURCE_SLOTS,
                )
            },
            state_path=state_path,
            identity={
                "profile_id": profile_id,
                "profile_revision": str(plan["profile_revision"]),
                "activation_id": activation_id,
                "plan_digest": self._plan_digest,
            },
            confirmed_supervisor_release=confirmed_supervisor_release,
        )
        self._queue = FairAdmissionQueue(self._ledger)
        self._policy = policy
        self._binding_policies = {
            (
                str(item["contract_id"]),
                str(item["operation_id"]),
                canonical_digest(item["function_principal"]),
            ): _admission_mapping(item.get("admission"))
            for item in plan.get("bindings", ())
        }

    def estimate(
        self,
        context: RequestContext,
        binding: ResolvedOperationBinding,
        payload: Mapping[str, Any],
    ) -> AdmissionEstimate:
        if context.profile_id != self._profile_id or context.plan_digest != self._plan_digest:
            raise AuthorityDenied("admission context is outside the captured plan")
        policy = dict(self._policy)
        policy.update(
            self._binding_policies.get(
                (
                    binding.operation.contract_id,
                    binding.operation.operation_id,
                    binding.principal_ref.value,
                ),
                {},
            )
        )
        measured = _measure_payload_bytes(payload)
        upper_bound = _positive_int(
            policy.get("declared_upper_bound_bytes"),
            default=max(measured, 4096),
        )
        if measured > upper_bound:
            raise AuthorityDenied("request exceeds the selected Provider resource bound")
        backend_overhead = _nonnegative_int(
            policy.get("backend_overhead_bytes"), default=0,
        )
        native_floor_bytes = max((
            memory for native, memory, matches in self._native_bindings.get(
                _admission_binding_id(binding), ()
            ) if native == binding and matches(context, payload)
        ), default=0)
        return _PlanAdmissionEstimate(
            measured_p95_bytes=measured,
            declared_minimum_bytes=_nonnegative_int(
                policy.get("declared_minimum_bytes"),
                default=measured,
            ),
            runtime_floor_bytes=_nonnegative_int(
                policy.get("runtime_floor_bytes"),
                default=min(max(measured, 4096), upper_bound),
            ),
            profile_reservation_bytes=_nonnegative_int(
                policy.get("profile_reservation_bytes"),
                default=measured,
            ),
            backend_overhead_bytes=backend_overhead,
            declared_upper_bound_bytes=upper_bound,
            concurrency=_positive_int(policy.get("concurrency"), default=1),
            disk_bytes=_nonnegative_int(policy.get("disk_bytes"), default=0),
            detached=binding.variant.execution_kind is ExecutionKind.PACK_VM,
            native_floor_bytes=native_floor_bytes,
        )

    def acquire(
        self,
        scope: QueueScope,
        estimate: AdmissionEstimate,
        wait_timeout_seconds: float,
    ) -> AdmissionTicket:
        if wait_timeout_seconds <= 0:
            raise TimeoutError("admission deadline expired")
        original = estimate.charge()
        preferred = (
            estimate.preferred_charge()
            if isinstance(estimate, _PlanAdmissionEstimate)
            else original
        )

        def admit(amount: ResourceAmount) -> ResourceReservation:
            return self._queue.admit(
                scope, amount,
                wait_timeout_seconds=wait_timeout_seconds,
                detached=estimate.detached,
            )

        try:
            reservation = admit(preferred)
        except ResourceExhaustedError:
            if preferred == original:
                raise
            reservation = admit(original)
        if scope.binding_id in self._native_bindings:
            with self._native_lock:
                self._native_reservations[reservation.reservation_id] = reservation
        return AdmissionTicket(reservation)

    def release(self, ticket: AdmissionTicket) -> None:
        if self._native_bindings:
            with self._native_lock:
                self._native_reservations.pop(ticket.reservation.reservation_id, None)
        self._ledger.release(ticket.reservation.reservation_id)

    def native_resources(self, reservation_id: str | None) -> ResourceAmount:
        """Borrow the current Host operation ticket's admitted capacity."""
        with self._native_lock:
            reservation = self._native_reservations.get(reservation_id or "")
        if reservation is None:
            raise AuthorityDenied("native operation admission is unavailable")
        return reservation.amount


def _admission_binding_id(binding: ResolvedOperationBinding) -> str:
    return (
        f"{binding.artifact.digest}:{binding.function.function_id}:"
        f"{binding.operation.operation_id}"
    )


def _admission_mapping(value: object) -> dict[str, Any]:
    """Return bounded declarative admission metadata or an empty mapping."""

    return dict(value) if isinstance(value, Mapping) else {}


def _measure_payload_bytes(payload: Mapping[str, Any]) -> int:
    """Measure a validated operation payload using the Broker's JSON profile.

    Provider contracts may carry finite floating-point deadline values, while
    ``canonical_json`` intentionally accepts only strict I-JSON values.  The
    Broker request digest uses this JSON profile as well, so admission sizing
    must measure the same serialized request without widening the accepted
    value set to non-finite numbers or unsupported objects.
    """

    try:
        return len(
            json.dumps(
                payload,
                ensure_ascii=False,
                allow_nan=False,
                separators=(",", ":"),
                sort_keys=True,
            ).encode("utf-8", errors="strict")
        )
    except (TypeError, ValueError, UnicodeError) as error:
        raise AuthorityDenied("request payload cannot be canonically measured") from error


def _positive_int(value: object, *, default: int) -> int:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise AuthorityDenied("admission resource values must be positive integers")
    return value


def _nonnegative_int(value: object, *, default: int) -> int:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise AuthorityDenied("admission resource values must be non-negative integers")
    return value


def _host_memory_bytes() -> int:
    """Measure the Host's physical memory without consulting a Pack."""

    try:
        pages = int(os.sysconf("SC_PHYS_PAGES"))
        page_size = int(os.sysconf("SC_PAGE_SIZE"))
    except (AttributeError, OSError, ValueError):
        return 0
    return pages * page_size if pages > 0 and page_size > 0 else 0


def _pack_root_identities(pack_roots: Mapping[str, Path]) -> dict[str, tuple[int, int]]:
    """Reject symlinked roots and capture exact Pack-root identities.

    Indexed artifacts are opened separately through the descriptor-relative,
    no-follow materialization path.  Walking every unrelated file here would
    make ordinary Pack assets (for example npm ``.bin`` links) part of the
    execution authority without improving the selected artifact binding.
    """

    identities: dict[str, tuple[int, int]] = {}
    for pack_id, root in sorted(pack_roots.items()):
        try:
            stat_result = root.lstat()
        except OSError as exc:
            raise AuthorityDenied(f"selected Pack root is unavailable: {pack_id}") from exc
        if stat.S_ISLNK(stat_result.st_mode) or not stat.S_ISDIR(stat_result.st_mode):
            raise AuthorityDenied(f"selected Pack root is unavailable: {pack_id}")
        identities[pack_id] = (int(stat_result.st_dev), int(stat_result.st_ino))
    return identities


def _host_profile_catalog(
    bundle_root: Path,
    *,
    authority_user_data: Path,
) -> Any:
    """Capture the Host catalog without dropping registry-owned Profiles.

    ``BundledCatalog.load`` verifies the Host-global artifact inventory, but it
    intentionally contains only packaged Profile documents.  Runtime capture
    also needs the immutable successor definition selected by the Host
    registry, especially after a Named Profile activation.  Keep both inputs
    in one catalog snapshot so activation revalidation and dispatch cannot
    disagree about Profile identity.
    """

    from .profile_capture import host_profile_catalog

    return host_profile_catalog(
        base_dir=authority_user_data,
        bundle_root=bundle_root,
        user_data_root=authority_user_data,
    )


def _shell_artifact(
    catalog: Any,
    shell_id: str,
    selected_shell: Mapping[str, Any],
) -> PackArtifact:
    manifest = catalog.packs[shell_id]
    definition = catalog.shells[str(selected_shell["provider_id"])]
    selected_variants = [
        item
        for item in definition["launch"]["variants"]
        if item["platform"] == selected_shell["platform"]
        and item["architecture"] == selected_shell["architecture"]
        and item["entrypoint_digest"] == selected_shell["executable_artifact_digest"]
    ]
    if definition.get("availability") != "verified" or len(selected_variants) != 1:
        raise AuthorityDenied("captured Shell artifact variant is unavailable or ambiguous")
    selected_variant = selected_variants[0]
    if catalog.artifact_root is None:
        raise AuthorityDenied("captured Shell artifact root is unavailable")
    try:
        verify_platform_artifact(
            catalog.artifact_root,
            selected_variant,
            require_macos_code_signature=not _allow_unsigned_development_shell(catalog),
        )
    except ProtocolError as exc:
        raise AuthorityDenied(f"captured Shell artifact verification failed: {exc}") from exc
    functions: list[FunctionArtifact] = []
    variants: list[ArtifactVariant] = []
    for index, function in enumerate(manifest["functions"]):
        contract = next(
            item
            for item in manifest["contracts"]
            if item["revision_digest"] == function["contract_revision_digest"]
        )
        variant_id = f"{shell_id}.captured.{index}"
        functions.append(
            FunctionArtifact(
                function_id=function["id"],
                implementation_digest=function["implementation_digest"],
                variant_id=variant_id,
                operations=tuple(
                    ContractOperation(
                        contract_id=contract["contract_id"],
                        contract_version="1.0.0",
                        revision_digest=contract["revision_digest"],
                        operation_id=operation_id,
                        input_schema={"type": "object"},
                        output_schema={"type": "object"},
                    )
                    for operation_id in function["operations"]
                ),
            )
        )
        variants.append(
            ArtifactVariant(
                variant_id=variant_id,
                digest=selected_variant["entrypoint_digest"],
                execution_kind=ExecutionKind.HOST_EXTENSION,
                os=str(selected_variant["platform"]),
                architecture=str(selected_variant["architecture"]),
                runtime_abi="tobkiri-shell-v4",
                backend="tobkiri.shell-host-v4",
            )
        )
    return PackArtifact(
        pack_id=shell_id,
        version=manifest["pack"]["version"],
        digest=manifest["pack"]["artifact_digest"],
        publisher_lineage="tobkiri.repository",
        package_kind=PackageKind.RUNTIME_TCB,
        functions=tuple(functions),
        variants=tuple(variants),
    )


def _operation_scope(
    contract_id: str,
    operation_id: str,
    target: FunctionPrincipal,
) -> AuthorityScope:
    return AuthorityScope(
        capability="operation.invoke",
        semantics_digest=target.contract_revision_digest,
        dimensions={
            "contract": (contract_id,),
            "operation": (operation_id,),
        },
    )


def _committed_operation_scope(
    edge: Mapping[str, Any], target: FunctionPrincipal
) -> AuthorityScope:
    """Materialize only the normalized scope committed by the ResolvedPlan."""

    template = edge.get("requested_scope_template")
    if not isinstance(template, Mapping):
        raise AuthorityDenied("Profile requested scope is unavailable")
    scope = AuthorityScope.from_dict(template)
    exact = _operation_scope(str(edge["contract_id"]), str(edge["operation_id"]), target)
    if not scope.is_subset_of(exact):
        raise AuthorityDenied("Profile requested scope expands its exact operation edge")
    return scope


def _requested_edge_authority_mode(
    edge: Mapping[str, Any],
    binding: Mapping[str, Any],
) -> str:
    """Require Profile and ResolvedPlan policy fields to agree exactly."""

    edge_mode = edge.get("authority_mode", "profile_grant")
    binding_mode = binding.get("authority_mode", "profile_grant")
    if (
        edge_mode not in _REQUESTED_EDGE_AUTHORITY_MODES
        or binding_mode not in _REQUESTED_EDGE_AUTHORITY_MODES
        or edge_mode != binding_mode
    ):
        raise AuthorityDenied("ResolvedPlan edge authority mode changed")
    return str(edge_mode)


def _authority_ceilings_for_edge(
    edge: Mapping[str, Any],
    target: FunctionPrincipal,
) -> AuthorityCeilings:
    """Resolve the three independent authority axes for one Profile edge.

    New plan producers may expose axis templates under ``authority_axes`` (or
    the equivalent top-level names).  Older v4 Profiles contain one committed
    operation scope; those records are converted into three independent
    immutable objects for compatibility, while every new axis remains
    constrained by the exact operation.  No axis is widened or inferred from
    a provider name.
    """

    operation_scope = _committed_operation_scope(edge, target)
    axis_templates = edge.get("authority_axes")
    if not isinstance(axis_templates, Mapping):
        axis_templates = {}

    def axis_scope(name: str) -> AuthorityScope:
        template = edge.get(f"{name}_scope_template")
        if template is None:
            template = axis_templates.get(name)
        if template is None:
            return AuthorityScope.from_dict(operation_scope.to_dict())
        if not isinstance(template, Mapping):
            raise AuthorityDenied(f"Profile authority axis {name} is invalid")
        try:
            selected = AuthorityScope.from_dict(template)
        except Exception as exc:
            raise AuthorityDenied(f"Profile authority axis {name} is invalid") from exc
        if not selected.is_subset_of(operation_scope):
            raise AuthorityDenied(f"Profile authority axis {name} expands its edge")
        return selected

    return AuthorityCeilings(
        caller_effect=axis_scope("caller_effect"),
        runtime_safety=axis_scope("runtime_safety"),
        profile_admin=axis_scope("profile_admin"),
    )


def _manifest_caller_principals(
    catalog: Any,
    admitted_pack_ids: set[str],
    *,
    expected_artifact_digests: Mapping[str, str] | None = None,
) -> dict[str, tuple[FunctionPrincipal, ...]]:
    """Index Function principals declared by admitted Pack manifests.

    A Profile edge is caller-Function-scoped while Authority is exercised by
    exact per-Operation principals.  Functions whose Pack is admitted but
    which are never bound as an edge target (a provider left with only
    outgoing edges after its callers were removed, or a Pack that only
    contributes callers) are not materialized for dispatch; their identity
    still comes from the verified manifest declarations, so a signed plan
    edge keeps an exact, finite set of caller principals.  Manifests outside
    the admitted set are never consulted: an unknown caller Function keeps
    failing closed instead of being masked by the bundle catalog.
    """

    principals: dict[str, list[FunctionPrincipal]] = {}
    for pack_id in sorted(admitted_pack_ids):
        manifest = catalog.packs.get(pack_id)
        if not isinstance(manifest, Mapping):
            continue
        artifact_digest = str(manifest["pack"]["artifact_digest"])
        if expected_artifact_digests is not None and expected_artifact_digests.get(pack_id) != artifact_digest:
            raise AuthorityDenied("caller manifest differs from the admitted ProfileLock artifact")
        functions = manifest.get("functions")
        if not isinstance(functions, list):
            continue
        for function in functions:
            function_id = str(function.get("id") or "")
            operations = function.get("operations")
            if not function_id or not isinstance(operations, list):
                raise AuthorityDenied("admitted Pack Function declaration is invalid")
            for operation_id in operations:
                principal = FunctionPrincipal(
                    artifact_digest,
                    str(function["implementation_digest"]),
                    function_id,
                    str(function["contract_revision_digest"]),
                    str(operation_id),
                )
                bucket = principals.setdefault(function_id, [])
                if any((item.parent_artifact_digest, item.function_implementation_digest, item.contract_revision_digest) !=
                       (principal.parent_artifact_digest, principal.function_implementation_digest, principal.contract_revision_digest) for item in bucket):
                    raise AuthorityDenied("caller Function has ambiguous artifact ownership")
                if principal not in bucket:
                    bucket.append(principal)
    return {key: tuple(value) for key, value in principals.items()}


def _execution_domain(
    *,
    domain_id: str,
    principal: FunctionPrincipal,
    active: Any,
    boundary: DomainBoundary,
    channel_seed: str,
) -> ExecutionDomain:
    activation = active.activation
    return ExecutionDomain(
        domain_id=domain_id,
        profile_id=str(active.resolved.profile["profile_id"]),
        activation_id=str(activation["activation_id"]),
        boot_epoch=1,
        process_identity=f"process.{domain_id}",
        authenticated_channel_digest=authority_digest(
            {
                "channel": channel_seed,
                "activation_id": activation["activation_id"],
                "principal_id": principal.principal_id,
            }
        ),
        sandbox_profile_digest=authority_digest(
            {
                "boundary": boundary.value,
                "provider": principal.principal_id,
                "network": "denied",
                "process": "denied",
            }
        ),
        resource_namespace=f"resource.{domain_id}",
        principals=(principal,),
        boundary=boundary,
        security_epoch=int(activation["security_epoch"]),
        fencing_token=int(activation["fencing_token"]),
    )


def _register_exact_domain(
    store: AuthorityStore,
    control: Any,
    domain: ExecutionDomain,
    *,
    session_id: str,
    principal: FunctionPrincipal,
) -> None:
    existing = store.get_domain(domain.domain_id)
    if existing is None:
        control.register_execution_domain(
            domain,
            session_id=session_id,
            channel_digest=domain.authenticated_channel_digest,
            principal_ref=OpaqueAuthorityRef(principal.principal_id),
        )
        return
    if existing != domain:
        raise AuthorityDenied("captured execution domain identity changed")
    try:
        session_domain, principal_id = store.resolve_authenticated_session(session_id)
    except AuthorityDenied:
        store.bind_authenticated_session(
            session_id=session_id,
            domain=domain,
            channel_digest=domain.authenticated_channel_digest,
            principal_id=principal.principal_id,
        )
        return
    if session_domain != domain or principal_id != principal.principal_id:
        raise AuthorityDenied("authenticated session identity changed")


def _binding_principal(binding: ResolvedOperationBinding) -> FunctionPrincipal:
    """Reconstruct the exact authority principal from verified binding data."""

    return FunctionPrincipal(
        parent_artifact_digest=binding.artifact.digest,
        function_implementation_digest=binding.function.implementation_digest,
        function_id=binding.function.function_id,
        contract_revision_digest=binding.operation.revision_digest,
        operation_id=binding.operation.operation_id,
    )


def _validate_host_provider_bindings(
    function_id: str,
    provider_bindings: tuple[ResolvedOperationBinding, ...],
) -> str:
    """Validate a complete Host Extension inventory before importing its hook."""

    if not provider_bindings:
        raise AuthorityDenied("Host Provider hook has no verified bindings")
    artifact = provider_bindings[0].artifact
    if artifact.package_kind is not PackageKind.HOST_EXTENSION:
        raise AuthorityDenied("Host Provider hook requires a Host Extension package")
    backend_ids = {variant.backend for variant in artifact.variants}
    if len(backend_ids) != 1 or any(
        variant.execution_kind is not ExecutionKind.HOST_EXTENSION for variant in artifact.variants
    ):
        raise AuthorityDenied("Host Provider hook artifact boundary is invalid")
    for binding in provider_bindings:
        if (
            binding.artifact != artifact
            or binding.artifact.package_kind is not PackageKind.HOST_EXTENSION
            or binding.function.function_id != function_id
            or binding.function not in artifact.functions
            or binding.variant not in artifact.variants
            or binding.function.variant_id != binding.variant.variant_id
            or binding.operation not in binding.function.operations
            or binding.variant.execution_kind is not ExecutionKind.HOST_EXTENSION
            or binding.variant.backend not in backend_ids
            or binding.principal_ref.value != _binding_principal(binding).principal_id
        ):
            raise AuthorityDenied("Host Provider hook verified identity is invalid")
    return next(iter(backend_ids))


def _load_verified_host_provider_factory(
    pack_root: Path,
    function_id: str,
    provider_bindings: tuple[ResolvedOperationBinding, ...],
) -> tuple[Any, str]:
    """Import a hook only after its complete Host Extension identity is valid."""

    backend_id = _validate_host_provider_bindings(function_id, provider_bindings)
    return load_host_provider_factory(pack_root, provider_bindings[0]), backend_id


@contextmanager
def _borrow_selected_saved_context(
    *, operation: object, consumer: ResolvedOperationBinding, conversation_owner: ResolvedOperationBinding,
    project_owner: ResolvedOperationBinding | None, factories: Any, profile_id: str,
    presentation_owner: Callable[[], tuple[str, str]],
    read_project: Callable[[Mapping[str, Any]], Mapping[str, Any]], guard: Callable[[], None],
) -> Iterator[Any]:
    """Lend fixed existing selected factories; never load or discover a module."""
    def current():
        guard()
        envelope = getattr(operation, "envelope", operation)
        if (getattr(getattr(envelope, "context", None), "profile_id", None) != profile_id
                or getattr(envelope, "target_principal", None) != consumer.principal_ref
                or (getattr(envelope, "contract_id", None), getattr(envelope, "operation_id", None))
                != (consumer.operation.contract_id, consumer.operation.operation_id)):
            raise AuthorityDenied("saved context invocation owner changed")

    current()
    if (consumer.function.function_id, consumer.operation.contract_id,
            consumer.operation.operation_id) not in {
        ("rumi_turn_runtime_pack.turn-runtime.saved", "tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved"),
        ("tobkiri_conversation_orchestration_pack.saved", "conversation.saved-turn.v1", "saved_complete"),
    }:
        raise AuthorityDenied("saved context consumer is unavailable")

    def selected(binding, function, contract, operation):
        if binding is None or (binding.function.function_id, binding.operation.contract_id,
                               binding.operation.operation_id) != (function, contract, operation):
            raise AuthorityDenied("saved context selected owner is unavailable")
        matches = [factory for function_id, bindings, factory, _backend in factories
                   if function_id == function and binding in bindings]
        if len(matches) != 1 or matches[0].function_id != function:
            raise AuthorityDenied("saved context captured owner is unavailable")
        return matches[0]

    owner = selected(conversation_owner, "rumi_conversation_store_pack.conversation-store.resource",
                     "tobkiri.resource.conversation.v1", "rumi_conversation_store_pack.conversation-resource")

    def validator():
        # Project absence is harmless for ordinary NoProject and clear. Group
        # resolution calls this fixed supplier and fails explicitly if unbound.
        current()
        factory = selected(project_owner, "tobkiri.project.state.read",
                           "tobkiri.resource.project.state.v1", "tobkiri_ui_settings_pack.projects-read")
        supply = getattr(factory, "saved_snapshot_validator", None)
        if not callable(supply):
            raise AuthorityDenied("saved Project captured validator is unavailable")
        return supply()

    borrow = getattr(owner, "borrow_saved_context", None)
    if not callable(borrow):
        # An older selected conversation owner can still serve ordinary saved
        # chat/coding. No App proof is minted: the existing Host-static full
        # validator below the caller still rejects unresolved owned context.
        yield None
        return
    port = borrow(operation=operation, profile_id=profile_id, presentation_owner=presentation_owner,
                  read_owner=read_project, guard=current, validator=validator)
    try:
        yield port
    finally:
        port.close()


def _validate_host_provider_contributions(
    provider_bindings: tuple[ResolvedOperationBinding, ...],
    contributions: tuple[HostProviderContributionV4, ...],
    domain_ids: Mapping[tuple[str, str, str], str],
) -> None:
    """Require every contribution to retain its selected artifact and domain."""

    expected = {
        (
            binding.operation.contract_id,
            binding.operation.operation_id,
            binding.principal_ref.value,
        ): binding
        for binding in provider_bindings
    }
    if (
        len(contributions) != len(expected)
        or {item.key for item in contributions} != set(expected)
    ):
        raise AuthorityDenied("Host Provider hook contribution set is incomplete")
    for contribution in contributions:
        binding = expected[contribution.key]
        domain_id = domain_ids.get(contribution.key)
        if (
            contribution.contract_version != binding.operation.contract_version
            or contribution.artifact_digest != binding.artifact.digest
            or contribution.implementation_digest
            != binding.function.implementation_digest
            or domain_id is None
            or contribution.domain_id != domain_id
            or not callable(contribution.invoke)
        ):
            raise AuthorityDenied("Host Provider hook contribution identity is stale")


def _host_extension_trust_record(
    *,
    active: Any,
    binding: ResolvedOperationBinding,
    valid_from: float,
) -> HostExtensionTrustRecord:
    """Create exact, activation-bound trust for one verified Host Extension Provider."""

    principal = _binding_principal(binding)
    _validate_host_provider_bindings(binding.function.function_id, (binding,))
    activation = active.activation
    identity_suffix = str(activation["activation_id"]).replace(":", ".")
    principal_suffix = principal.principal_id.removeprefix("sha256:")[:24]
    return HostExtensionTrustRecord(
        trust_id=f"host-extension.{principal_suffix}.{identity_suffix}",
        parent_artifact_digest=binding.artifact.digest,
        publisher_lineage=binding.artifact.publisher_lineage,
        provider_principal_ids=(principal.principal_id,),
        trust_provenance_digest=canonical_digest(
            {
                "source": "verified-host-extension-artifact",
                "plan_digest": activation["plan_digest"],
                "artifact_digest": binding.artifact.digest,
                "publisher_lineage": binding.artifact.publisher_lineage,
                "provider_principal_id": principal.principal_id,
            }
        ),
        security_epoch=int(activation["security_epoch"]),
        valid_from=valid_from,
    )


def _commit_plan_authority(
    store: AuthorityStore,
    control: Any,
    *,
    active: Any,
    caller: FunctionPrincipal,
    target: FunctionPrincipal,
    contract_id: str,
    caller_publisher_lineage: str,
    target_publisher_lineage: str,
    target_domain: ExecutionDomain,
    scope: AuthorityScope,
    authority_label: str = "profile-edge",
    authority_mode: str = "profile_grant",
    pack_approval_revision: str | None = None,
    host_extension_binding: ResolvedOperationBinding | None = None,
    execution_provider_label: str | None = None,
    attach_legacy_provider: bool = False,
) -> tuple[Any, Any | None]:
    if authority_mode not in _REQUESTED_EDGE_AUTHORITY_MODES:
        raise AuthorityDenied("Profile edge authority mode is invalid")
    activation = active.activation
    profile = active.resolved.profile
    profile_identity = str(profile["profile_id"])
    decided_at = datetime.fromisoformat(
        str(activation["created_at"]).replace("Z", "+00:00")
    ).timestamp()
    identity_suffix = str(activation["activation_id"]).replace(":", ".")
    contract_suffix = authority_digest({"contract_id": contract_id}).removeprefix("sha256:")[:24]
    operation_suffix = target.operation_id.replace(".", "-")
    caller_suffix = caller.principal_id.removeprefix("sha256:")[:24]
    target_suffix = target.principal_id.removeprefix("sha256:")[:24]
    authority_label = authority_label.replace("/", "-").replace(".", "-")
    approval_identity = (
        pack_approval_revision.removeprefix("sha256:")[:24]
        if pack_approval_revision is not None
        else identity_suffix
    )
    record_identity = (
        f"{identity_suffix}.{approval_identity}"
        if pack_approval_revision is not None
        else identity_suffix
    )
    provider_suffix = (
        f"{contract_suffix}.{operation_suffix}.{caller_suffix}."
        f"{target_suffix}.{record_identity}"
    )
    logical_record_suffix = f"{profile_identity}.{authority_label}.{provider_suffix}"
    logical_provider_id = f"provider.{logical_record_suffix}"
    provider_label = execution_provider_label or authority_label
    provider_id = f"provider.{profile_identity}.{provider_label}.{provider_suffix}"
    if execution_provider_label is not None and len(provider_id) > 255:
        # Optional Pack approvals and their activation generation can make a
        # physical provider ID longer than the Authority record format allows.
        provider_id = "provider." + authority_digest(provider_id).removeprefix("sha256:")
    previous_provider = None
    if execution_provider_label is not None:
        if authority_mode != "profile_grant" or host_extension_binding is not None:
            raise AuthorityDenied("native bounded execution requires the original Profile Grant")
        previous_provider = store.get_provider_authority(logical_provider_id)
        if (
            (previous_provider is not None and previous_provider.revoked)
            or store.is_revoked("provider_authority", logical_provider_id)
        ):
            raise AuthorityDenied("original Provider authority was revoked")
    host_extension_trust = (
        _host_extension_trust_record(
            active=active,
            binding=host_extension_binding,
            valid_from=decided_at,
        )
        if host_extension_binding is not None
        else None
    )
    provider = ProviderAuthorityRecord(
        record_id=provider_id,
        provider=target,
        execution_domain_id=target_domain.domain_id,
        execution_domain_identity_digest=target_domain.identity_digest,
        scope=scope,
        authority_mode=AuthorityMode.LEASE_ONLY,
        security_epoch=int(activation["security_epoch"]),
        trust_provenance_digest=canonical_digest(
            {
                "source": f"locked-{profile_identity}-profile",
                "plan_digest": activation["plan_digest"],
                "target": target.to_dict(),
            }
        ),
        publisher_lineage=(
            host_extension_trust.publisher_lineage
            if host_extension_trust is not None
            else target_publisher_lineage
        ),
        host_extension_id=(
            host_extension_trust.trust_id if host_extension_trust is not None else "runtime-tcb"
        ),
        valid_from=decided_at,
        host_broker_binding="tobkiri.request-broker.v4",
    )
    if previous_provider is not None and replace(
        provider,
        record_id=previous_provider.record_id,
        execution_domain_id=previous_provider.execution_domain_id,
        execution_domain_identity_digest=previous_provider.execution_domain_identity_digest,
    ) != previous_provider:
        raise AuthorityDenied("original Provider authority snapshot changed")
    if authority_mode == "interactive_only":
        interactive_existing = (
            (
                store.get_host_extension_trust(host_extension_trust.trust_id)
                if host_extension_trust is not None
                else None
            ),
            store.get_provider_authority(provider.record_id),
        )
        interactive_expected = (host_extension_trust, provider)
        if interactive_existing == (None, None):
            control.commit_provider_authority_bundle(
                host_extension_trust=host_extension_trust,
                provider_authorities=(provider,),
            )
        elif (
            host_extension_trust is not None
            and interactive_existing == (host_extension_trust, None)
        ):
            control.commit_provider_authority_bundle(
                provider_authorities=(provider,),
            )
        elif interactive_existing != interactive_expected:
            raise AuthorityDenied("Pack catalog authority snapshot changed")
        return provider, None
    # A Pack approval revision names the stable user decision, not one runtime
    # activation.  The immutable Authority snapshot below is activation-bound,
    # so every record in its bundle must use the activation generation as part
    # of its durable identity.  This preserves prior rows without replaying or
    # colliding with them when an unchanged Pack is activated again.
    approval = ApprovalRecord(
        approval_id=f"approval.{logical_record_suffix}",
        snapshot_digest=pack_approval_snapshot_digest(
            profile_id=profile_identity,
            activation_id=activation["activation_id"],
            plan_digest=activation["plan_digest"],
            profile_authority_digest=activation["profile_authority_snapshot_digest"],
            security_epoch=activation["security_epoch"],
            scope=scope.to_dict(),
            approval_revision=pack_approval_revision,
        ),
        actor_id=(
            "user.pack-approval"
            if pack_approval_revision is not None
            else f"user.{profile_identity}-confirmation"
        ),
        decision="approved",
        decided_at=decided_at,
        caller=caller,
        target=target,
        profile_id=str(profile["profile_id"]),
        effect_bundle_digest=scope.digest,
        security_epoch=int(activation["security_epoch"]),
    )
    grant = GrantRecord(
        grant_id=f"grant.{logical_record_suffix}",
        caller=caller,
        target=target,
        profile_id=str(profile["profile_id"]),
        activation_id=str(activation["activation_id"]),
        profile_authority_digest=str(activation["profile_authority_snapshot_digest"]),
        caller_publisher_lineage=caller_publisher_lineage,
        target_publisher_lineage=provider.publisher_lineage,
        scope=scope,
        lifetime=GrantLifetime.PERSISTENT_PROFILE,
        security_epoch=int(activation["security_epoch"]),
        approval_id=approval.approval_id,
        issued_at=decided_at,
    )
    existing = (
        (
            store.get_host_extension_trust(host_extension_trust.trust_id)
            if host_extension_trust is not None
            else None
        ),
        store.get_approval(approval.approval_id),
        store.get_provider_authority(provider.record_id),
        store.get_grant(grant.grant_id),
    )
    expected = (host_extension_trust, approval, provider, grant)
    if existing == (None, None, None, None) and previous_provider is None:
        control.commit_approval_bundle(
            approval,
            host_extension_trust=host_extension_trust,
            provider_authorities=(provider,),
            grants=(grant,),
        )
    elif (
        (execution_provider_label is not None or attach_legacy_provider)
        and existing == (None, approval, None, grant)
    ):
        # An alternate physical Provider can already own this logical grant.
        if (
            store.is_revoked("grant", grant.grant_id)
            or store.is_revoked("provider_authority", provider.record_id)
        ):
            raise AuthorityDenied("original saved execution authority was revoked")
        control.commit_provider_authority_bundle(provider_authorities=(provider,))
    elif (
        host_extension_trust is not None
        and existing == (host_extension_trust, None, None, None)
    ):
        control.commit_approval_bundle(
            approval,
            provider_authorities=(provider,),
            grants=(grant,),
        )
    elif existing != expected:
        raise AuthorityDenied("Pack catalog authority snapshot changed")

    return provider, grant


def _packvm_approval_provenance(
    *,
    caller_artifact_digest: str,
    target_pack_id: str,
    optional_pack_ids: set[str],
    pack_ids_by_artifact_digest: Mapping[str, set[str]],
    approval_roots_by_pack: Mapping[str, set[str]] | None = None,
) -> tuple[bool, str | None]:
    """Resolve one unambiguous optional-Pack approval source for a PackVM edge."""

    caller_pack_ids = pack_ids_by_artifact_digest.get(caller_artifact_digest, set())
    if len(caller_pack_ids) != 1:
        return False, None
    caller_pack_id = next(iter(caller_pack_ids))
    approval_pack_ids = {
        pack_id for pack_id in (target_pack_id, caller_pack_id) if pack_id in optional_pack_ids
    }
    if not approval_pack_ids:
        return True, None
    covering_roots: set[str] | None = None
    for pack_id in approval_pack_ids:
        roots = (
            {pack_id} if approval_roots_by_pack is None
            else set(approval_roots_by_pack.get(pack_id, ()))
        )
        covering_roots = roots if covering_roots is None else covering_roots & roots
    if not covering_roots or len(covering_roots) != 1:
        return False, None
    return True, next(iter(covering_roots))


def _optional_pack_approval_roots(
    catalog: Any, optional_pack_ids: set[str]
) -> dict[str, set[str]]:
    """Bind each optional member to its selected signed dependency roots.

    Pack control approves roots, not the effective closure's dependency-only
    members. Traverse the already verified catalog without inventing a new
    caller edge or choosing among overlapping approval roots.
    """
    dependencies = {
        pack_id: set(manifest["requirements"]["pack_dependencies"])
        for pack_id, manifest in catalog.packs.items()
    }
    if not optional_pack_ids.issubset(dependencies):
        raise AuthorityDenied("optional Pack dependency catalog is incomplete")
    dependency_ids = {
        dependency
        for pack_id in optional_pack_ids
        for dependency in dependencies[pack_id]
        if dependency in optional_pack_ids
    }
    roots = optional_pack_ids - dependency_ids
    coverage: dict[str, set[str]] = {pack_id: set() for pack_id in optional_pack_ids}
    for root in sorted(roots):
        pending = [root]
        visited: set[str] = set()
        while pending:
            pack_id = pending.pop()
            if pack_id in visited:
                continue
            visited.add(pack_id)
            if pack_id not in dependencies:
                raise AuthorityDenied("signed Pack dependency is unavailable")
            if pack_id in coverage:
                coverage[pack_id].add(root)
            pending.extend(dependencies[pack_id] - visited)
    return coverage


def _static_profile_pack_ids(
    catalog: Any,
    profile_id: str,
) -> frozenset[str]:
    """Return the canonical Profile closure before optional Pack additions."""

    definition = catalog.profiles.get(profile_id)
    if definition is None:
        raise AuthorityDenied("selected Profile is absent from the verified catalog")
    selected = [str(item["pack_id"]) for item in definition["packs"]]
    pending = list(selected)
    while pending:
        pack_id = pending.pop(0)
        manifest = catalog.packs.get(pack_id)
        if manifest is None:
            raise AuthorityDenied("selected Profile dependency is absent from the verified catalog")
        for dependency_id in manifest["requirements"]["pack_dependencies"]:
            dependency = str(dependency_id)
            if dependency not in selected:
                selected.append(dependency)
                pending.append(dependency)
    return frozenset(selected)


def _bridge_targets_by_outer_edge(
    edges: tuple[_CapturedPlanEdge, ...],
) -> dict[tuple[str, str, str, str, str, str], tuple[_CapturedPlanEdge, ...]]:
    """Derive Host continuation targets from signed Profile edges only.

    A PackVM may receive a bridge only to non-PackVM edges whose signed caller
    is that PackVM Function. The guest may name a Contract only when the Plan
    contains exactly one matching edge, or retain the legacy exact Contract
    and operation target. Provider names, product IDs, and operation-only maps
    cannot create a continuation capability.
    """

    result: dict[tuple[str, str, str, str, str, str], tuple[_CapturedPlanEdge, ...]] = {}
    for outer in edges:
        if outer.resolved_binding.variant.execution_kind is not ExecutionKind.PACK_VM:
            continue
        candidates = tuple(
            candidate
            for candidate in edges
            if candidate.caller.principal_id == outer.target.principal_id
            and candidate.resolved_binding.variant.execution_kind is not ExecutionKind.PACK_VM
            and candidate.binding["contract_id"] not in _CONTROL_CONTRACTS
        )
        if candidates:
            result[outer.key] = candidates
    return result


def _resolve_packvm_bridge_target(
    candidates: tuple[_CapturedPlanEdge, ...],
    target: object,
) -> tuple[_CapturedPlanEdge, dict[str, str]]:
    """Resolve a guest target only through one caller-bound captured Plan edge."""

    if (
        not isinstance(target, Mapping)
        or set(target) not in (
            {"contract_id"},
            {"contract_id", "operation_id"},
        )
        or not isinstance(target.get("contract_id"), str)
        or not target.get("contract_id")
    ):
        raise AuthorityDenied("PackVM capability bridge request is invalid")
    requested_operation = target.get("operation_id")
    if requested_operation is not None and (
        not isinstance(requested_operation, str) or not requested_operation
    ):
        raise AuthorityDenied("PackVM capability bridge request is invalid")
    matches = tuple(
        edge
        for edge in candidates
        if edge.resolved_binding.operation.contract_id == target.get("contract_id")
        and (
            requested_operation is None
            or edge.resolved_binding.operation.operation_id == requested_operation
        )
    )
    if len(matches) != 1:
        raise AuthorityDenied("PackVM capability bridge target is ambiguous")
    return matches[0], {key: str(value) for key, value in target.items()}


def _validate_packvm_bridge_continuation(
    continuation: object,
    *,
    operation_id: str,
    target: Mapping[str, str],
    request_digest: str,
) -> dict[str, Any]:
    """Validate a legacy or bounded multi-hop PackVM continuation.

    The Host independently binds every continuation to the captured outer
    operation, the Plan-resolved target, and the canonical request digest.
    Chain ordering and one-shot consumption are additionally enforced by the
    PackVM backend; this boundary still rejects malformed predecessor and
    state bindings before any nested Provider invocation occurs.
    """

    if not isinstance(continuation, Mapping):
        raise AuthorityDenied("PackVM capability bridge continuation is invalid")
    common = {
        "kind": "tobkiri.packvm.continuation.v1",
        "protocol": _PACKVM_BRIDGE_PROTOCOL,
        "version": 1,
        "operation_id": operation_id,
        "nonce": continuation.get("nonce"),
        "target": dict(target),
        "request_digest": request_digest,
    }
    legacy_fields = set(common)
    extended_fields = legacy_fields | {
        "hop",
        "max_hops",
        "previous_result_digest",
        "state",
        "state_digest",
    }
    nonce = continuation.get("nonce")
    if (
        not isinstance(nonce, str)
        or len(nonce) != 48
        or any(character not in "0123456789abcdef" for character in nonce)
        or any(continuation.get(key) != value for key, value in common.items())
    ):
        raise AuthorityDenied("PackVM capability bridge continuation is invalid")
    if set(continuation) == legacy_fields:
        return dict(continuation)
    if set(continuation) != extended_fields:
        raise AuthorityDenied("PackVM capability bridge continuation is invalid")

    hop = continuation.get("hop")
    max_hops = continuation.get("max_hops")
    predecessor = continuation.get("previous_result_digest")
    state = continuation.get("state")
    state_digest = continuation.get("state_digest")

    def valid_digest(value: object) -> bool:
        return (
            isinstance(value, str)
            and len(value) == 71
            and value.startswith("sha256:")
            and all(character in "0123456789abcdef" for character in value[7:])
        )

    try:
        state_bytes = canonical_json(dict(state)) if isinstance(state, Mapping) else ""
        expected_state_digest = (
            canonical_digest(dict(state)) if isinstance(state, Mapping) else None
        )
    except Exception as error:
        raise AuthorityDenied(
            "PackVM capability bridge continuation is invalid"
        ) from error
    if (
        type(hop) is not int
        or type(max_hops) is not int
        or not 1 <= max_hops <= _PACKVM_BRIDGE_MAX_HOPS
        or not 0 <= hop < max_hops
        or (hop == 0 and predecessor is not None)
        or (hop > 0 and not valid_digest(predecessor))
        or not isinstance(state, Mapping)
        or len(state_bytes) > _PACKVM_BRIDGE_MAX_REQUEST_BYTES
        or not valid_digest(state_digest)
        or state_digest != expected_state_digest
    ):
        raise AuthorityDenied("PackVM capability bridge continuation is invalid")
    return dict(continuation)


def _interactive_effect_coordinator_factory(
    factories: tuple[tuple[str, tuple[ResolvedOperationBinding, ...], Any, str], ...],
) -> tuple[str, tuple[ResolvedOperationBinding, ...], Any, str] | None:
    """Return the one exact coordinator Factory or reject a widened capture."""

    selected = tuple(
        item
        for item in factories
        if getattr(item[2], "requires_interactive_effect_port", False) is True
    )
    if len(selected) > 1:
        raise AuthorityDenied("interactive effect coordinator is ambiguous")
    if not selected:
        return None
    coordinator = selected[0]
    bindings = coordinator[1]
    if (
        len(bindings) != 1
        or coordinator[0] != bindings[0].function.function_id
        or bindings[0].operation.contract_id != INTERACTIVE_EFFECT_COORDINATOR_CONTRACT_ID
        or bindings[0].operation.operation_id != INTERACTIVE_EFFECT_COORDINATOR_OPERATION_ID
    ):
        raise AuthorityDenied("interactive effect coordinator binding is invalid")
    return coordinator


def _captured_interactive_effect_routes(
    edges: tuple[_CapturedPlanEdge, ...],
    *,
    coordinator_principal: OpaqueAuthorityRef,
    dynamic_domain_ids: Mapping[tuple[str, str, str], str],
) -> tuple[CapturedInteractiveEffectRoute, ...]:
    """Build finite prepare/execute pairs from signed Profile edges only."""

    routes: list[CapturedInteractiveEffectRoute] = []
    for spec in INTERACTIVE_EFFECT_SPECS.values():
        prepare_edges = tuple(
            edge
            for edge in edges
            if edge.caller.principal_id == coordinator_principal.value
            and edge.resolved_binding.operation.contract_id == spec.prepare_contract_id
            and edge.resolved_binding.operation.operation_id == spec.prepare_operation_id
        )
        execute_edges = tuple(
            edge
            for edge in edges
            if edge.caller.principal_id == coordinator_principal.value
            and edge.resolved_binding.operation.contract_id == spec.execute_contract_id
            and edge.resolved_binding.operation.operation_id == spec.execute_operation_id
        )
        if not prepare_edges and not execute_edges:
            continue
        if len(prepare_edges) != 1 or len(execute_edges) != 1:
            raise AuthorityDenied("interactive effect route is ambiguous")
        prepare_edge = prepare_edges[0]
        execute_edge = execute_edges[0]
        if (
            prepare_edge.authority_mode != "profile_grant"
            or execute_edge.authority_mode != "interactive_only"
            or execute_edge.resolved_binding.artifact.package_kind is not PackageKind.HOST_EXTENSION
            or execute_edge.resolved_binding.variant.execution_kind
            is not ExecutionKind.HOST_EXTENSION
        ):
            raise AuthorityDenied("interactive effect route authority is invalid")
        execute_key = (
            execute_edge.resolved_binding.operation.contract_id,
            execute_edge.resolved_binding.operation.operation_id,
            execute_edge.target.principal_id,
        )
        if execute_key not in dynamic_domain_ids:
            raise AuthorityDenied("interactive effect target domain is unavailable")
        routes.append(
            CapturedInteractiveEffectRoute(
                spec=spec,
                coordinator_principal=coordinator_principal,
                execute_target_principal=OpaqueAuthorityRef(execute_edge.target.principal_id),
                execute_ceiling=execute_edge.ceilings.caller_effect,
            )
        )
    if not routes:
        raise AuthorityDenied("interactive effect routes are unavailable")
    return tuple(routes)


def _nested_host_provider_session_id(envelope: Any) -> str:
    """Derive a stable Host session for a Provider's nested contract calls.

    The outer request ID intentionally does not participate: a panel performs
    prepare, status, and resume as separate HTTP requests, but the durable
    presentation owner must remain the same authenticated panel session.  The
    caller session and Provider target are Host-generated envelope fields.
    """

    context = getattr(envelope, "context", None)
    target = getattr(envelope, "target_principal", None)
    caller_session_id = getattr(context, "caller_session_id", None)
    target_principal_id = getattr(target, "value", None)
    profile_id = getattr(context, "profile_id", None)
    activation_id = getattr(context, "activation_id", None)
    plan_digest = getattr(context, "plan_digest", None)
    return _nested_host_provider_session_id_for(
        caller_session_id=caller_session_id,
        target_principal_id=target_principal_id,
        profile_id=profile_id,
        activation_id=activation_id,
        plan_digest=plan_digest,
    )


def _nested_host_provider_session_id_for(
    *,
    caller_session_id: object,
    target_principal_id: object,
    profile_id: object,
    activation_id: object,
    plan_digest: object,
) -> str:
    """Derive one stable nested session solely from Host-authenticated fields."""

    if (
        not isinstance(caller_session_id, str)
        or not caller_session_id
        or not isinstance(target_principal_id, str)
        or not target_principal_id
        or not isinstance(profile_id, str)
        or not isinstance(activation_id, str)
        or not isinstance(plan_digest, str)
    ):
        raise AuthorityDenied("nested Host Provider session is unavailable")
    return "session.host-provider." + canonical_digest(
        {
            "caller_session_id": caller_session_id,
            "provider_principal_id": target_principal_id,
            "profile_id": profile_id,
            "activation_id": activation_id,
            "plan_digest": plan_digest,
        }
    ).removeprefix("sha256:")


def _recover_interactive_effect_controller(controller: PendingEffectController) -> None:
    """Converge crash-interrupted pending effects before exposing the port."""

    try:
        controller.recover()
    except Exception as error:
        raise AuthorityDenied("interactive effect recovery is unavailable") from error


def _provider_unavailable_bridge_result(
    error: BaseException | None = None,
) -> dict[str, Any]:
    """Return the bounded error projection allowed across the guest boundary."""

    del error
    return {
        "status": "error",
        "error": {
            "code": "PROVIDER_UNAVAILABLE",
            "message": "The verified AI capability is unavailable.",
        },
    }


def capture_production_dispatch(
    active: Any,
    *,
    bundle_root: Path,
    ecosystem_root: Path,
    authority_store: AuthorityStore,
    backends: BackendRegistry | None = None,
    target_backend_digests: Mapping[str, str] | None = None,
    packvm_provisioner: Any | None = None,
    packvm_readiness_reader: Callable[[], Mapping[str, Any]] | None = None,
    http_contract_bindings: tuple[Any, ...] = (),
    activation_snapshot_loader: ActivationSnapshotLoader | None = None,
    runtime_surface_factory: RuntimeSurfaceFactory | None = None,
    capability_binding_snapshot_factory: CapabilityBindingSnapshotFactory | None = None,
    capability_binding_selector: CapabilityBindingSelector | None = None,
    credential_store_factory: CredentialMaterialStoreFactory | None = None,
    generation_budget_template: NativeGenerationBudgetTemplate | None = None,
    native_provider_prepare_planner: NativeProviderPreparePlanner | None = None,
    acceptance_receipts: AcceptanceReceiptPort | None = None,
    chat_continuation_approve: Callable[..., Mapping[str, Any]] | None = None,
    chat_continuation_resume: Callable[..., Mapping[str, Any]] | None = None,
    authority_approval_window_open: (
        Callable[[str], Mapping[str, Any]] | None
    ) = None,
    capture_native_ui_preferences: NativeUiPreferencesTransport | None = None,
    capture_native_ui_model_state: NativeUiModelStateTransport | None = None,
    panel_auth_manager: PanelAuthManager | None = None,
    model_search: (
        Callable[
            [
                Mapping[str, Any],
                list[Mapping[str, Any]],
                list[Mapping[str, Any]],
                Mapping[str, Any],
            ],
            Mapping[str, Any],
        ]
        | None
    ) = None,
) -> V4DispatchSession:
    """Capture ProductionRuntimeV4 and its RequestBroker from verified records."""

    from ..native_provider_prepare_ipc import (
        AI_PIPELINE_FAILOVER_INPUT_FIELDS,
        AI_PIPELINE_PREPARE_REQUIRED_FIELDS,
        AI_ROUTING_MINIMUM_MEMORY,
        AI_TOOL_INTENTS_INPUT_FIELDS,
        AI_USAGE_COST_INPUT_FIELDS,
        APPLICATION_PRESENTATION_MINIMUM_MEMORY,
        CONVERSATION_APPEND_MINIMUM_MEMORY,
        CONVERSATION_COMPLETE_HEALTH_ROLE,
        CONVERSATION_COMPLETE_MINIMUM_MEMORY,
        CONVERSATION_CONFIRMATION_MINIMUM_MEMORY,
        CONVERSATION_GET_MAX_ID_CHARS,
        CONVERSATION_GET_MINIMUM_MEMORY,
        GATEWAY_PROVIDER_HEALTH_ROLES,
        GATEWAY_PROVIDER_SNAPSHOT_ROLES,
        MODEL_RESOLVE_MINIMUM_MEMORY,
        PROVIDER_SNAPSHOT_MINIMUM_MEMORY,
        REVIEWER_HEALTH_ROLES,
        WORKFLOW_PROVIDER_HEALTH_ROLES,
        WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES,
        SAVED_INPUT_MINIMUM_MEMORY,
        SAVED_CALCULATOR_MINIMUM_MEMORY,
        SAVED_RECEIPT_MAX_ID_CHARS,
        SAVED_RECEIPT_MINIMUM_MEMORY,
        SAVED_ORCHESTRATION_MINIMUM_MEMORY,
        SAVED_LOCAL_CHAT_MAX_INPUT_BYTES,
        SAVED_LOCAL_CHAT_MINIMUM_MEMORY,
        SAVED_TURN_READ_MINIMUM_MEMORY,
        SAVED_TURN_SETTLEMENT_MINIMUM_MEMORY,
        SAVED_TURN_START_MINIMUM_MEMORY,
        SHELL_POLICY_MINIMUM_MEMORY,
        AiPipelineStep,
        ApplicationPresentationRole,
        ConversationAppendCaller,
        ConversationGetCaller,
        ConversationCompletePhase,
        ModelResolveRole,
        ModelAccessProviderSnapshotRole,
        NativeAiRoutingFailure,
        NativeAiRoutingRequest,
        NativeApplicationPresentationRequest,
        NativeShellPolicyRequest,
        NativeConversationAppendFailure,
        NativeConversationAppendPublicationUnconfirmed,
        NativeConversationAppendRequest,
        NativeConversationCompleteRequest,
        NativeConversationConfirmationFailure,
        NativeConversationConfirmationPublicationUnconfirmed,
        NativeConversationConfirmationRequest,
        NativeConversationGetFailure,
        NativeConversationGetRequest,
        NativeConversationListRequest,
        NativeModelResolveFailure,
        NativeModelResolveRequest,
        NativeModelSaveFailure,
        NativeModelSavePublicationUnconfirmed,
        NativeModelSaveRequest,
        NativeModelSettingsRequest,
        NativeProviderRemotePublicationRequest,
        NativeProviderRemotePublicationFailure,
        NativeProviderRemotePublicationUnsupported,
        NativeProviderRemotePublicationUnconfirmed,
        NativeModelAccessEffectValidationRequest,
        NativeProviderPrepareUnavailable,
        NativeProviderPublicPrepareFailure,
        NativeProviderSnapshotRequest,
        NativeSavedCalculatorEvaluationRequest,
        NativeSavedCalculatorValidationRequest,
        SavedCalculatorCaller,
        ProjectedProviderSnapshotRole,
        ProviderSnapshotRole,
        ReviewerHealthRole,
        WorkflowProviderHealthRole,
        WorkflowProviderSnapshotRole,
        WorkflowSnapshotEntry,
        NativeSavedInputFailure,
        NativeSavedInputRequest,
        NativeCalendarSourceBinding,
        NativeScheduledSourceLedgerRequest,
        NativeSavedReceiptFailure,
        NativeSavedReceiptRequest,
        NativeSavedOrchestrationRequest,
        NativeSavedLocalChatFailure,
        NativeSavedLocalChatRequest,
        SAVED_TURN_CANCELLATION_MINIMUM_MEMORY,
        NativeGuidanceStopRequest,
        NativeSavedTurnCancellationFailure,
        NativeSavedTurnCancellationPublicationUnconfirmed,
        NativeSavedTurnCancellationRequest,
        NativeSavedTurnReadFailure,
        NativeSavedTurnReadRequest,
        NativeSavedTurnSettlementFailure,
        NativeSavedTurnSettlementPublicationUnconfirmed,
        NativeSavedTurnSettlementRequest,
        NativeSavedTurnStartFailure,
        NativeSavedTurnStartRequest,
        NativeJobDispatchStatusFinal,
        NativeJobDispatchStatusRequest,
        NativeWorkflowMessagesRequest,
        SavedReceiptCaller,
        SavedTurnOrigin,
        SavedTurnStartAction,
        SavedTurnStartCaller,
        ScheduledSourceLedgerOperation,
        capture_launcher_ai_gateway_policy_projector,
        capture_launcher_ai_gateway_quote_result_projector,
        capture_launcher_ai_gateway_reviewer_generate_result_projector,
        capture_launcher_ai_gateway_reviewer_quote_result_projector,
        capture_launcher_ai_gateway_result_projector,
        capture_launcher_ai_pipeline_evaluator,
        capture_launcher_ai_routing_evaluator,
        capture_launcher_ai_stream_result_normalizer,
        capture_launcher_ai_tool_intents_normalizer,
        capture_launcher_ai_usage_cost_calculator,
        capture_launcher_application_presentation,
        capture_launcher_calendar_saved_orchestration_step,
        capture_launcher_calendar_status_saved_orchestration_step,
        capture_launcher_calendar_turn_start_writer,
        capture_launcher_calendar_status_turn_start_writer,
        capture_launcher_conversation_append_writer,
        capture_launcher_conversation_complete,
        capture_launcher_conversation_confirmation_writer,
        capture_launcher_conversation_get_reader,
        capture_launcher_guidance_stop_writer,
        capture_launcher_job_dispatch_status,
        capture_launcher_manual_calendar_saved_orchestration_step,
        capture_launcher_manual_calendar_turn_start_writer,
        capture_launcher_model_resolve_reader,
        capture_launcher_mcp_gateway,
        capture_launcher_media_file_read,
        capture_launcher_media_file_stat,
        capture_launcher_file_list,
        capture_launcher_file_read,
        capture_launcher_file_search,
        capture_launcher_media_inspect,
        capture_launcher_model_save_writer,
        capture_launcher_model_settings_reader,
        capture_launcher_provider_remote_publication,
        capture_launcher_provider_model_access_publication,
        capture_launcher_conversation_title_writer,
        NativeConversationTitleRequest,
        NativeConversationTitleFailure,
        NativeConversationTitleUnsupported,
        NativeConversationTitleUnconfirmed,
        capture_launcher_model_access_effect_validator,
        capture_launcher_ui_preferences_transport,
        capture_launcher_ui_settings_view_transports,
        capture_launcher_ui_model_state_transport,
        capture_launcher_provider_prepare_planner,
        capture_launcher_provider_snapshot_reader,
        capture_launcher_saved_calculator_settler,
        capture_launcher_saved_calculator_wasm,
        capture_launcher_side_chat_calculator,
        capture_launcher_calendar_calculator,
        capture_launcher_incoming_calendar_calculator,
        capture_launcher_incoming_ordinary_calculator,
        capture_launcher_saved_input_writer,
        capture_launcher_saved_receipt_reader,
        capture_launcher_saved_orchestration_step,
        capture_launcher_saved_local_chat_executor,
        capture_launcher_saved_turn_cancellation_writer,
        capture_launcher_saved_turn_reader,
        capture_launcher_saved_turn_settlement_writer,
        capture_launcher_saved_turn_start_writer,
        capture_launcher_shell_policy,
        capture_launcher_scheduled_source_ledger,
        capture_launcher_side_chat_conversation_append_writer,
        capture_launcher_side_chat_turn_start_writer,
        capture_launcher_workflow_messages,
        is_canonical_model_resolve_identifier,
        project_model_access_catalog_pages,
        is_native_saved_turn_read_identifier,
        is_native_saved_turn_start_identifier,
    )
    from ..provider_prepare_native_v4 import (
        MINIMUM_PREPARE_MEMORY,
        NativeProviderRegistryRequiresLegacyRead,
        current_provider_prepare_http_scope,
        invoke_native_provider_commit,
    )
    from tobkiri_host.native_shell_policy import (
        SHELL_EXECUTE_CALLER_ARTIFACT,
        SHELL_EXECUTE_CALLER_CONTRACT_REVISION,
        SHELL_EXECUTE_CALLER_IMPLEMENTATION,
        SHELL_EXECUTE_CONTRACT,
        SHELL_POLICY_ARTIFACT,
        SHELL_POLICY_CALLERS,
        SHELL_POLICY_CONTRACT_REVISION,
        SHELL_POLICY_FUNCTION,
        SHELL_POLICY_IMPLEMENTATION,
        SHELL_POLICY_OPERATION,
        NativeShellPolicyBackend,
    )
    from tobkiri_host.native_mcp_gateway import (
        MCP_EXECUTOR_ARTIFACT,
        MCP_EXECUTOR_FUNCTION,
        MCP_EXECUTOR_IMPLEMENTATION,
        MCP_EXECUTOR_OPERATION,
        MCP_EXECUTOR_REVISION,
        MCP_GATEWAY_ARTIFACT,
        MCP_GATEWAY_FUNCTION,
        MCP_GATEWAY_IMPLEMENTATION,
        MCP_GATEWAY_OPERATION,
        MCP_GATEWAY_PACK,
        MCP_GATEWAY_REVISION,
        MCP_HOST_ARTIFACT,
        MCP_HOST_FUNCTION,
        MCP_HOST_IMPLEMENTATION,
        MCP_HOST_OPERATION,
        MCP_HOST_OUTCOME_LIMIT,
        MCP_HOST_PACK,
        MCP_HOST_REVISION,
        NativeMcpGatewayBackend,
        run_mcp_gateway,
    )
    from tobkiri_host.native_media_inspect import (
        FILE_FUNCTION as MEDIA_FILE_FUNCTION,
        FILE_LIST_SNAPSHOTS_RELEASE as MEDIA_FILE_LIST_SNAPSHOTS_RELEASE,
        FILE_NATIVE_WORKSPACE_RELEASES as MEDIA_FILE_NATIVE_WORKSPACE_RELEASES,
        FILE_OPERATION as MEDIA_FILE_OPERATION,
        FILE_PACK as MEDIA_FILE_PACK,
        FILE_RAW_READ_RELEASE as MEDIA_FILE_RAW_READ_RELEASE,
        FILE_RELEASES as MEDIA_FILE_RELEASES,
        FILE_REVISION as MEDIA_FILE_REVISION,
        FILE_STAT_RELEASE as MEDIA_FILE_STAT_RELEASE,
        MEDIA_ARTIFACT,
        MEDIA_DOCUMENT_MAX_BYTES,
        MEDIA_FUNCTION,
        MEDIA_IMPLEMENTATION,
        MEDIA_OPERATION,
        MEDIA_PACK,
        MEDIA_REVISION,
        WORKSPACE_ARTIFACT as MEDIA_WORKSPACE_ARTIFACT,
        WORKSPACE_FUNCTION as MEDIA_WORKSPACE_FUNCTION,
        WORKSPACE_IMPLEMENTATION as MEDIA_WORKSPACE_IMPLEMENTATION,
        WORKSPACE_OPERATION as MEDIA_WORKSPACE_OPERATION,
        WORKSPACE_PACK as MEDIA_WORKSPACE_PACK,
        WORKSPACE_REVISION as MEDIA_WORKSPACE_REVISION,
        NativeMediaInspectBackend,
        bind_native_media_file_effect,
        run_media_inspect,
    )
    from tobkiri_host.native_wasm_invocation import NativeWasmInvocationBackend

    if capture_native_ui_preferences is None:
        capture_native_ui_preferences = capture_launcher_ui_preferences_transport()

    if capture_native_ui_model_state is None:
        capture_native_ui_model_state = capture_launcher_ui_model_state_transport()

    launcher_provider_prepare = native_provider_prepare_planner is None
    if launcher_provider_prepare:
        native_provider_prepare_planner = capture_launcher_provider_prepare_planner()
    native_conversation_title_writer = capture_launcher_conversation_title_writer()
    native_model_settings_reader = capture_launcher_model_settings_reader()
    native_provider_remote_publication = (
        capture_launcher_provider_remote_publication()
    )
    from core_runtime.provider_model_access_publication_v4 import (
        ModelAccessPublicationCustody,
    )

    model_access_publication_transport = (
        capture_launcher_provider_model_access_publication()
    )
    native_model_access_publication = (
        ModelAccessPublicationCustody(model_access_publication_transport)
        if model_access_publication_transport is not None else None
    )
    native_model_access_effect_validator = (
        capture_launcher_model_access_effect_validator()
    )
    native_ui_settings_view = capture_launcher_ui_settings_view_transports()
    native_provider_snapshot_reader = capture_launcher_provider_snapshot_reader()
    native_model_save_writer = capture_launcher_model_save_writer()
    native_conversation_get_reader = capture_launcher_conversation_get_reader()
    native_conversation_list_supported = (
        getattr(native_conversation_get_reader, "supports_list", False) is True
    )
    linked_parent_reads = (
        getattr(native_conversation_get_reader, "supports_linked_parent", False) is True
    )
    linked_parent_rechecks = (
        linked_parent_reads
        and getattr(native_conversation_get_reader, "supports_linked_recheck", False) is True
    )
    native_model_resolve_reader = capture_launcher_model_resolve_reader()
    native_ai_routing_evaluator = capture_launcher_ai_routing_evaluator()
    native_ai_pipeline_evaluator = capture_launcher_ai_pipeline_evaluator()
    native_ai_gateway_result_projector = capture_launcher_ai_gateway_result_projector()
    native_ai_gateway_quote_result_projector = (
        capture_launcher_ai_gateway_quote_result_projector()
    )
    native_ai_gateway_reviewer_quote_result_projector = (
        capture_launcher_ai_gateway_reviewer_quote_result_projector()
    )
    native_ai_gateway_reviewer_generate_result_projector = (
        capture_launcher_ai_gateway_reviewer_generate_result_projector()
    )
    native_ai_gateway_policy_projector = capture_launcher_ai_gateway_policy_projector()
    native_ai_stream_result_normalizer = capture_launcher_ai_stream_result_normalizer()
    native_ai_tool_intents_normalizer = capture_launcher_ai_tool_intents_normalizer()
    native_ai_usage_cost_calculator = capture_launcher_ai_usage_cost_calculator()
    native_confirmation_writer = capture_launcher_conversation_confirmation_writer()
    native_append_writers: dict[
        ConversationAppendCaller,
        Callable[[NativeConversationAppendRequest], Mapping[str, Any]] | None,
    ] = {
        "saved-turn": capture_launcher_conversation_append_writer(),
        "side-chat": capture_launcher_side_chat_conversation_append_writer(),
    }
    native_saved_input_writer = capture_launcher_saved_input_writer()
    native_saved_calculator_settler = capture_launcher_saved_calculator_settler()
    native_saved_calculator_wasm = capture_launcher_saved_calculator_wasm()
    native_side_chat_calculator = capture_launcher_side_chat_calculator()
    native_calendar_calculators: dict[CalendarSavedCaller, bool] = {
        "calendar": capture_launcher_calendar_calculator(),
        "calendar-manual": capture_launcher_calendar_calculator("calendar-manual"),
        "calendar-status": capture_launcher_calendar_calculator("calendar-status"),
    }
    native_incoming_ordinary_calculator = (
        capture_launcher_incoming_ordinary_calculator()
    )
    incoming_calendar_roles: dict[CalendarSavedCaller, SavedCalculatorCaller] = {}
    if capture_launcher_incoming_calendar_calculator():
        incoming_calendar_roles["calendar"] = "incoming-calendar"
    if capture_launcher_incoming_calendar_calculator("calendar-manual"):
        incoming_calendar_roles["calendar-manual"] = "incoming-calendar-manual"
    native_job_dispatch_status = capture_launcher_job_dispatch_status()
    calendar_saved_input_writers: dict[
        CalendarSavedCaller, Callable[[NativeSavedInputRequest], Mapping[str, Any]] | None,
    ] = {
        "calendar": capture_launcher_saved_input_writer(caller="calendar"),
        "calendar-manual": capture_launcher_saved_input_writer(caller="calendar-manual"),
        "calendar-status": capture_launcher_saved_input_writer(caller="calendar-status"),
    }
    calendar_ledger_ports = {
        caller: capture_launcher_scheduled_source_ledger(caller)
        for caller in calendar_saved_input_writers
    }
    native_saved_receipt_reader = capture_launcher_saved_receipt_reader()
    native_saved_step = capture_launcher_saved_orchestration_step()
    native_calendar_saved_launchers: dict[
        CalendarSavedCaller,
        tuple[
            Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None, str,
        ],
    ] = {
        "calendar": (
            capture_launcher_calendar_saved_orchestration_step(),
            "TOBKIRI_NATIVE_CALENDAR_SAVED_ORCHESTRATION_MANIFEST",
        ),
        "calendar-manual": (
            capture_launcher_manual_calendar_saved_orchestration_step(),
            "TOBKIRI_NATIVE_CALENDAR_MANUAL_SAVED_ORCHESTRATION_MANIFEST",
        ),
        "calendar-status": (
            capture_launcher_calendar_status_saved_orchestration_step(),
            "TOBKIRI_NATIVE_CALENDAR_STATUS_SAVED_ORCHESTRATION_MANIFEST",
        ),
    }
    native_presentation = capture_launcher_application_presentation()
    native_shell_policy_port = capture_launcher_shell_policy()
    native_mcp_gateway_port = capture_launcher_mcp_gateway()
    native_media_inspect_port = capture_launcher_media_inspect()
    native_media_file_read_port = capture_launcher_media_file_read()
    native_media_file_stat_port = capture_launcher_media_file_stat()
    native_file_list_port = capture_launcher_file_list()
    native_file_read_port = capture_launcher_file_read()
    native_file_search_port = capture_launcher_file_search()
    native_conversation_port = capture_launcher_conversation_complete()
    native_workflow_messages_port = capture_launcher_workflow_messages()
    native_saved_local_chat = capture_launcher_saved_local_chat_executor()
    native_saved_manifest = os.environ.get("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST")
    native_saved_messages_manifest = os.environ.get(
        "TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MESSAGES_MANIFEST",
    )
    if native_saved_step is not None and native_saved_manifest is not None:
        require_digest(native_saved_manifest, "admitted Saved Orchestration manifest")
    native_calendar_saved_manifests: dict[CalendarSavedCaller, str] = {}
    for calendar_caller, launcher in native_calendar_saved_launchers.items():
        step, manifest_variable = launcher
        manifest = os.environ.get(manifest_variable)
        if step is not None and manifest is not None:
            require_digest(manifest, "admitted Calendar orchestration manifest")
            native_calendar_saved_manifests[calendar_caller] = manifest
    native_saved_turn_reader = capture_launcher_saved_turn_reader()
    native_saved_turn_cancellation_writer = capture_launcher_saved_turn_cancellation_writer()
    native_guidance_stop_writer = capture_launcher_guidance_stop_writer()
    native_saved_turn_settlement_writer = capture_launcher_saved_turn_settlement_writer()
    native_turn_start_writers: dict[
        SavedTurnStartCaller,
        Callable[[NativeSavedTurnStartRequest], Mapping[str, Any]] | None,
    ] = {
        "saved-turn": capture_launcher_saved_turn_start_writer(),
        "side-chat": capture_launcher_side_chat_turn_start_writer(),
        "calendar": capture_launcher_calendar_turn_start_writer(),
        "calendar-manual": capture_launcher_manual_calendar_turn_start_writer(),
        "calendar-status": capture_launcher_calendar_status_turn_start_writer(),
    }

    authority_path = authority_store.path.resolve()
    if authority_path.name != "v4.sqlite3" or authority_path.parent.name != "authority":
        raise AuthorityDenied("Authority store path is not canonical")
    authority_user_data = authority_path.parent.parent
    profile_id = str(active.resolved.profile["profile_id"])
    generation_budget_template = owner_startup_generation_budget_template(
        generation_budget_template
    )
    if (generation_budget_template is not None
            and generation_budget_template.profile_id != profile_id):
        raise AuthorityDenied("Host generation budget Profile binding is invalid")
    authority_workspace = authority_user_data / "workspaces" / profile_id
    try:
        catalog = _host_profile_catalog(
            bundle_root,
            authority_user_data=authority_user_data,
        )
        if activation_snapshot_loader is None:
            raise AuthorityDenied("Profile activation loader is unavailable")
        persisted_active: Any = activation_snapshot_loader(
            active=active,
            workspace=authority_workspace,
            profile_id=profile_id,
            authority_store=authority_store,
            catalog=catalog,
        )
    except Exception as exc:
        raise AuthorityDenied(
            "Authority store is not bound to the captured Profile activation"
        ) from exc
    if (
        dict(persisted_active.activation) != dict(active.activation)
        or dict(persisted_active.resolved.profile) != dict(active.resolved.profile)
        or dict(persisted_active.resolved.lock) != dict(active.resolved.lock)
        or dict(persisted_active.resolved.plan) != dict(active.resolved.plan)
    ):
        raise AuthorityDenied("Authority store is not bound to the captured Profile activation")
    active = persisted_active
    from .external_profile_catalog import catalog_for_verified_active_profile
    from ..retained_bundled_context_v4 import (
        retained_origin_for_verified_active_profile,
    )

    retained_origin = retained_origin_for_verified_active_profile(
        active, user_data_root=authority_user_data
    )
    if retained_origin is None:
        from .profile_capture import baseline_origin_for_verified_active_profile

        retained_origin = baseline_origin_for_verified_active_profile(
            active, user_data_root=authority_user_data,
        )
    if retained_origin is None:
        catalog = catalog_for_verified_active_profile(
            catalog, active, user_data=authority_user_data,
        )
    else:
        catalog = catalog_for_verified_active_profile(
            catalog,
            active,
            user_data=authority_user_data,
            retained_bundled_origin=retained_origin,
        )
    activation_suffix = str(active.activation["fencing_token"])

    profile = active.resolved.profile
    lock = active.resolved.lock
    plan = active.resolved.plan
    shell_id = str(profile["shell"]["pack_id"])
    shell = _shell_artifact(
        catalog,
        shell_id,
        profile["shell"],
    )
    principals_by_function: dict[str, tuple[FunctionPrincipal, ...]] = {}
    for function in shell.functions:
        function_principals: list[FunctionPrincipal] = []
        for operation in function.operations:
            principal = FunctionPrincipal(
                shell.digest,
                function.implementation_digest,
                function.function_id,
                operation.revision_digest,
                operation.operation_id,
            )
            function_principals.append(principal)
        principals_by_function[function.function_id] = tuple(function_principals)
    shell_principal_ids = frozenset(
        principal.principal_id
        for principals in principals_by_function.values()
        for principal in principals
    )
    for binding in plan["bindings"]:
        principal = FunctionPrincipal.from_dict(binding["function_principal"])
        existing = list(principals_by_function.get(principal.function_id, ()))
        if principal not in existing:
            existing.append(principal)
        principals_by_function[principal.function_id] = tuple(existing)

    # A signed edge names only the caller Function; every admitted Operation
    # of that Function is one exact caller principal.  Functions that never
    # appear as a binding target still have digest-pinned declarations in the
    # admitted manifests, which keep their outgoing Profile edges deniable but
    # representable.  A caller Function with no admitted declaration at all
    # stays denied rather than masked or selected arbitrarily.
    admitted_pack_ids = {
        str(item["identity"]) for item in lock["effective_set"]
    }
    admitted_pack_ids.update(
        str(item["pack_id"]) for item in plan["bindings"]
    )
    admitted_pack_ids.add(shell_id)
    manifest_callers = _manifest_caller_principals(
        catalog, admitted_pack_ids,
        expected_artifact_digests={str(item["identity"]): str(item["artifact_digest"]) for item in lock["effective_set"]},
    )
    edge_caller_function_ids = {
        str(edge["caller_function_id"]) for edge in profile["requested_edges"]
    }
    for function_id in sorted(edge_caller_function_ids):
        existing = list(principals_by_function.get(function_id, ()))
        by_operation = {item.operation_id: item for item in existing}
        for declared in manifest_callers.get(function_id, ()):
            previous = by_operation.get(declared.operation_id)
            if previous is None:
                existing.append(declared)
                continue
            if previous != declared:
                raise AuthorityDenied(
                    "Profile edge caller declaration conflicts with the "
                    "signed ResolvedPlan"
                )
        principals_by_function[function_id] = tuple(existing)

    # Dispatch must follow the persisted immutable Profile, including exact
    # operation edges contributed by an enabled/approved optional Pack.
    edges = profile["requested_edges"]
    binding_by_edge: dict[tuple[str, str, str], Mapping[str, Any]] = {}
    for item in plan["bindings"]:
        binding_key = (
            str(item["caller_function_id"]),
            str(item["contract_id"]),
            str(item["operation_id"]),
        )
        if binding_key in binding_by_edge:
            raise AuthorityDenied("ResolvedPlan contains a duplicate operation edge")
        binding_by_edge[binding_key] = item

    profile_id = str(profile["profile_id"])
    activation_id = str(active.activation["activation_id"])
    ceilings: dict[tuple[str, ...], AuthorityCeilings] = {}
    edge_specs: list[
        tuple[
            Mapping[str, Any],
            Mapping[str, Any],
            FunctionPrincipal,
            FunctionPrincipal,
            AuthorityCeilings,
            tuple[str, str, str, str, str, str],
            str,
        ]
    ] = []
    seen_binding_edges: set[tuple[str, str, str]] = set()
    for edge in edges:
        binding_key = (
            str(edge["caller_function_id"]),
            str(edge["contract_id"]),
            str(edge["operation_id"]),
        )
        binding = binding_by_edge.get(binding_key)
        if binding is None:
            raise AuthorityDenied("Profile edge is absent from the signed ResolvedPlan")
        seen_binding_edges.add(binding_key)
        callers = principals_by_function.get(binding_key[0], ())
        if not callers:
            raise AuthorityDenied(
                "Profile edge caller Function is not declared by the "
                "admitted inventory"
            )
        target = FunctionPrincipal.from_dict(binding["function_principal"])
        if str(edge["target_provider_id"]) != target.function_id:
            raise AuthorityDenied("Profile edge target differs from its ResolvedPlan binding")
        scope = _committed_operation_scope(edge, target)
        if binding["requested_scope_digest"] != canonical_digest(scope.to_dict()):
            raise AuthorityDenied("ResolvedPlan requested scope binding changed")
        authority_mode = _requested_edge_authority_mode(edge, binding)
        axis_ceilings = _authority_ceilings_for_edge(edge, target)
        for caller in callers:
            authority_key = (
                profile_id,
                activation_id,
                caller.principal_id,
                target.principal_id,
                str(edge["contract_id"]),
                str(edge["operation_id"]),
            )
            if authority_key in ceilings and ceilings[authority_key] != axis_ceilings:
                raise AuthorityDenied("Profile edge authority is duplicated")
            ceilings[authority_key] = axis_ceilings
            edge_specs.append(
                (
                    edge,
                    binding,
                    caller,
                    target,
                    axis_ceilings,
                    authority_key,
                    authority_mode,
                )
            )
    if set(binding_by_edge) != seen_binding_edges:
        raise AuthorityDenied("ResolvedPlan contains an edge outside the active Profile")

    binding_pack_ids = {str(item["pack_id"]) for item in plan["bindings"]}
    from .profile_capture import runtime_user_data_scope

    retained_root_options = (
        {"origin": retained_origin} if retained_origin is not None else {}
    )
    from ..bundled_host_baseline_v4 import bundled_host_baseline_read

    baseline_scope = (
        bundled_host_baseline_read(retained_origin, bundle_root=bundle_root)
        if retained_origin is not None else nullcontext()
    )
    with runtime_user_data_scope(authority_user_data), baseline_scope:
        pack_roots = resolve_admitted_pack_roots(
            tuple(sorted(binding_pack_ids)),
            ecosystem_root,
            artifact_pins={
                str(row["identity"]): str(row["artifact_digest"])
                for row in lock["effective_set"]
            },
            **retained_root_options,
        )
    captured_pack_root_identities = _pack_root_identities(pack_roots)
    from ..captured_ui_asset_delegation_v4 import CapturedAssetOnlyUIPacks

    # UI-only captures are not Function roots or Broker principals.
    ui_asset_packs = CapturedAssetOnlyUIPacks(
        artifact_pins={
            str(row["identity"]): str(row["artifact_digest"])
            for row in lock["effective_set"]
            if row["role"] == "pack"
        },
        owner_root=authority_user_data,
    )
    retained_pack_roots = {
        pack_id: root
        for pack_id, root in pack_roots.items()
        if retained_origin is not None
        and root.is_relative_to(
            authority_user_data / "retained-bundled-artifacts-v4"
        )
    }

    def assert_retained_root_current(pack_id: str) -> None:
        if pack_id not in retained_pack_roots:
            return
        from ..bundled_artifact_retention_v4 import (
            verify_retained_bundled_artifact,
        )

        assert retained_origin is not None
        checked = verify_retained_bundled_artifact(
            retained_origin,
            pack_id=pack_id,
            artifact_digest=dict(retained_origin.pack_pins)[pack_id],
        )
        if checked != retained_pack_roots[pack_id]:
            raise AuthorityDenied("retained Pack root changed during capture")

    def artifact_resolver(binding: ResolvedOperationBinding) -> Any:
        pack_id = binding.artifact.pack_id
        root = pack_roots.get(pack_id)
        expected_identity = captured_pack_root_identities.get(pack_id)
        if root is None or expected_identity is None:
            raise AuthorityDenied("resolved Pack artifact root is unavailable")
        before = root.lstat()
        if root.is_symlink() or (int(before.st_dev), int(before.st_ino)) != expected_identity:
            raise AuthorityDenied("resolved Pack artifact root identity changed")
        assert_retained_root_current(pack_id)
        artifact = capture_materialized_artifact(root, binding)
        assert_retained_root_current(pack_id)
        after = root.lstat()
        if root.is_symlink() or (int(after.st_dev), int(after.st_ino)) != expected_identity:
            raise AuthorityDenied("resolved Pack artifact root changed during materialization")
        return artifact

    effective = {
        str(item["identity"]): str(item["artifact_digest"]) for item in lock["effective_set"]
    }
    runtime = ProductionRuntimeV4.capture(
        profile=profile,
        lock=lock,
        plan=plan,
        activation=active.activation,
        pack_roots=pack_roots,
        supporting_artifacts=(shell,),
        verified_effective_artifacts=effective,
        authority_ceilings=ceilings,
        caller_function_declarations={
            function_id: tuple(
                principal.to_dict() for principal in declared
            )
            for function_id, declared in manifest_callers.items()
        },
    )
    resolved_binding_by_edge: dict[tuple[str, str, str], ResolvedOperationBinding] = {}
    for binding in plan["bindings"]:
        binding_key = (
            str(binding["caller_function_id"]),
            str(binding["contract_id"]),
            str(binding["operation_id"]),
        )
        resolved_binding = runtime.composition.catalog.resolve_pinned(
            str(binding["contract_id"]),
            str(binding["operation_id"]),
        )
        if resolved_binding.principal_ref.value != canonical_digest(binding["function_principal"]):
            raise AuthorityDenied("ResolvedPlan target principal is not route-bound")
        resolved_binding_by_edge[binding_key] = resolved_binding
    catalog_bindings = tuple(resolved_binding_by_edge.values())
    captured_edges = tuple(
        _CapturedPlanEdge(
            key=authority_key,
            binding_key=(
                str(binding["caller_function_id"]),
                str(binding["contract_id"]),
                str(binding["operation_id"]),
            ),
            edge=edge,
            binding=binding,
            resolved_binding=resolved_binding_by_edge[
                (
                    str(binding["caller_function_id"]),
                    str(binding["contract_id"]),
                    str(binding["operation_id"]),
                )
            ],
            caller=caller,
            target=target,
            ceilings=axis_ceilings,
            authority_mode=authority_mode,
        )
        for (
            edge,
            binding,
            caller,
            target,
            axis_ceilings,
            authority_key,
            authority_mode,
        ) in edge_specs
    )
    registered_backends = tuple((backends or BackendRegistry(())).registered)
    owned_packvm_backends: tuple[Any, ...] = ()
    owned_wasm_backends: tuple[Any, ...] = ()
    if backends is None:
        authenticated_backend = _authenticated_packvm_backend(packvm_provisioner)
        if authenticated_backend is not None:
            registered_backends += (authenticated_backend,)
            owned_packvm_backends = (authenticated_backend,)
        if any(
            binding.variant.execution_kind is ExecutionKind.WASM
            for binding in catalog_bindings
        ):
            try:
                from tobkiri_host.wasm_backend import production_wasm_backend

                wasm_backend = production_wasm_backend()
                registered_backends += (wasm_backend,)
                owned_wasm_backends = (wasm_backend,)
            except Exception:
                # A missing or unverified engine leaves the pinned binding
                # unavailable and receives no domain or Authority records.
                pass
    target_backend_digests = dict(target_backend_digests or {})
    from core_runtime.authority.policy_exact_grant import PolicyExactGrantKernel
    from tobkiri_host.policy_exact_authority_adapter import PolicyExactAuthorityV4Adapter

    policy_kernel = PolicyExactGrantKernel(
        authority_store, runtime.composition.resolver, lease_ttl_seconds=300
    )
    policy_kernel.policy_roots = {}
    authority_control = PolicyExactAuthorityV4Adapter(
        policy_kernel, runtime.composition.resolver,
    )
    profile_edge_authority_records: dict[Any, tuple[Any, Any | None]] = {}

    def unavailable_chat_continuation(*_args: Any, **_kwargs: Any) -> Mapping[str, Any]:
        raise PermissionError("chat approval continuation is unavailable")

    chat_approval_continuation = ChatApprovalContinuationController(
        approve=chat_continuation_approve or unavailable_chat_continuation,
        resume=chat_continuation_resume or unavailable_chat_continuation,
    )

    def unavailable_approval_window(*_args: Any, **_kwargs: Any) -> Mapping[str, Any]:
        raise PermissionError("authority approval window is unavailable")

    def bind_approval_window_presentation(
        command: AuthorityApprovalWindowOpenCommand,
    ) -> None:
        """Record the owner-scoped presenter grant for the Launcher window.

        The dedicated approval window is a separate webview surface with its
        own cookie store, so its one-time ``?code=`` exchange mints a fresh
        panel session.  Recording the grant only after the interactive
        approval port proves this caller already is the request's
        presentation owner lets that exact exchange resolve to the journal
        session the request is bound to.  A caller that does not own the
        request records nothing: the window's session then stays foreign and
        presentation validation remains fail-closed.
        """

        context = command.context
        try:
            authority_control.get_interactive_approval(
                InteractiveApprovalGetQuery(
                    context=context,
                    request_id=command.request_id,
                )
            )
        except AuthorityDenied:
            return
        owner_principal = str(context.caller_principal.value)
        owner_session = str(context.caller_session_id)
        session_suffix = (
            f".{owner_principal.removeprefix('sha256:')[:24]}"
            f".{activation_suffix}"
        )
        if (
            command.presentation_owner_principal_id != owner_principal
            or command.presentation_owner_session_id != owner_session
            or not owner_session.endswith(session_suffix)
            or len(owner_session) <= len(session_suffix)
        ):
            raise AuthorityDenied("authority approval window owner is invalid")
        manager = (
            panel_auth_manager
            if panel_auth_manager is not None
            else get_panel_auth_manager()
        )
        manager.record_approval_presenter_grant(
            command.request_id,
            owner_session[: -len(session_suffix)],
            PanelAuthBinding(
                profile_id=str(context.profile_id),
                profile_revision=str(context.profile_revision),
                activation_id=str(context.activation_id),
                plan_digest=str(context.plan_digest),
                security_epoch=int(context.security_epoch),
            ),
        )

    authority_approval_window = AuthorityApprovalWindowController(
        open_window=authority_approval_window_open or unavailable_approval_window,
        bind_presentation_owner=bind_approval_window_presentation,
    )

    def unavailable_model_search(*_args: Any, **_kwargs: Any) -> Mapping[str, Any]:
        raise PermissionError("model search is unavailable")

    model_search_controller = ModelSearchController(
        search_models=model_search or unavailable_model_search,
    )
    control_targets: dict[tuple[str, str], tuple[str, str, str]] = {}
    control_backend: PackControlBackendV4 | None = None
    control_session: Any | None = None
    control_edges = tuple(
        edge
        for edge in captured_edges
        if edge.resolved_binding.operation.contract_id in _CONTROL_CONTRACTS
    )
    if control_edges:

        def load_active_profile() -> Any:
            from .profile_capture import capture_active_profile

            return capture_active_profile()

        control_session = capture_pack_control_session(
            active=active,
            packvm_readiness_reader=timed_profile_reader(
                packvm_readiness_reader, "packvm_readiness"
            ),
            active_profile_loader=load_active_profile,
            bundle_root=bundle_root,
            runtime_surface_factory=runtime_surface_factory,
        )
        for captured_edge in sorted(control_edges, key=lambda item: item.key):
            if (
                captured_edge.resolved_binding.artifact.package_kind
                is not PackageKind.HOST_EXTENSION
                or captured_edge.resolved_binding.variant.execution_kind
                is not ExecutionKind.HOST_EXTENSION
            ):
                raise AuthorityDenied(
                    "Host control binding must use the explicit Host Extension namespace"
                )
            key = (
                captured_edge.resolved_binding.operation.contract_id,
                captured_edge.resolved_binding.operation.operation_id,
            )
            operation_id = key[1]
            target = captured_edge.target
            target_suffix = target.principal_id.removeprefix("sha256:")[:24]
            target_domain = _execution_domain(
                domain_id=f"domain.provider.{target_suffix}.{activation_suffix}",
                principal=target,
                active=active,
                boundary=DomainBoundary.DEDICATED_PROCESS,
                channel_seed=f"host-control-provider:{key[0]}:{operation_id}",
            )
            _register_exact_domain(
                authority_store,
                authority_control,
                target_domain,
                session_id=(f"session.provider.host-control.{target_suffix}.{activation_suffix}"),
                principal=target,
            )
            profile_edge_authority_records[captured_edge.binding_key] = _commit_plan_authority(
                authority_store,
                authority_control,
                active=active,
                caller=captured_edge.caller,
                target=target,
                contract_id=key[0],
                caller_publisher_lineage=shell.publisher_lineage,
                target_publisher_lineage=captured_edge.resolved_binding.artifact.publisher_lineage,
                target_domain=target_domain,
                scope=captured_edge.ceilings.caller_effect,
                authority_label="host-control",
                authority_mode=captured_edge.authority_mode,
            )
            selected_target = (
                target.principal_id,
                target.function_implementation_digest,
                target_domain.domain_id,
            )
            previous_target = control_targets.get(key)
            if previous_target is not None and previous_target != selected_target:
                raise AuthorityDenied("Host control operation target is ambiguous")
            control_targets[key] = selected_target
        backend_digest = canonical_digest(
            {
                "backend": "tobkiri.host-control.v4",
                "targets": {
                    f"{key[0]}::{key[1]}": list(target) for key, target in control_targets.items()
                },
                "profile_id": profile["profile_id"],
                "plan_digest": plan["plan_digest"],
                "security_epoch": active.activation["security_epoch"],
            }
        )
        control_backend = PackControlBackendV4(
            session=control_session,
            targets=control_targets,
            backend_digest=backend_digest,
        )
        target_backend_digests = {
            **dict(target_backend_digests or {}),
            **{target[0]: backend_digest for target in control_targets.values()},
        }
    captured_dynamic_approvals: dict[str, str] = {}
    approved_host_binding_keys: set[tuple[str, str, str]] = set()
    dynamic_domain_ids: dict[tuple[str, str, str], str] = {}
    static_profile_pack_ids = _static_profile_pack_ids(catalog, profile_id)
    optional_pack_ids = {
        str(item["pack_id"])
        for item in profile.get("packs", ())
        if str(item["pack_id"]) not in static_profile_pack_ids
    }
    approval_roots_by_pack = _optional_pack_approval_roots(catalog, optional_pack_ids)
    pack_ids_by_artifact_digest: dict[str, set[str]] = {}
    for item in lock["effective_set"]:
        pack_ids_by_artifact_digest.setdefault(
            str(item["artifact_digest"]),
            set(),
        ).add(str(item["identity"]))

    def is_exact_original_python_edge(
        edge: _CapturedPlanEdge,
        function_id: str,
        mode: str = "profile_grant",
        *,
        backend: str = "tobkiri.python-host-v4",
        execution_kind: str = "host_extension",
        domain_kind: str = "dedicated_process",
        extra_scope_dimensions: Mapping[str, tuple[str, ...]] | None = None,
    ) -> bool:
        binding = edge.binding
        if not (
            edge.authority_mode == mode
            and edge.target.function_id == function_id
            and binding.get("variant_id") == function_id + ".python"
            and binding.get("platform") == binding.get("architecture") == "any"
            and binding.get("runtime_abi") == "python3.13"
            and binding.get("backend") == backend
            and binding.get("execution_kind") == execution_kind
            and binding.get("domain_kind") == domain_kind
            and binding.get("adapter_digests") == []
        ):
            return False
        expected_scope = _operation_scope(binding["contract_id"], binding["operation_id"], edge.target)
        if extra_scope_dimensions is not None:
            expected_scope = replace(
                expected_scope, dimensions={**expected_scope.dimensions, **extra_scope_dimensions},
            )
        return edge.edge.get("requested_scope_template") == expected_scope.to_dict()

    turn_pack = "rumi_turn_runtime_pack"
    saved_pack = "tobkiri_conversation_orchestration_pack"

    def select_original_chat_edge(
        caller_ids: set[str],
        pack_id: str,
        contract_id: str,
        operation_id: str,
        function_id: str,
        effect: EffectClass,
        *,
        authority_mode: str = "profile_grant",
    ) -> _CapturedPlanEdge | None:
        matches = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id in caller_ids
            and edge.resolved_binding.artifact.pack_id == pack_id
            and edge.binding_key[1:] == (contract_id, operation_id)
            and edge.resolved_binding.operation.effect_class is effect
            and (
                is_exact_original_python_edge(
                    edge, function_id, mode=authority_mode,
                    backend="tobkiri.python-pack-v4",
                    execution_kind="pack_vm", domain_kind="pack_vm",
                ) if pack_id == saved_pack
                else is_exact_original_python_edge(
                    edge, function_id, mode=authority_mode,
                )
            )
        )
        return matches[0] if len(matches) == 1 else None

    def select_original_registry_read(
        caller_ids: set[str],
        operation_id: str = _MODEL_PROVIDER_OPERATION,
        function_id: str = _MODEL_PROVIDER_FUNCTION,
    ) -> _CapturedPlanEdge | None:
        return select_original_chat_edge(
            caller_ids, "rumi_provider_registry_pack", _MODEL_PROVIDER_CONTRACT,
            operation_id, function_id, EffectClass.PRIVILEGED,
        )

    desktop_shell_principal_ids = {
        edge.caller.principal_id for edge in captured_edges
        if edge.caller.principal_id in shell_principal_ids
        and edge.caller.function_id == "shell.tauri.default"
    }
    native_stop_edge = (
        select_original_chat_edge(
            desktop_shell_principal_ids, turn_pack, "tobkiri.action.turn.stop.v1",
            f"{turn_pack}.turn-stop", f"{turn_pack}.turn-runtime.stop", EffectClass.PRIVILEGED,
        )
        if native_saved_turn_cancellation_writer is not None else None
    )
    pack_by_principal = {
        FunctionPrincipal.from_dict(binding["function_principal"]).principal_id: str(
            binding["pack_id"]
        )
        for binding in plan["bindings"]
    }

    def select_original_turn(caller_ids: set[str]) -> _CapturedPlanEdge | None:
        return select_original_chat_edge(
            caller_ids, turn_pack, "tobkiri.action.turn.saved.v1", f"{turn_pack}.turn-saved",
            f"{turn_pack}.turn-runtime.saved", EffectClass.PRIVILEGED,
        )

    def select_original_orchestration(turn: _CapturedPlanEdge) -> _CapturedPlanEdge | None:
        return select_original_chat_edge(
            {turn.target.principal_id}, saved_pack,
            "conversation.saved-turn.v1", "saved_complete", f"{saved_pack}.saved",
            EffectClass.PURE,
        )

    ordinary_turn_edge = select_original_turn(desktop_shell_principal_ids)
    ordinary_orchestration_edge = (
        select_original_orchestration(ordinary_turn_edge)
        if ordinary_turn_edge is not None else None
    )
    side_chat_edge = select_original_chat_edge(
        desktop_shell_principal_ids,
        "tobkiri_side_chat_pack", "tobkiri.service.side-chat.turn.v1",
        "tobkiri_side_chat_pack.side-chat-turn", "tobkiri_side_chat_pack.turn",
        EffectClass.PRIVILEGED,
    )
    side_chat_turn_edge = (
        select_original_turn({side_chat_edge.target.principal_id})
        if side_chat_edge is not None else None
    )
    side_chat_orchestration_edge = (
        select_original_orchestration(side_chat_turn_edge)
        if side_chat_turn_edge is not None else None
    )
    saved_file_operation = (
        "tobkiri.service.file.inspect.v1", "rumi_file_inspect_pack.file-inspect",
    )
    saved_file_workspace_operation = (
        "tobkiri.resource.workspace.v1", "rumi_workspace_mount_pack.workspace-resource",
    )

    saved_tool_host_prefix = (
        ("rumi_tool_broker_pack", "tobkiri.service.tool.invoke.v1",
         "rumi_tool_broker_pack.tool-invoke", "rumi_tool_broker_pack.tool-broker.invoke"),
        ("rumi_tool_local_executor_pack", "tobkiri.service.tool.execute.v1",
         "rumi_tool_local_executor_pack.tool-local-execute",
         "rumi_tool_local_executor_pack.tool-executor.local"),
    )
    saved_file_host_suffix = (
        ("rumi_default_tools_pack", "tobkiri.service.tool.local.operation.v1",
         "rumi_default_tools_pack.files-read-operation", "rumi_default_tools_pack.files-read"),
        ("rumi_file_inspect_pack", *saved_file_operation,
         "rumi_file_inspect_pack.file-inspect.service"),
        ("rumi_workspace_mount_pack", *saved_file_workspace_operation,
         "rumi_workspace_mount_pack.workspace-mount.resource"),
    )
    saved_calculator_operation = (
        "tobkiri.service.tool.local.operation.v1",
        "rumi_default_tools_pack.calculator-evaluate",
    )

    def capture_native_saved_tool_route(
        saved: _CapturedPlanEdge,
        suffix: tuple[tuple[str, str, str, str], ...],
    ) -> tuple[_CapturedPlanEdge, ...]:
        callers = {saved.target.principal_id}
        route: list[_CapturedPlanEdge] = []
        for pack, contract, operation, function in (*saved_tool_host_prefix, *suffix):
            edge = select_original_chat_edge(
                callers, pack, contract, operation, function, EffectClass.PRIVILEGED,
            )
            if (
                edge is None
                or edge.resolved_binding.artifact.package_kind is not PackageKind.HOST_EXTENSION
            ):
                return ()
            route.append(edge)
            callers = {edge.target.principal_id}
        return tuple(route)

    saved_file_route = (
        capture_native_saved_tool_route(ordinary_orchestration_edge, saved_file_host_suffix)
        if any(port is not None for port in (
            native_file_list_port, native_file_read_port, native_file_search_port,
        ))
        and profile.get("profile_id") == "defaults"
        and ordinary_orchestration_edge is not None
        and ordinary_turn_edge is not None
        else ()
    )
    if saved_file_route:
        file_artifact = saved_file_route[3].resolved_binding.artifact.digest
        if native_file_list_port is not None and native_file_list_port[0] != file_artifact:
            native_file_list_port = None
        if native_file_read_port is not None and native_file_read_port[0] != file_artifact:
            native_file_read_port = None
        if native_file_search_port is not None and native_file_search_port[0] != file_artifact:
            native_file_search_port = None
    if all(port is None for port in (
        native_file_list_port, native_file_read_port, native_file_search_port,
    )):
        saved_file_route = ()
    saved_calculator_route = (
        capture_native_saved_tool_route(
            ordinary_orchestration_edge,
            (("rumi_default_tools_pack", *saved_calculator_operation,
              "rumi_default_tools_pack.calculator"),),
        )
        if native_saved_calculator_wasm is not None
        and profile.get("profile_id") == "defaults"
        and ordinary_orchestration_edge is not None
        and ordinary_turn_edge is not None
        else ()
    )
    if saved_calculator_route and (
        saved_calculator_route[-1].target.parent_artifact_digest
        != "sha256:c4d2abe8343951e9e1584b081d4c39bca5df9f0301e29c11f8864fdf21679863"
        or saved_calculator_route[-1].target.contract_revision_digest
        != "sha256:2b254928ebb060594ad3c817b081bac74ab488a37388563ddb89907550da6914"
        or saved_calculator_route[-1].target.function_implementation_digest
        != "sha256:e11999254839656dccf8dcde182ed9ed329a9352518b3e3cdb359cae6f3826aa"
    ):
        saved_calculator_route = ()

    def capture_incoming_calculator_delivery() -> tuple[_CapturedPlanEdge, ...]:
        if (
            not (native_incoming_ordinary_calculator or incoming_calendar_roles)
            or not saved_calculator_route
            or ordinary_orchestration_edge is None or ordinary_turn_edge is None
        ):
            return ()
        # Launcher attests the source and receiver entry against the same signed
        # Profile. Resolve each independent edge again against this Host's Plan.
        operations = (
            (
                "rumi_default_tools_pack", "tobkiri.service.tool.local.operation.v1",
                "rumi_default_tools_pack.chat-message-operation",
                "rumi_default_tools_pack.chat-message-tool", "profile_grant",
            ),
            (
                "rumi_host_authority_bridge_pack", "tobkiri.service.interactive-effect.v1",
                "interactive_effect.manage",
                "rumi_host_authority_bridge_pack.host-authority.interactive-effect",
                "profile_grant",
            ),
            (
                "rumi_default_tools_pack", "tobkiri.service.chat.message.send.v1",
                "rumi_default_tools_pack.chat-message-send",
                "rumi_default_tools_pack.chat-message-send.service", "interactive_only",
            ),
            (
                turn_pack, "tobkiri.action.chat.message.delivery.v1",
                f"{turn_pack}.chat-message-deliver", f"{turn_pack}.chat-message-deliver",
                "profile_grant",
            ),
        )
        bridge = []
        caller = saved_calculator_route[1].target.principal_id
        for pack, contract, operation, function, mode in operations:
            edge = select_original_chat_edge(
                {caller}, pack, contract, operation, function, EffectClass.PRIVILEGED,
                authority_mode=mode,
            )
            if edge is None:
                return ()
            bridge.append(edge)
            caller = edge.target.principal_id
        recipient = select_original_turn({caller})
        if recipient is None or recipient.target != ordinary_turn_edge.target:
            return ()
        return (
            ordinary_orchestration_edge, recipient, *reversed(bridge),
            *reversed(saved_calculator_route[:2]),
        )

    incoming_calculator_delivery = capture_incoming_calculator_delivery()

    gateway_pack = "rumi_ai_gateway_pack"
    gateway_roles: tuple[tuple[ModelResolveRole, str, str, str], ...] = (
        ("quote-generate", "tobkiri.resource.ai.route.quote.v1", "route-quote", "generate"),
        ("quote-stream", "tobkiri.resource.ai.route.quote.v1", "route-quote", "stream"),
        ("generate", "tobkiri.service.ai.generate.v1", "generate", "generate"),
        ("stream", "tobkiri.service.ai.stream.v1", "stream", "stream"),
    )
    gateway_snapshot_routes: dict[
        tuple[str, str],
        list[tuple[ModelResolveRole, bool, _CapturedPlanEdge, tuple[_CapturedPlanEdge, ...]]],
    ] = {}
    gateway_health_routes: dict[
        tuple[str, str],
        list[tuple[ModelResolveRole, bool, _CapturedPlanEdge, tuple[_CapturedPlanEdge, ...]]],
    ] = {}
    supports_gateway_snapshot = (
        getattr(native_provider_snapshot_reader, "supports_gateway", False) is True
    )
    supports_gateway_health = (
        getattr(native_provider_snapshot_reader, "supports_gateway_health", False) is True
    )
    supports_side_chat_gateway_health = (
        getattr(native_provider_snapshot_reader, "supports_side_chat_gateway_health", False)
        is True
    )
    supports_gateway_quote_health = (
        getattr(native_provider_snapshot_reader, "supports_gateway_quote_health", False) is True
    )

    def capture_gateway_snapshot_routes(
        turn: _CapturedPlanEdge,
        orchestration: _CapturedPlanEdge,
        side_chat: _CapturedPlanEdge | None = None,
    ) -> None:
        is_side_chat = side_chat is not None
        supports_direct_health = (
            supports_side_chat_gateway_health if is_side_chat else supports_gateway_health
        )
        for role, contract, gateway_kind, call_kind in gateway_roles:
            gateway_id = f"{gateway_pack}.ai-gateway.{gateway_kind}"
            gateway = select_original_chat_edge(
                {orchestration.target.principal_id}, gateway_pack,
                contract, gateway_id, gateway_id, EffectClass.PRIVILEGED,
            )
            if gateway is None:
                continue
            parents: tuple[_CapturedPlanEdge, ...] = (gateway, orchestration, turn)
            if side_chat is not None:
                parents = (*parents, side_chat)
            gateway_callers = {gateway.target.principal_id}
            if supports_gateway_snapshot:
                operation = f"{_MODEL_PROVIDER_OPERATION}.{call_kind}"
                owner = select_original_registry_read(gateway_callers, operation)
                if owner is not None:
                    gateway_snapshot_routes.setdefault(
                        (gateway.target.principal_id, operation), [],
                    ).append((
                        role, is_side_chat, owner, parents,
                    ))
            supports_health = (
                supports_gateway_quote_health if role in ("quote-generate", "quote-stream")
                else supports_direct_health
            )
            if supports_health:
                operation = f"{_PROVIDER_HEALTH_OPERATION}.{call_kind}"
                health_owner = select_original_chat_edge(
                    gateway_callers, "rumi_provider_registry_pack", _PROVIDER_HEALTH_CONTRACT,
                    operation, _PROVIDER_HEALTH_FUNCTION, EffectClass.PRIVILEGED,
                )
                if health_owner is not None:
                    gateway_health_routes.setdefault(
                        (gateway.target.principal_id, operation), [],
                    ).append((
                        role, is_side_chat, health_owner, parents,
                    ))

    if (
        (supports_gateway_snapshot or supports_gateway_health or supports_gateway_quote_health)
        and ordinary_turn_edge is not None and ordinary_orchestration_edge is not None
    ):
        capture_gateway_snapshot_routes(ordinary_turn_edge, ordinary_orchestration_edge)
    if (
        (supports_gateway_snapshot or supports_side_chat_gateway_health
         or supports_gateway_quote_health)
        and side_chat_edge is not None and side_chat_turn_edge is not None
        and side_chat_orchestration_edge is not None
    ):
        capture_gateway_snapshot_routes(
            side_chat_turn_edge, side_chat_orchestration_edge, side_chat_edge,
        )

    from .action_review_v4.canonical_reviewer_port import GENERATE_TARGET, REVIEW_SURFACE
    from .action_review_v4.reviewer_capture_factory import QUOTE_TARGET, SETTINGS_TARGET
    from .action_review_v4.reviewer_session_binder import ReviewerDispatchIdentity, ReviewerDispatchRegistry

    reviewer_health_routes: dict[
        tuple[str, str], tuple[ReviewerHealthRole, _CapturedPlanEdge, _CapturedPlanEdge],
    ] = {}
    reviewer_gateway_edges: set[tuple[str, str, str, str, str, str]] = set()
    reviewer_quote_edge: _CapturedPlanEdge | None = None
    reviewer_generate_edge: _CapturedPlanEdge | None = None
    reviewer_saved_complete = None
    supports_reviewer_health = (
        getattr(native_provider_snapshot_reader, "supports_reviewer_health", False) is True
    )
    if (
        supports_reviewer_health
        or "reviewer-settings" in native_ui_settings_view
        or native_ai_gateway_reviewer_quote_result_projector is not None
        or native_ai_gateway_reviewer_generate_result_projector is not None
    ):
        reviewer_saved_complete = select_original_chat_edge(
            {
                edge.caller.principal_id for edge in captured_edges
                if edge.caller.function_id == f"{turn_pack}.turn-runtime.saved"
            },
            saved_pack, SAVED_CONVERSATION_CONTRACT, SAVED_CONVERSATION_OPERATION,
            f"{saved_pack}.saved", EffectClass.PURE,
        )
    reviewer_targets: tuple[tuple[ReviewerHealthRole, tuple[str, str]], ...] = (
        ("reviewer-health-quote", QUOTE_TARGET),
        ("reviewer-health-generate", GENERATE_TARGET),
    )
    original_quote_revision = (
        "sha256:fd30d5ee7dc57aae6f8a968a52015109157bef92bc516ec83b53ec3edaf56038"
    )
    original_quote_implementation = (
        "sha256:3613dc481d2b4c37c494179bb52339402b971f7679eb1510acabcc08bcf22fa7"
    )
    original_generate_revision = (
        "sha256:39eddd13b6cfae773c5f2e31705f8f073b42e54d0160f49918f87b8eeb63d768"
    )
    original_generate_implementation = (
        "sha256:ffa7e623bcebaadc75f10e7ba1b89ac2134c7fd27212e2b9c0a7e76aa4f43efe"
    )
    for role, pair in reviewer_targets:
        dimensions = {"request_surface": (REVIEW_SURFACE,), "tool_calling": ("false",)}
        if pair == GENERATE_TARGET:
            dimensions["allow_failover"] = ("false",)
        gateways = tuple(
            edge for edge in captured_edges
            if edge.caller.function_id
            == "rumi_host_authority_bridge_pack.host-authority.approval-policy"
            and edge.caller.operation_id == "host.action_approval_policy.select"
            and edge.binding_key[1:] == pair
            and edge.resolved_binding.artifact.pack_id == gateway_pack
            and edge.resolved_binding.operation.effect_class is EffectClass.PRIVILEGED
            and is_exact_original_python_edge(edge, pair[1], extra_scope_dimensions=dimensions)
        )
        if len(gateways) != 1:
            continue
        gateway, = gateways
        reviewer_gateway_edges.add(gateway.key)
        if (
            pair == QUOTE_TARGET
            and gateway.target.function_implementation_digest
            == original_quote_implementation
            and gateway.resolved_binding.operation.revision_digest
            == original_quote_revision
        ):
            reviewer_quote_edge = gateway
        if (
            pair == GENERATE_TARGET
            and gateway.target.function_implementation_digest
            == original_generate_implementation
            and gateway.resolved_binding.operation.revision_digest
            == original_generate_revision
        ):
            reviewer_generate_edge = gateway
        if supports_reviewer_health and reviewer_saved_complete is not None:
            health = select_original_chat_edge(
                {gateway.target.principal_id}, "rumi_provider_registry_pack",
                _PROVIDER_HEALTH_CONTRACT, f"{_PROVIDER_HEALTH_OPERATION}.generate",
                _PROVIDER_HEALTH_FUNCTION, EffectClass.PRIVILEGED,
            )
            if health is not None:
                reviewer_health_routes[pair] = role, gateway, health
    saved_local_chat_routes: dict[str, list[_SavedLocalChatRoute]] = {}
    saved_local_chat_bindings: dict[tuple[str, str, str], ResolvedOperationBinding] = {}

    def capture_saved_local_chat_routes(
        turn: _CapturedPlanEdge,
        orchestration: _CapturedPlanEdge,
        side_chat: _CapturedPlanEdge | None = None,
    ) -> None:
        adapter_pack = "rumi_provider_adapters_pack"
        local_roles: tuple[tuple[str, SavedLocalChatRole, SavedLocalChatRole], ...] = (
            ("generate", "generate", "side-chat-generate"),
            ("stream", "stream", "side-chat-stream"),
        )
        for delivery, ordinary_role, side_chat_role in local_roles:
            gateway_function = f"{gateway_pack}.ai-gateway.{delivery}"
            gateway = select_original_chat_edge(
                {orchestration.target.principal_id}, gateway_pack,
                f"tobkiri.service.ai.{delivery}.v1", gateway_function, gateway_function,
                EffectClass.PRIVILEGED,
            )
            if gateway is None:
                continue
            adapter = select_original_chat_edge(
                {gateway.target.principal_id}, adapter_pack,
                f"tobkiri.service.ai.provider.{delivery}.v1",
                f"{adapter_pack}.provider-{delivery}",
                f"{adapter_pack}.provider.compatibility.{delivery}",
                EffectClass.PRIVILEGED,
            )
            if adapter is None:
                continue
            registry = select_original_registry_read(
                {adapter.target.principal_id}, f"{_MODEL_PROVIDER_OPERATION}.{delivery}",
            )
            if registry is not None:
                parents = (gateway, orchestration, turn)
                route = _SavedLocalChatRoute(
                    side_chat_role if side_chat is not None else ordinary_role,
                    adapter, registry,
                    (*parents, side_chat) if side_chat is not None else parents,
                    side_chat is not None,
                )
                saved_local_chat_routes.setdefault(
                    adapter.caller.principal_id, [],
                ).append(route)
                saved_local_chat_bindings[
                    (*adapter.binding_key[1:], adapter.target.principal_id)
                ] = adapter.resolved_binding

    if native_saved_local_chat is not None:
        if ordinary_turn_edge is not None and ordinary_orchestration_edge is not None:
            capture_saved_local_chat_routes(
                ordinary_turn_edge, ordinary_orchestration_edge,
            )
        if (
            side_chat_edge is not None
            and side_chat_turn_edge is not None
            and side_chat_orchestration_edge is not None
            and getattr(native_saved_local_chat, "supports_side_chat", False) is True
        ):
            capture_saved_local_chat_routes(
                side_chat_turn_edge, side_chat_orchestration_edge, side_chat_edge,
            )

    turn_start_routes: dict[SavedTurnStartCaller, tuple[_CapturedPlanEdge, ...]] = {}

    def select_turn_lifecycle_edge(turn: _CapturedPlanEdge) -> _CapturedPlanEdge | None:
        return select_original_chat_edge(
            {turn.target.principal_id},
            turn_pack,
            "tobkiri.action.turn.lifecycle.v1",
            f"{turn_pack}.turn-lifecycle",
            f"{turn_pack}.turn-runtime.lifecycle",
            EffectClass.PRIVILEGED,
        )

    saved_input_route: tuple[_CapturedPlanEdge, _CapturedPlanEdge] | None = None
    if ordinary_turn_edge is not None and (
        native_turn_start_writers["saved-turn"] is not None
        or native_saved_input_writer is not None
    ):
        lifecycle = select_turn_lifecycle_edge(ordinary_turn_edge)
        if lifecycle is not None:
            ordinary_lifecycle_route = (lifecycle, ordinary_turn_edge)
            if native_turn_start_writers["saved-turn"] is not None:
                turn_start_routes["saved-turn"] = ordinary_lifecycle_route
            if native_saved_input_writer is not None:
                saved_input_route = ordinary_lifecycle_route
    if (
        side_chat_edge is not None
        and side_chat_turn_edge is not None
        and native_turn_start_writers["side-chat"] is not None
    ):
        lifecycle = select_turn_lifecycle_edge(side_chat_turn_edge)
        if lifecycle is not None:
            turn_start_routes["side-chat"] = (lifecycle, side_chat_turn_edge, side_chat_edge)

    def select_calendar_saved_job_route(
        caller: CalendarSavedCaller,
    ) -> _CalendarSavedJobRoute | None:
        scheduler = "rumi_scheduler_runtime_pack"
        job_broker = "rumi_job_action_broker_pack"
        clock = scheduler + ".scheduler.clock"
        route: list[_CapturedPlanEdge] = []
        adapter = turn_pack + ".chat-saved-job-adapter"
        target_ports = (
            (scheduler, "tobkiri.action.scheduler.v1", scheduler + ".scheduler-control",
             scheduler + ".scheduler.control", "1.0.0"),
            (job_broker, "tobkiri.action.job.v1", job_broker + ".job-action-broker",
             job_broker + ".job-action.broker", "1.0.0"),
            (turn_pack, "tobkiri.action.job.adapter.v2", adapter, adapter, "2.0.0"),
            (turn_pack, "tobkiri.action.turn.lifecycle.v1", turn_pack + ".turn-lifecycle",
             turn_pack + ".turn-runtime.lifecycle", "1.0.0"),
        )
        if caller == "calendar-manual":
            calendar = "rumi_schedule_store_pack"
            caller_ids = desktop_shell_principal_ids
            target_ports = (
                (calendar, "tobkiri.action.calendar.schedule.v1", calendar + ".calendar-manage",
                 calendar + ".calendar.manage", "1.0.0"),
                *target_ports,
            )
        else:
            caller_ids = {
                edge.caller.principal_id for edge in captured_edges
                if edge.caller.function_id == clock
                and pack_by_principal.get(edge.caller.principal_id) == scheduler
            }
        for pack_id, contract, operation, function, version in target_ports:
            edge = select_original_chat_edge(
                caller_ids, pack_id, contract, operation, function,
                EffectClass.PRIVILEGED,
            )
            if (
                edge is None
                or edge.resolved_binding.operation.contract_version != version
            ):
                return None
            route.append(edge)
            caller_ids = {edge.target.principal_id}
        if caller == "calendar-status" and (
            route[1].resolved_binding.artifact.digest != _CALENDAR_STATUS_BROKER_ARTIFACT
        ):
            return None
        return _CalendarSavedJobRoute(caller, tuple(reversed(route)))

    calendar_job_routes: dict[CalendarSavedCaller, _CalendarSavedJobRoute] = {}
    calendar_orchestration_routes: dict[
        CalendarSavedCaller, _CalendarSavedJobRoute
    ] = {}
    calendar_orchestration_edge = None
    for caller in calendar_saved_input_writers:
        route = select_calendar_saved_job_route(caller)
        if route is None:
            continue
        calendar_job_routes[caller] = route
        edge = select_original_orchestration(route.edges[1])
        if edge is None or edge.resolved_binding.operation.contract_version != "1.0.0":
            continue
        if calendar_orchestration_edge is None:
            calendar_orchestration_edge = edge
        if edge is calendar_orchestration_edge:
            calendar_orchestration_routes[caller] = route

    def make_native_saved_execution(
        edge: _CapturedPlanEdge | None, manifest: str | None,
        step: Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]] | None,
        *, caller: SavedOrchestrationCaller = "saved-turn",
    ) -> NativeWasmBinding | None:
        if edge is None or manifest is None or step is None:
            return None
        from tobkiri_host.native_saved_orchestration import NativeSavedOrchestrationBackend

        target_suffix = edge.target.principal_id.removeprefix("sha256:")[:24]
        manifest_hex = manifest.removeprefix("sha256:")
        role = "saved-wasm" if caller == "saved-turn" else f"{caller}-saved-wasm"
        native_domain = (
            f"domain.provider.{role}.{target_suffix}.{activation_suffix}.{manifest_hex}"
        )

        def preflight(invocation: RequestEnvelope, proof: NestedCancellationProof) -> None:
            recheck_calendar_orchestration_source(invocation, caller)
            saved_preflight(invocation, proof)

        def dispatch(
            invocation: RequestEnvelope, frame: Any, proof: NestedCancellationProof,
            build_messages: SavedMessagesBuilder | None,
        ) -> Mapping[str, Any]:
            recheck_calendar_orchestration_source(invocation, caller)
            return saved_capability_bridge(
                invocation, frame, proof, build_messages=build_messages,
            )

        wasm_backend = NativeSavedOrchestrationBackend(
            edge.resolved_binding,
            native_domain,
            manifest,
            execute=lambda invocation, data, guard: execute_native_saved_step(
                invocation, data, guard, step, caller=caller,
            ),
            preflight=preflight,
            dispatch=dispatch,
            capture_current=lambda invocation: capture_current_native_saved(
                invocation, caller=caller,
            ),
            message_assembly=(
                caller == "saved-turn" and manifest == native_saved_messages_manifest
            ),
        )
        return NativeWasmBinding(
            binding=edge.resolved_binding,
            backend=wasm_backend,
            caller_principal=OpaqueAuthorityRef(edge.caller.principal_id),
            domain_id=native_domain,
            executable_digest=manifest,
        )

    native_saved_execution = make_native_saved_execution(
        ordinary_orchestration_edge, native_saved_manifest, native_saved_step,
    )
    native_calendar_saved_executions: dict[CalendarSavedCaller, NativeWasmBinding] = {}
    for caller in calendar_orchestration_routes:
        if native_turn_start_writers[caller] is None:
            continue
        native = make_native_saved_execution(
            calendar_orchestration_edge, native_calendar_saved_manifests.get(caller),
            native_calendar_saved_launchers[caller][0], caller=caller,
        )
        if native is not None:
            native_calendar_saved_executions[caller] = native

    def calendar_saved_execution_for_domain(
        domain_id: str | None,
    ) -> NativeWasmBinding | None:
        return next((
            native for native in native_calendar_saved_executions.values()
            if native.domain_id == domain_id
        ), None)

    native_saved_original_provider: str | None = None
    native_calendar_saved_original_provider: str | None = None

    native_presentation_bindings: dict[
        tuple[str, str, str, str, str, str], NativeWasmBinding
    ] = {}
    native_presentation_original_providers: dict[str, str] = {}
    native_shell_policy_bindings: dict[
        tuple[str, str, str, str, str, str], NativeWasmBinding
    ] = {}
    native_shell_policy_edges: dict[
        tuple[str, str, str, str, str, str], _CapturedPlanEdge
    ] = {}
    native_shell_policy_original_authorities: dict[str, tuple[str, str]] = {}

    def assert_original_presentation_provider_current(domain_id: str) -> None:
        provider_id = native_presentation_original_providers.get(domain_id)
        if provider_id is None or authority_store.is_revoked(
            "provider_authority", provider_id,
        ):
            raise AuthorityDenied("original Application presentation Provider was revoked")

    def assert_original_shell_policy_authority_current(domain_id: str) -> None:
        authority = native_shell_policy_original_authorities.get(domain_id)
        if authority is None:
            raise AuthorityDenied("original Shell policy authority is unavailable")
        provider_id, grant_id = authority
        if (
            authority_store.is_revoked("provider_authority", provider_id)
            or authority_store.is_revoked("grant", grant_id)
        ):
            raise AuthorityDenied("original Shell policy Grant or Provider was revoked")

    def native_presentation_parent(
        context: RequestContext, caller: OpaqueAuthorityRef,
    ) -> CapturedInvocationScopeV4:
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if (
            parent is None
            or parent.envelope.target_principal != caller
            or context.caller_session_id
            != authority_session_id(execution_session_id(parent.envelope), caller.value)
        ):
            raise AuthorityDenied("native Application presentation parent is unavailable")
        return parent

    def native_shell_policy_parent(
        context: RequestContext, edge: _CapturedPlanEdge,
    ) -> CapturedInvocationScopeV4:
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        coordinator = interactive_effect_coordinator
        if coordinator is None:
            raise AuthorityDenied("native Shell policy interactive parent is unavailable")
        coordinator_binding = coordinator[1][0]
        caller = OpaqueAuthorityRef(edge.caller.principal_id)
        caller_operation = edge.caller.operation_id
        parent_edges = tuple(
            parent_edge for parent_edge in captured_edges
            if parent_edge.caller.principal_id == coordinator_binding.principal_ref.value
            and parent_edge.target.principal_id == caller.value
            and parent_edge.binding_key[1:] == (
                SHELL_EXECUTE_CONTRACT,
                caller_operation,
            )
        )
        expected_authority_mode = (
            "profile_grant"
            if caller_operation == SHELL_POLICY_CALLERS[0][2]
            else "interactive_only"
        )
        if (
            parent is None
            or len(parent_edges) != 1
            or not matches_captured_edge(parent.envelope, parent_edges[0])
            or parent_edges[0].authority_mode != expected_authority_mode
            or context.caller_session_id
            != authority_session_id(
                execution_session_id(parent.envelope), caller.value,
            )
        ):
            raise AuthorityDenied("native Shell policy parent is unavailable")
        return parent

    def capture_current_native_presentation(
        edge: _CapturedPlanEdge, envelope: RequestEnvelope,
    ) -> Callable[[], None]:
        launcher_runtime = native_provider_runtime
        native = native_presentation_bindings.get(edge.key)
        if native is None or launcher_runtime is None:
            raise AuthorityDenied("native Application presentation capture is unavailable")
        parent = native_presentation_parent(envelope.context, native.caller_principal)
        if (
            not matches_captured_edge(envelope, edge)
            or not native.matches(envelope.context, edge.resolved_binding)
            or envelope.lease.token == parent.envelope.lease.token
            or envelope.resource_reservation_id == parent.envelope.resource_reservation_id
            or envelope.deadline_monotonic > parent.envelope.deadline_monotonic
        ):
            raise AuthorityDenied("native Application presentation captured scope changed")

        def guard() -> None:
            if (
                native_provider_runtime is not launcher_runtime
                or native_presentation_parent(
                    envelope.context, native.caller_principal,
                ).envelope is not parent.envelope
                or not dispatch_holder
            ):
                raise AuthorityDenied("native Application presentation capture changed")
            with _capture_guard_traversal(assert_current_capture):
                parent.assert_current()
                dispatch_holder[0].assert_current()
            assert_original_presentation_provider_current(native.domain_id)
            launcher_runtime[1]()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id
            )
            if resources.memory_bytes < APPLICATION_PRESENTATION_MINIMUM_MEMORY:
                raise AuthorityDenied("native Application presentation capacity is unavailable")

        return guard

    def execute_native_presentation(
        presenter: Callable[[NativeApplicationPresentationRequest], dict[str, Any]],
        role: ApplicationPresentationRole,
        envelope: RequestEnvelope,
        guard: Callable[[], None],
    ) -> dict[str, Any]:
        launcher_runtime = native_provider_runtime
        guard()
        if launcher_runtime is None:
            raise AuthorityDenied("native Application presentation Launcher is unavailable")
        return presenter(NativeApplicationPresentationRequest(
            context=envelope.context,
            runtime_instance=launcher_runtime[0],
            deadline_monotonic=envelope.deadline_monotonic,
            assert_current=guard,
            role=role,
            input=envelope.payload,
        ))

    def capture_current_native_shell_policy(
        edge: _CapturedPlanEdge, envelope: RequestEnvelope,
    ) -> Callable[[], None]:
        launcher_runtime = native_provider_runtime
        native = native_shell_policy_bindings.get(edge.key)
        if native is None or launcher_runtime is None:
            raise AuthorityDenied("native Shell policy capture is unavailable")
        parent = native_shell_policy_parent(envelope.context, edge)
        if (
            not matches_captured_edge(envelope, edge)
            or not native.matches(envelope.context, edge.resolved_binding)
            or envelope.lease.token == parent.envelope.lease.token
            or envelope.resource_reservation_id == parent.envelope.resource_reservation_id
            or envelope.deadline_monotonic > parent.envelope.deadline_monotonic
        ):
            raise AuthorityDenied("native Shell policy captured scope changed")

        def guard() -> None:
            if (
                native_provider_runtime is not launcher_runtime
                or native_shell_policy_parent(envelope.context, edge).envelope
                is not parent.envelope
                or not dispatch_holder
            ):
                raise AuthorityDenied("native Shell policy capture changed")
            with _capture_guard_traversal(assert_current_capture):
                parent.assert_current()
                dispatch_holder[0].assert_current()
            assert_original_shell_policy_authority_current(native.domain_id)
            launcher_runtime[1]()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < SHELL_POLICY_MINIMUM_MEMORY:
                raise AuthorityDenied("native Shell policy capacity is unavailable")

        return guard

    def execute_native_shell_policy(
        invoke: Callable[[NativeShellPolicyRequest], dict[str, Any]],
        envelope: RequestEnvelope,
        guard: Callable[[], None],
    ) -> dict[str, Any]:
        launcher_runtime = native_provider_runtime
        if launcher_runtime is None:
            raise AuthorityDenied("native Shell policy Launcher is unavailable")
        guard()
        return invoke(NativeShellPolicyRequest(
            context=envelope.context,
            runtime_instance=launcher_runtime[0],
            deadline_monotonic=envelope.deadline_monotonic,
            assert_current=guard,
            input=envelope.payload,
        ))

    if native_presentation is not None:
        from tobkiri_host.native_application_presentation import (
            NativeApplicationPresentationBackend,
        )

        manifest, presenter = native_presentation
        for role, function_id, caller_operation, implementation, revision in (
            _PRESENTATION_CALLERS
        ):
            matches = tuple(
                edge for edge in captured_edges
                if (
                    edge.caller.function_id == function_id
                    and edge.caller.operation_id == caller_operation
                    and edge.caller.function_implementation_digest == implementation
                    and edge.caller.contract_revision_digest == revision
                    and edge.binding_key[1:] == _PRESENTATION_OPERATION
                    and edge.target.function_implementation_digest
                    == _PRESENTATION_IMPLEMENTATION
                    and edge.target.contract_revision_digest == _PRESENTATION_CONTRACT_REVISION
                    and edge.resolved_binding.artifact.pack_id == "defaultspack"
                    and edge.resolved_binding.operation.effect_class is EffectClass.PURE
                    and edge.resolved_binding.operation.contract_version == "1.0.0"
                    and is_exact_original_python_edge(
                        edge, _PRESENTATION_FUNCTION, backend="tobkiri.python-pack-v4",
                        execution_kind="pack_vm", domain_kind="pack_vm",
                    )
                )
            )
            if len(matches) != 1:
                continue
            edge = matches[0]
            caller = OpaqueAuthorityRef(edge.caller.principal_id)
            manifest_hex = manifest.removeprefix("sha256:")
            caller_suffix = caller.value.removeprefix("sha256:")[:24]
            native_domain = (
                f"domain.provider.presentation-wasm.{caller_suffix}."
                f"{activation_suffix}.{manifest_hex}"
            )
            native_presentation_bindings[edge.key] = NativeWasmBinding(
                binding=edge.resolved_binding,
                backend=NativeApplicationPresentationBackend(
                    edge.resolved_binding, caller, native_domain, manifest,
                    authority_store=authority_store,
                    execute=partial(execute_native_presentation, presenter, role),
                    capture_current=partial(capture_current_native_presentation, edge),
                ),
                caller_principal=caller,
                domain_id=native_domain,
                executable_digest=manifest,
            )

    def exact_native_shell_policy_edge(
        edge: _CapturedPlanEdge,
        caller_function_id: str,
        caller_operation_id: str,
    ) -> bool:
        binding = edge.resolved_binding
        return (
            edge.caller.function_id == caller_function_id
            and edge.caller.operation_id == caller_operation_id
            and edge.caller.parent_artifact_digest == SHELL_EXECUTE_CALLER_ARTIFACT
            and edge.caller.function_implementation_digest
            == SHELL_EXECUTE_CALLER_IMPLEMENTATION
            and edge.caller.contract_revision_digest
            == SHELL_EXECUTE_CALLER_CONTRACT_REVISION
            and edge.binding_key[1:] == SHELL_POLICY_OPERATION
            and edge.target.function_id == SHELL_POLICY_FUNCTION
            and edge.target.operation_id == SHELL_POLICY_OPERATION[1]
            and edge.target.parent_artifact_digest == SHELL_POLICY_ARTIFACT
            and edge.target.function_implementation_digest == SHELL_POLICY_IMPLEMENTATION
            and edge.target.contract_revision_digest == SHELL_POLICY_CONTRACT_REVISION
            and binding.artifact.pack_id == "rumi_shell_policy_pack"
            and binding.artifact.digest == SHELL_POLICY_ARTIFACT
            and binding.artifact.package_kind is PackageKind.NORMAL
            and binding.function.function_id == SHELL_POLICY_FUNCTION
            and binding.function.implementation_digest == SHELL_POLICY_IMPLEMENTATION
            and binding.operation.contract_id == SHELL_POLICY_OPERATION[0]
            and binding.operation.operation_id == SHELL_POLICY_OPERATION[1]
            and binding.operation.revision_digest == SHELL_POLICY_CONTRACT_REVISION
            and binding.operation.contract_version == "1.0.0"
            and binding.operation.effect_class is EffectClass.READ
            and binding.variant.execution_kind is ExecutionKind.PACK_VM
            and is_exact_original_python_edge(
                edge,
                SHELL_POLICY_FUNCTION,
                backend="tobkiri.python-pack-v4",
                execution_kind="pack_vm",
                domain_kind="dedicated_process",
            )
        )

    if native_shell_policy_port is not None:
        manifest, shell_policy_invoke = native_shell_policy_port
        caller_function_ids = {
            function_id for _, function_id, _ in SHELL_POLICY_CALLERS
        }
        related_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.function_id in caller_function_ids
            and (
                edge.target.function_id == SHELL_POLICY_FUNCTION
                or edge.target.parent_artifact_digest == SHELL_POLICY_ARTIFACT
                or edge.binding_key[1:] == SHELL_POLICY_OPERATION
            )
        )
        if len(related_edges) != len(SHELL_POLICY_CALLERS):
            raise AuthorityDenied("native Shell policy edge pair is incomplete")
        selected_edges: list[_CapturedPlanEdge] = []
        for _, function_id, operation_id in SHELL_POLICY_CALLERS:
            matches = tuple(
                edge for edge in related_edges
                if edge.caller.function_id == function_id
                and edge.caller.operation_id == operation_id
            )
            if len(matches) != 1 or not exact_native_shell_policy_edge(
                matches[0], function_id, operation_id,
            ):
                raise AuthorityDenied("native Shell policy signed edge changed")
            selected_edges.append(matches[0])
        if (
            selected_edges[0].resolved_binding
            != selected_edges[1].resolved_binding
        ):
            raise AuthorityDenied("native Shell policy target binding changed")
        for edge in selected_edges:
            caller = OpaqueAuthorityRef(edge.caller.principal_id)
            caller_suffix = caller.value.removeprefix("sha256:")[:24]
            native_domain = (
                f"domain.provider.shell-policy-wasm.{caller_suffix}."
                f"{activation_suffix}.{manifest.removeprefix('sha256:')}"
            )
            native_shell_policy_edges[edge.key] = edge
            native_shell_policy_bindings[edge.key] = NativeWasmBinding(
                binding=edge.resolved_binding,
                backend=NativeShellPolicyBackend(
                    edge.resolved_binding,
                    caller,
                    native_domain,
                    manifest,
                    authority_store=authority_store,
                    execute=partial(execute_native_shell_policy, shell_policy_invoke),
                    capture_current=partial(capture_current_native_shell_policy, edge),
                ),
                caller_principal=caller,
                domain_id=native_domain,
                executable_digest=manifest,
            )

    from tobkiri_host.native_conversation_complete import (
        CONVERSATION_COMPLETE,
        CONVERSATION_GENERATE,
        NativeConversationCompleteBackend,
        run_conversation_complete,
    )

    native_conversation: NativeWasmBinding | None = None
    native_conversation_edge: _CapturedPlanEdge | None = None
    native_conversation_gateway: _CapturedPlanEdge | None = None
    native_conversation_original_provider: str | None = None
    conversation_complete_route: tuple[_CapturedPlanEdge, _CapturedPlanEdge] | None = None
    supports_conversation_complete_health = (
        getattr(native_provider_snapshot_reader, "supports_conversation_complete_health", False)
        is True
    )
    if native_conversation_port is not None or supports_conversation_complete_health:
        matches = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id in shell_principal_ids
            and edge.caller.function_id == "shell.tauri.default"
            and edge.caller.operation_id == "present"
            and edge.binding_key[1:] == CONVERSATION_COMPLETE
            and edge.target.function_implementation_digest == _CONVERSATION_IMPLEMENTATION
            and edge.target.contract_revision_digest == _CONVERSATION_REVISION
            and edge.resolved_binding.operation.effect_class is EffectClass.PURE
            and edge.resolved_binding.operation.contract_version == "1.0.0"
            and edge.resolved_binding.artifact.pack_id == "defaultspack"
            and is_exact_original_python_edge(
                edge, _CONVERSATION_FUNCTION, backend="tobkiri.python-pack-v4",
                execution_kind="pack_vm", domain_kind="pack_vm",
            )
        )
        if len(matches) == 1:
            edge = matches[0]
            gateway = select_original_chat_edge(
                {edge.target.principal_id}, "rumi_ai_gateway_pack",
                *CONVERSATION_GENERATE, CONVERSATION_GENERATE[1], EffectClass.PRIVILEGED,
            )
            if (
                gateway is not None
                and gateway.target.contract_revision_digest == _CONVERSATION_GATEWAY_REVISION
                and gateway.resolved_binding.operation.contract_version == "1.0.0"
            ):
                conversation_complete_route = (edge, gateway)

    conversation_health_edge = None
    if conversation_complete_route is not None:
        edge, gateway = conversation_complete_route
        if supports_conversation_complete_health:
            conversation_health_edge = select_original_chat_edge(
                {gateway.target.principal_id}, "rumi_provider_registry_pack",
                _PROVIDER_HEALTH_CONTRACT, f"{_PROVIDER_HEALTH_OPERATION}.generate",
                _PROVIDER_HEALTH_FUNCTION, EffectClass.PRIVILEGED,
            )
        if native_conversation_port is not None:
            manifest, _ = native_conversation_port
            caller = OpaqueAuthorityRef(edge.caller.principal_id)
            caller_suffix = caller.value.removeprefix("sha256:")[:24]
            native_domain = (
                f"domain.provider.conversation-wasm.{caller_suffix}."
                f"{activation_suffix}.{manifest.removeprefix('sha256:')}"
            )
            native_conversation = NativeWasmBinding(
                binding=edge.resolved_binding,
                backend=NativeConversationCompleteBackend(
                    edge.resolved_binding, caller, native_domain, manifest,
                    authority_store=authority_store,
                    execute=lambda envelope, guard: execute_native_conversation(envelope, guard),
                    capture_current=lambda envelope: capture_current_native_conversation(envelope),
                ),
                caller_principal=caller,
                domain_id=native_domain,
                executable_digest=manifest,
            )
            native_conversation_edge = edge
            native_conversation_gateway = gateway

    from tobkiri_host.native_workflow_messages import (
        WORKFLOW_CALLER_ARTIFACT,
        WORKFLOW_CALLER_IMPLEMENTATION,
        WORKFLOW_CALLER_REVISION,
        WORKFLOW_MESSAGES,
        WORKFLOW_MESSAGES_ARTIFACT,
        WORKFLOW_MESSAGES_FUNCTION,
        WORKFLOW_MESSAGES_IMPLEMENTATION,
        WORKFLOW_MESSAGES_REVISION,
        NativeWorkflowMessagesBackend,
    )

    native_workflow_messages: NativeWasmBinding | None = None
    native_workflow_messages_original_provider: str | None = None
    workflow_entry_priority = ("run.advance", "run.step.execute", "run.step.resume", "run.step.retry")
    workflow_entry_principals = {
        edge.target.principal_id for edge in captured_edges
        if edge.caller.principal_id in shell_principal_ids
        and edge.binding_key[1] == "tobkiri.workflow.v4"
        and edge.target.operation_id in workflow_entry_priority
    }
    workflow_messages_candidates = tuple(
        edge for edge in captured_edges
        if edge.caller.function_id == "tobkiri.workflow.provider"
        and edge.caller.principal_id in workflow_entry_principals
        and edge.caller.parent_artifact_digest == WORKFLOW_CALLER_ARTIFACT
        and edge.caller.function_implementation_digest == WORKFLOW_CALLER_IMPLEMENTATION
        and edge.caller.contract_revision_digest == WORKFLOW_CALLER_REVISION
        and edge.binding_key[1:] == WORKFLOW_MESSAGES
        and edge.target.parent_artifact_digest == WORKFLOW_MESSAGES_ARTIFACT
        and edge.target.function_implementation_digest == WORKFLOW_MESSAGES_IMPLEMENTATION
        and edge.target.contract_revision_digest == WORKFLOW_MESSAGES_REVISION
        and edge.resolved_binding.operation.effect_class is EffectClass.PURE
        and edge.resolved_binding.operation.contract_version == "1.0.0"
        and edge.resolved_binding.artifact.pack_id == "tobkiri_conversation_orchestration_pack"
        and is_exact_original_python_edge(
            edge, WORKFLOW_MESSAGES_FUNCTION, backend="tobkiri.python-pack-v4",
            execution_kind="pack_vm", domain_kind="pack_vm",
        )
    )
    # Workflow attempt contexts use one canonical coordinator principal,
    # including when the live parent is a different admitted Workflow entry.
    native_workflow_messages_edge = None
    for operation_id in workflow_entry_priority:
        matching = tuple(
            edge for edge in workflow_messages_candidates if edge.caller.operation_id == operation_id
        )
        if matching:
            if len(matching) == 1:
                native_workflow_messages_edge = matching[0]
            break
    if native_workflow_messages_port is not None and native_workflow_messages_edge is not None:
        manifest, _ = native_workflow_messages_port
        caller = OpaqueAuthorityRef(native_workflow_messages_edge.caller.principal_id)
        caller_suffix = caller.value.removeprefix("sha256:")[:24]
        native_domain = (
            f"domain.provider.workflow-messages-wasm.{caller_suffix}."
            f"{activation_suffix}.{manifest.removeprefix('sha256:')}"
        )
        binding = native_workflow_messages_edge.resolved_binding
        native_workflow_messages = NativeWasmBinding(
            binding=binding,
            backend=NativeWorkflowMessagesBackend(
                binding, caller, native_domain, manifest, authority_store=authority_store,
                execute=lambda envelope, guard: execute_native_workflow_messages(envelope, guard),
                capture_current=lambda envelope: capture_current_native_workflow_messages(envelope),
            ),
            caller_principal=caller,
            domain_id=native_domain,
            executable_digest=manifest,
        )

    native_nested_wasm_bindings: dict[
        tuple[str, str, str, str, str, str], NativeWasmBinding
    ] = {}
    native_nested_wasm_authorities: dict[str, tuple[str, str]] = {}
    media_workspace_routes: list[_MediaWorkspaceRoute] = []

    def add_native_nested_wasm(
        edge: _CapturedPlanEdge,
        child: _CapturedPlanEdge,
        manifest: str,
        role: str,
        backend: type[NativeWasmInvocationBackend],
        execute: Callable[
            [RequestEnvelope, _CapturedPlanEdge, _CapturedPlanEdge, Callable[[], None]],
            dict[str, Any],
        ],
    ) -> None:
        caller = OpaqueAuthorityRef(edge.caller.principal_id)
        caller_suffix = caller.value.removeprefix("sha256:")[:24]
        domain = (
            f"domain.provider.{role}-wasm.{caller_suffix}."
            f"{activation_suffix}.{manifest.removeprefix('sha256:')}"
        )
        binding = edge.resolved_binding
        native_nested_wasm_bindings[edge.key] = NativeWasmBinding(
            binding=binding,
            backend=backend(
                binding, caller, domain, manifest, authority_store=authority_store,
                execute=lambda envelope, guard: execute(envelope, edge, child, guard),
                capture_current=lambda envelope: capture_current_native_nested_wasm(
                    envelope, edge, child,
                ),
            ),
            caller_principal=caller,
            domain_id=domain,
            executable_digest=manifest,
        )

    def mcp_gateway_caller_is_original(edge: _CapturedPlanEdge) -> bool:
        caller = edge.caller
        return (
            caller.principal_id in shell_principal_ids
            and caller.function_id == "shell.tauri.default"
            and caller.operation_id == "present"
        ) or (
            caller.function_id == MCP_EXECUTOR_FUNCTION
            and caller.operation_id == MCP_EXECUTOR_OPERATION
            and caller.parent_artifact_digest == MCP_EXECUTOR_ARTIFACT
            and caller.function_implementation_digest == MCP_EXECUTOR_IMPLEMENTATION
            and caller.contract_revision_digest == MCP_EXECUTOR_REVISION
        )

    if native_mcp_gateway_port is not None:
        manifest, _ = native_mcp_gateway_port
        for mcp_edge in captured_edges:
            binding = mcp_edge.resolved_binding
            if not (
                mcp_gateway_caller_is_original(mcp_edge)
                and mcp_edge.binding_key[1:] == MCP_GATEWAY_OPERATION
                and binding.artifact.pack_id == MCP_GATEWAY_PACK
                and binding.artifact.digest == MCP_GATEWAY_ARTIFACT
                and binding.artifact.package_kind is PackageKind.NORMAL
                and binding.function.implementation_digest == MCP_GATEWAY_IMPLEMENTATION
                and binding.operation.revision_digest == MCP_GATEWAY_REVISION
                and binding.operation.contract_version == "1.0.0"
                and is_exact_original_python_edge(
                    mcp_edge, MCP_GATEWAY_FUNCTION, backend="tobkiri.python-pack-v4",
                    execution_kind="pack_vm",
                )
            ):
                continue
            calls = tuple(
                child for child in captured_edges
                if child.caller.principal_id == mcp_edge.target.principal_id
                and child.binding_key[1:] == MCP_HOST_OPERATION
                and child.resolved_binding.artifact.pack_id == MCP_HOST_PACK
                and child.resolved_binding.artifact.digest == MCP_HOST_ARTIFACT
                and child.resolved_binding.artifact.package_kind is PackageKind.HOST_EXTENSION
                and child.resolved_binding.function.implementation_digest
                == MCP_HOST_IMPLEMENTATION
                and child.resolved_binding.operation.revision_digest == MCP_HOST_REVISION
                and child.resolved_binding.operation.contract_version == "1.0.0"
                and is_exact_original_python_edge(child, MCP_HOST_FUNCTION)
            )
            if len(calls) != 1:
                continue
            add_native_nested_wasm(
                mcp_edge, calls[0], manifest, "mcp-gateway", NativeMcpGatewayBackend,
                lambda envelope, edge, call, guard: execute_native_mcp_gateway(
                    envelope, edge, call, guard,
                ),
            )

    if native_media_inspect_port is not None:
        manifest, _ = native_media_inspect_port
        for media_edge in captured_edges:
            binding = media_edge.resolved_binding
            if not (
                media_edge.caller.principal_id in shell_principal_ids
                and media_edge.caller.function_id == "shell.tauri.default"
                and media_edge.caller.operation_id == "present"
                and media_edge.binding_key[1:] == MEDIA_OPERATION
                and binding.artifact.pack_id == MEDIA_PACK
                and binding.artifact.digest == MEDIA_ARTIFACT
                and binding.artifact.package_kind is PackageKind.NORMAL
                and binding.function.implementation_digest == MEDIA_IMPLEMENTATION
                and binding.operation.revision_digest == MEDIA_REVISION
                and binding.operation.contract_version == "1.0.0"
                and binding.operation.effect_class is EffectClass.READ
                and is_exact_original_python_edge(
                    media_edge, MEDIA_FUNCTION, backend="tobkiri.python-pack-v4",
                    execution_kind="pack_vm",
                )
            ):
                continue
            reads = tuple(
                child for child in captured_edges
                if child.caller.principal_id == media_edge.target.principal_id
                and child.binding_key[1:] == MEDIA_FILE_OPERATION
                and child.resolved_binding.artifact.pack_id == MEDIA_FILE_PACK
                and child.resolved_binding.artifact.package_kind is PackageKind.HOST_EXTENSION
                and (
                    child.resolved_binding.artifact.digest,
                    child.resolved_binding.function.implementation_digest,
                ) in MEDIA_FILE_RELEASES
                and child.resolved_binding.operation.revision_digest == MEDIA_FILE_REVISION
                and child.resolved_binding.operation.contract_version == "1.0.0"
                and child.resolved_binding.operation.effect_class is EffectClass.PRIVILEGED
                and is_exact_original_python_edge(child, MEDIA_FILE_FUNCTION)
            )
            if len(reads) != 1:
                continue
            file_read = reads[0]
            workspace_reads = tuple(
                child for child in captured_edges
                if child.caller.principal_id == file_read.target.principal_id
                and child.binding_key[1:] == MEDIA_WORKSPACE_OPERATION
                and child.resolved_binding.artifact.pack_id == MEDIA_WORKSPACE_PACK
                and child.resolved_binding.artifact.digest == MEDIA_WORKSPACE_ARTIFACT
                and child.resolved_binding.artifact.package_kind is PackageKind.HOST_EXTENSION
                and child.resolved_binding.function.implementation_digest
                == MEDIA_WORKSPACE_IMPLEMENTATION
                and child.resolved_binding.operation.revision_digest == MEDIA_WORKSPACE_REVISION
                and child.resolved_binding.operation.contract_version == "1.0.0"
                and child.resolved_binding.operation.effect_class is EffectClass.PRIVILEGED
                and is_exact_original_python_edge(child, MEDIA_WORKSPACE_FUNCTION)
            )
            if len(workspace_reads) == 1:
                add_native_nested_wasm(
                    media_edge, file_read, manifest, "media-inspect", NativeMediaInspectBackend,
                    lambda envelope, edge, call, guard: execute_native_media_inspect(
                        envelope, edge, call, guard,
                    ),
                )
                file_release = (
                    file_read.resolved_binding.artifact.digest,
                    file_read.resolved_binding.function.implementation_digest,
                )
                if file_release in (
                    MEDIA_FILE_LIST_SNAPSHOTS_RELEASE, MEDIA_FILE_RAW_READ_RELEASE,
                    MEDIA_FILE_STAT_RELEASE, *MEDIA_FILE_NATIVE_WORKSPACE_RELEASES,
                ):
                    effects = set()
                    if (
                        file_release != MEDIA_FILE_LIST_SNAPSHOTS_RELEASE
                        and native_media_file_read_port is not None
                        and native_media_file_read_port[0] == manifest
                    ):
                        effects.add("read")
                    if (
                        file_release in (
                            MEDIA_FILE_STAT_RELEASE, *MEDIA_FILE_NATIVE_WORKSPACE_RELEASES,
                        )
                        and native_media_file_stat_port is not None
                        and native_media_file_stat_port[0] == manifest
                    ):
                        effects.add("stat")
                    media_workspace_routes.append(_MediaWorkspaceRoute(
                        media=media_edge, file=file_read, workspace=workspace_reads[0],
                        native_effects=frozenset(effects),
                        native_workspace=file_release in MEDIA_FILE_NATIVE_WORKSPACE_RELEASES,
                    ))

    def physical_wasm_for_edge(edge: _CapturedPlanEdge) -> NativeWasmBinding | None:
        if edge is ordinary_orchestration_edge:
            return native_saved_execution
        if edge is native_conversation_edge:
            return native_conversation
        if edge is native_workflow_messages_edge:
            return native_workflow_messages
        native_shell_policy = native_shell_policy_bindings.get(edge.key)
        if native_shell_policy is not None:
            return native_shell_policy
        return native_nested_wasm_bindings.get(edge.key) or native_presentation_bindings.get(
            edge.key
        )

    def physical_authority_edges() -> Iterator[
        tuple[_CapturedPlanEdge, NativeWasmBinding | None, CalendarSavedCaller | None]
    ]:
        for edge in sorted(captured_edges, key=lambda item: item.key):
            yield edge, physical_wasm_for_edge(edge), None
            if edge is calendar_orchestration_edge:
                # Keep the original PackVM Provider for pre-claim fallback.
                for caller, native in tuple(native_calendar_saved_executions.items()):
                    yield edge, native, caller

    selected_backend_registry = BackendRegistry(registered_backends)
    for captured_edge, physical_wasm, calendar_caller in physical_authority_edges():
        if captured_edge.resolved_binding.operation.contract_id in _CONTROL_CONTRACTS:
            continue
        resolved_binding = captured_edge.resolved_binding
        target = captured_edge.target
        is_host_extension = resolved_binding.artifact.package_kind is PackageKind.HOST_EXTENSION
        if is_host_extension:
            _validate_host_provider_bindings(
                resolved_binding.function.function_id,
                (resolved_binding,),
            )
            target_domain = _execution_domain(
                domain_id=(
                    f"domain.provider.{target.principal_id.removeprefix('sha256:')[:24]}."
                    f"{activation_suffix}"
                ),
                principal=target,
                active=active,
                boundary=DomainBoundary.DEDICATED_PROCESS,
                channel_seed=(
                    f"host-extension-provider:{resolved_binding.operation.contract_id}:"
                    f"{resolved_binding.operation.operation_id}"
                ),
            )
            _register_exact_domain(
                authority_store,
                authority_control,
                target_domain,
                session_id=(
                    f"session.provider.host-extension."
                    f"{target.principal_id.removeprefix('sha256:')[:24]}."
                    f"{activation_suffix}"
                ),
                principal=target,
            )
            records = _commit_plan_authority(
                authority_store,
                authority_control,
                active=active,
                caller=captured_edge.caller,
                target=target,
                contract_id=resolved_binding.operation.contract_id,
                caller_publisher_lineage=shell.publisher_lineage,
                target_publisher_lineage=resolved_binding.artifact.publisher_lineage,
                target_domain=target_domain,
                scope=captured_edge.ceilings.caller_effect,
                authority_label="profile-host-extension",
                authority_mode=captured_edge.authority_mode,
                host_extension_binding=resolved_binding,
            )
            profile_edge_authority_records[captured_edge.binding_key] = records
            if captured_edge.key in reviewer_gateway_edges:
                runtime.composition.resolver.bind_provider_authority(captured_edge.key, records[0])
            approved_host_binding_keys.add(captured_edge.binding_key)
            dynamic_domain_ids[
                (
                    resolved_binding.operation.contract_id,
                    resolved_binding.operation.operation_id,
                    target.principal_id,
                )
            ] = target_domain.domain_id
            continue

        if resolved_binding.variant.execution_kind not in {
            ExecutionKind.PACK_VM,
            ExecutionKind.WASM,
        }:
            continue
        if physical_wasm is not None:
            backend = physical_wasm.backend
        else:
            try:
                backend = selected_backend_registry.select(resolved_binding)
            except Exception:
                # A selected isolated backend remains visible in the catalog but
                # receives no authority until it is authenticated and ready.
                continue
            if not callable(getattr(backend, "bind_target_domain_resolver", None)):
                continue
        provenance_valid, approval_pack_id = _packvm_approval_provenance(
            caller_artifact_digest=captured_edge.caller.parent_artifact_digest,
            target_pack_id=resolved_binding.artifact.pack_id,
            optional_pack_ids=optional_pack_ids,
            pack_ids_by_artifact_digest=pack_ids_by_artifact_digest,
            approval_roots_by_pack=approval_roots_by_pack,
        )
        if not provenance_valid:
            native_presentation_bindings.pop(captured_edge.key, None)
            native_nested_wasm_bindings.pop(captured_edge.key, None)
            if captured_edge is native_conversation_edge:
                native_conversation = None
            if captured_edge is native_workflow_messages_edge:
                native_workflow_messages = None
            if captured_edge is calendar_orchestration_edge:
                native_calendar_saved_executions.clear()
            continue
        pack_approval_revision: str | None = None
        if approval_pack_id is not None:
            try:
                pack_approval = capture_valid_pack_approval(approval_pack_id)
                pack_approval_revision = str(pack_approval["approval_revision"])
            except Exception:
                # A selected Pack can remain in an immutable historical Plan,
                # but a missing, stale, corrupt, or revoked approval must never
                # recreate runtime authority for it.
                native_presentation_bindings.pop(captured_edge.key, None)
                native_nested_wasm_bindings.pop(captured_edge.key, None)
                if captured_edge is native_conversation_edge:
                    native_conversation = None
                if captured_edge is native_workflow_messages_edge:
                    native_workflow_messages = None
                if captured_edge is calendar_orchestration_edge:
                    native_calendar_saved_executions.clear()
                continue
            captured_dynamic_approvals[approval_pack_id] = pack_approval_revision
        execution_kind = backend.status.execution_kind
        authority_label = (
            "profile-pack-vm"
            if resolved_binding.variant.execution_kind is ExecutionKind.PACK_VM
            else "profile-wasm-component"
        )
        target_domain = _execution_domain(
            domain_id=(
                physical_wasm.domain_id if physical_wasm is not None else
                f"domain.provider.{target.principal_id.removeprefix('sha256:')[:24]}.{activation_suffix}"
            ),
            principal=target,
            active=active,
            boundary=(
                DomainBoundary.DEDICATED_PROCESS
                if execution_kind is ExecutionKind.PACK_VM
                else DomainBoundary.WASM_COMPONENT
            ),
            channel_seed=(
                f"{execution_kind.value}-provider:{resolved_binding.operation.contract_id}:"
                f"{resolved_binding.operation.operation_id}"
            ),
        )
        _register_exact_domain(
            authority_store,
            authority_control,
            target_domain,
            session_id=(
                f"session.{physical_wasm.domain_id}" if physical_wasm is not None else
                f"session.provider.{execution_kind.value}."
                f"{target.principal_id.removeprefix('sha256:')[:24]}.{activation_suffix}"
            ),
            principal=target,
        )
        records = _commit_plan_authority(
            authority_store,
            authority_control,
            active=active,
            caller=captured_edge.caller,
            target=target,
            contract_id=resolved_binding.operation.contract_id,
            caller_publisher_lineage=shell.publisher_lineage,
            target_publisher_lineage=resolved_binding.artifact.publisher_lineage,
            target_domain=target_domain,
            scope=captured_edge.ceilings.caller_effect,
            authority_label=authority_label,
            authority_mode=captured_edge.authority_mode,
            pack_approval_revision=pack_approval_revision,
            execution_provider_label=(
                (
                    "profile-saved-wasm-"
                    if physical_wasm is native_saved_execution
                    else f"profile-{calendar_caller}-saved-wasm-"
                    if calendar_caller is not None
                    else "profile-conversation-wasm-"
                    if physical_wasm is native_conversation
                    else "profile-workflow-messages-wasm-"
                    if physical_wasm is native_workflow_messages
                    else (
                        "profile-media-inspect-wasm-"
                        if resolved_binding.artifact.pack_id == MEDIA_PACK
                        else "profile-mcp-gateway-wasm-"
                    )
                    if physical_wasm is native_nested_wasm_bindings.get(captured_edge.key)
                    else "profile-presentation-wasm-"
                ) + physical_wasm.executable_digest[7:31]
                if physical_wasm is not None else None
            ),
            attach_legacy_provider=(
                physical_wasm is None and (
                    captured_edge is calendar_orchestration_edge
                    or captured_edge is native_workflow_messages_edge
                )
            ),
        )
        profile_edge_authority_records.setdefault(captured_edge.binding_key, records)
        if physical_wasm is None:
            target_backend_digests[target.principal_id] = backend.status.backend_digest
        else:
            _, logical_grant = records
            if logical_grant is None:
                raise AuthorityDenied("native Wasm original Profile Grant is unavailable")
            original_provider = "provider." + logical_grant.grant_id.removeprefix("grant.")
            if physical_wasm is native_saved_execution:
                native_saved_original_provider = original_provider
            elif calendar_caller is not None:
                native_calendar_saved_original_provider = original_provider
            elif physical_wasm is native_conversation:
                native_conversation_original_provider = original_provider
            elif physical_wasm is native_workflow_messages:
                native_workflow_messages_original_provider = original_provider
            elif physical_wasm is native_nested_wasm_bindings.get(captured_edge.key):
                native_nested_wasm_authorities[physical_wasm.domain_id] = (
                    original_provider, logical_grant.grant_id,
                )
            elif any(
                physical_wasm is native
                for native in native_shell_policy_bindings.values()
            ):
                native_shell_policy_original_authorities[physical_wasm.domain_id] = (
                    original_provider,
                    logical_grant.grant_id,
                )
            else:
                native_presentation_original_providers[physical_wasm.domain_id] = (
                    original_provider
                )

    # An optional Pack approval is part of the captured runtime boundary even
    # when its selected PackVM backend is unavailable.  The absence of a
    # backend must suppress grants and providers, but it must not turn a
    # mutable approval into an uncaptured dependency of this session.
    for pack_id in sorted(optional_pack_ids):
        if pack_id in captured_dynamic_approvals:
            continue
        try:
            pack_approval = capture_valid_pack_approval(pack_id)
        except Exception:
            continue
        captured_dynamic_approvals[pack_id] = str(pack_approval["approval_revision"])

    def authority_target_domain(binding: ResolvedOperationBinding) -> str:
        target_suffix = binding.principal_ref.value.removeprefix("sha256:")[:24]
        domain_id = f"domain.provider.{target_suffix}.{activation_suffix}"
        domain = authority_store.get_domain(domain_id)
        if domain is None or not any(
            principal.principal_id == binding.principal_ref.value for principal in domain.principals
        ):
            raise AuthorityDenied(
                "production isolated target domain is not registered by Authority"
            )
        return domain_id

    # The bridge is Host-owned and receives only an authenticated outer
    # RequestEnvelope from the VZ supervisor.  The callback is intentionally
    # closed over the immutable capture; it never accepts caller, profile,
    # session, contract, provider, or plan identity from the guest.
    dispatch_holder: list[V4DispatchSession] = []
    bridge_targets = _bridge_targets_by_outer_edge(captured_edges)
    bridge_budget_registry = PackVMBridgeBudgetRegistry()

    def resolve_bridge_outer(outer_request: object) -> _CapturedPlanEdge:
        """Resolve bridge authority only from the captured authenticated outer edge."""
        deadline = getattr(outer_request, "deadline_monotonic", None)
        cancellation = getattr(outer_request, "cancellation_requested", None)
        if (
            not isinstance(deadline, (int, float))
            or isinstance(deadline, bool)
            or not math.isfinite(deadline)
            or deadline <= time.monotonic()
            or type(cancellation) is not threading.Event
            or cancellation.is_set()
        ):
            raise AuthorityDenied("PackVM capability bridge outer budget is invalid")
        outer_context = getattr(outer_request, "context", None)
        outer_target = getattr(
            getattr(outer_request, "target_principal", None),
            "value",
            None,
        )
        outer_domain = getattr(
            getattr(outer_request, "target_domain", None),
            "value",
            None,
        )
        outer_caller = getattr(
            getattr(outer_context, "caller_principal", None),
            "value",
            None,
        )
        if not isinstance(outer_target, str):
            raise AuthorityDenied("PackVM capability bridge target identity is invalid")
        outer_edge = next(
            (
                edge
                for edge in captured_edges
                if edge.resolved_binding.operation.contract_id
                == getattr(outer_request, "contract_id", None)
                and edge.resolved_binding.operation.operation_id
                == getattr(outer_request, "operation_id", None)
                and edge.target.principal_id == outer_target
                and edge.caller.principal_id == outer_caller
            ),
            None,
        )
        if outer_edge is None or outer_edge.key not in bridge_targets:
            raise AuthorityDenied("PackVM capability bridge outer edge is not selected")
        physical_wasm = physical_wasm_for_edge(outer_edge)
        if outer_edge is calendar_orchestration_edge:
            physical_wasm = calendar_saved_execution_for_domain(outer_domain)
        if physical_wasm is None:
            expected_target_domain = authority_target_domain(outer_edge.resolved_binding)
            expected_target_backend_digest = target_backend_digests.get(outer_target)
        else:
            expected_target_domain = physical_wasm.domain_id
            expected_target_backend_digest = physical_wasm.backend_digest
        if (
            outer_target != outer_edge.target.principal_id
            or outer_domain != expected_target_domain
            or outer_caller != outer_edge.caller.principal_id
            or getattr(outer_request, "contract_version", None)
            != outer_edge.resolved_binding.operation.contract_version
            or getattr(outer_context, "profile_id", None) != profile["profile_id"]
            or getattr(outer_context, "profile_revision", "") not in {"", plan["profile_revision"]}
            or getattr(outer_context, "activation_id", None) != active.activation["activation_id"]
            or getattr(outer_context, "activation_digest", None)
            != canonical_digest(active.activation)
            or getattr(outer_context, "plan_digest", None) != plan["plan_digest"]
            or getattr(outer_context, "security_epoch", None) != active.activation["security_epoch"]
            or getattr(outer_context, "fencing_token", None) != active.activation["fencing_token"]
            or getattr(outer_context, "profile_authority_digest", None)
            != active.activation["profile_authority_snapshot_digest"]
            or getattr(outer_context, "target_domain_id", None) != expected_target_domain
            or getattr(outer_context, "target_backend_digest", None)
            != expected_target_backend_digest
        ):
            raise AuthorityDenied("PackVM capability bridge outer identity is invalid")
        return outer_edge

    def invoke_bridge_provider(
        outer_request: object,
        outer_edge: _CapturedPlanEdge,
        bridge_edge: _CapturedPlanEdge,
        request: Mapping[str, Any],
        *,
        parent_cancellation_proof: NestedCancellationProof | None,
        result_projector: Callable[[Mapping[str, Any]], Mapping[str, Any]] | None = None,
        result_document_encoder: Callable[[Mapping[str, Any]], bytes] | None = None,
        timeout_ms: int | None = None,
        linked_parent_conversation_id: str | None = None,
    ) -> dict[str, Any]:
        """Invoke the selected Provider with one Host session and original budget."""
        outer_context = getattr(outer_request, "context", None)
        if not dispatch_holder:
            raise AuthorityDenied("PackVM capability bridge is not initialized")
        dispatch = dispatch_holder[0]
        dispatch.assert_current()
        authority_target_domain(bridge_edge.resolved_binding)
        if target_backend_digests.get(bridge_edge.target.principal_id) is None:
            raise AuthorityDenied("PackVM capability bridge target is not ready")
        request_id = getattr(outer_context, "request_id", None)
        if not isinstance(request_id, str) or not request_id or len(request_id) > 160:
            raise AuthorityDenied("PackVM capability bridge request identity is invalid")
        # This session identity is generated in the Host.  The guest nonce
        # binds its continuation but never becomes an Authority session id.
        bridge_session_id = f"session.packvm-bridge.{request_id}.{secrets.token_hex(16)}"
        parent_deadline = getattr(outer_request, "deadline_monotonic", None)
        if parent_deadline is None:
            raise AuthorityDenied("PackVM capability bridge outer deadline is missing")
        parent_cancellation = getattr(outer_request, "cancellation_requested", None)
        if type(parent_cancellation) is not threading.Event:
            raise AuthorityDenied("PackVM capability bridge cancellation signal is missing")
        bridge_authority_session_id = bind_nested_session(
            bridge_session_id,
            outer_edge.target.principal_id,
            presentation_owner_for(outer_request),
            parent_invocation=capture_invocation_scope(outer_request),
        )
        bridge_phase = "finite_source"
        try:
            if linked_parent_conversation_id is not None:
                linked_read = _LINKED_PARENT_READ.get()
                if linked_read is not None:
                    linked_read.bind_dispatch(
                        outer_request, linked_parent_conversation_id,
                        bridge_authority_session_id,
                    )
            from contextlib import nullcontext
            from tobkiri_host.finite_chat_dispatch import finite_saved_chat_source
            finite_source = (
                finite_saved_chat_source(
                    capture_invocation_scope(outer_request),
                    parent_cancellation_proof,
                    request,
                    presentation_owner_for(outer_request),
                )
                if (bridge_edge.resolved_binding.operation.contract_id,
                    bridge_edge.resolved_binding.operation.operation_id) == (
                        "tobkiri.service.tool.invoke.v1", "rumi_tool_broker_pack.tool-invoke")
                and request.get("tool_id") == "chat_send_message"
                else nullcontext()
            )
            with finite_source:
                bridge_phase = "provider_dispatch"
                provider_result = dispatch.invoke(
                    bridge_edge.resolved_binding.operation.contract_id,
                    bridge_edge.resolved_binding.operation.operation_id,
                    {**dict(request), "_session_id": bridge_session_id},
                    parent_deadline_monotonic=parent_deadline,
                    timeout_ms=timeout_ms,
                    parent_cancellation=parent_cancellation,
                    parent_cancellation_proof=parent_cancellation_proof,
                    inline_parent_scope=capture_invocation_scope(outer_request),
                )
            bridge_phase = "result_shape"
            if not isinstance(provider_result, Mapping):
                raise TypeError("verified Provider capability returned a non-object")
            if result_document_encoder is not None:
                bridge_phase = "result_encoding"
                return {"status": "ok", "value": result_document_encoder(provider_result)}
            if result_projector is not None:
                bridge_phase = "result_projection"
                provider_result = result_projector(provider_result)
            bridge_phase = "result_encoding"
            result = {"status": "ok", "value": dict(provider_result)}
            if len(canonical_json(result)) > _PACKVM_BRIDGE_MAX_RESULT_BYTES:
                raise ValueError("verified Provider capability result is too large")
        except Exception as error:
            # Do not project provider/backend details through the PackVM ABI.
            # The guest receives a typed, bounded result it can safely render.
            from .bridge_diagnostics import record_bridge_failure

            record_bridge_failure(
                error,
                request_id=request_id,
                phase=bridge_phase,
                contract_id=bridge_edge.resolved_binding.operation.contract_id,
                operation_id=bridge_edge.resolved_binding.operation.operation_id,
            )
            result = _provider_unavailable_bridge_result(error)
        finally:
            release_nested_session(bridge_session_id, bridge_authority_session_id)
        return result

    def capability_bridge(
        outer_request: object,
        bridge_request: Mapping[str, Any],
        parent_cancellation_proof: NestedCancellationProof | None = None,
    ) -> Mapping[str, Any]:
        outer_edge = resolve_bridge_outer(outer_request)

        expected_fields = {
            "kind",
            "protocol",
            "version",
            "target",
            "request",
            "request_digest",
            "continuation",
        }
        target = bridge_request.get("target")
        request = bridge_request.get("request")
        continuation = bridge_request.get("continuation")
        bridge_candidates = bridge_targets[outer_edge.key]
        if outer_edge is native_conversation_edge and native_conversation is not None:
            if native_conversation_gateway not in bridge_candidates:
                raise AuthorityDenied("native Conversation Gateway edge is unavailable")
            bridge_candidates = (native_conversation_gateway,)
        bridge_edge, expected_bridge_target = _resolve_packvm_bridge_target(
            bridge_candidates,
            target,
        )
        if (
            set(bridge_request) != expected_fields
            or bridge_request.get("kind") != "tobkiri.packvm.bridge.request.v1"
            or bridge_request.get("protocol") != _PACKVM_BRIDGE_PROTOCOL
            or bridge_request.get("version") != 1
            or not isinstance(target, Mapping)
            or dict(target) != expected_bridge_target
            or not isinstance(request, Mapping)
            or not isinstance(bridge_request.get("request_digest"), str)
            or not isinstance(continuation, Mapping)
        ):
            raise AuthorityDenied("PackVM capability bridge request is invalid")

        try:
            if len(canonical_json(request)) > _PACKVM_BRIDGE_MAX_REQUEST_BYTES or bridge_request[
                "request_digest"
            ] != canonical_digest(request):
                raise AuthorityDenied("PackVM capability bridge request is invalid")
            runtime.composition.catalog.validate_input(
                bridge_edge.resolved_binding,
                request,
            )
        except AuthorityDenied:
            raise
        except Exception as error:
            raise AuthorityDenied("PackVM capability bridge request is invalid") from error

        checked_continuation = _validate_packvm_bridge_continuation(
            continuation,
            operation_id=outer_edge.resolved_binding.operation.operation_id,
            target=expected_bridge_target,
            request_digest=str(bridge_request["request_digest"]),
        )
        nonce = str(checked_continuation["nonce"])

        budget_admission = bridge_budget_registry.admit(
            outer_request,
            bridge_edge.resolved_binding.operation.contract_id,
            request,
        )
        result = invoke_bridge_provider(
            outer_request,
            outer_edge,
            bridge_edge,
            request,
            parent_cancellation_proof=parent_cancellation_proof,
        )
        bridge_budget_registry.record(budget_admission, result)

        response = {
            "kind": "tobkiri.packvm.bridge.result.v1",
            "protocol": _PACKVM_BRIDGE_PROTOCOL,
            "version": 1,
            "operation_id": outer_edge.resolved_binding.operation.operation_id,
            "nonce": nonce,
            "target": expected_bridge_target,
            "request_digest": bridge_request["request_digest"],
            "result": result,
        }
        response["result_digest"] = canonical_digest(response["result"])
        if len(canonical_json(response)) > _PACKVM_BRIDGE_MAX_RESULT_BYTES:
            response["result"] = _provider_unavailable_bridge_result()
            response["result_digest"] = canonical_digest(response["result"])
        return response

    from .saved_bridge import (
        ALLOWED_TARGETS,
        TARGETS as SAVED_BRIDGE_TARGETS,
        SavedBridgeCallbacks,
        _LINKED_PARENT_READ,
        project_saved_ai_result,
        project_saved_tool_result,
    )

    saved_bridge_cancellation_proof: contextvars.ContextVar[
        NestedCancellationProof | None
    ] = contextvars.ContextVar(
        "saved_bridge_cancellation_proof",
        default=None,
    )

    def saved_target(outer_request: object, target: tuple[str, str]) -> _CapturedPlanEdge:
        outer_edge = resolve_bridge_outer(outer_request)
        if (
            outer_edge.resolved_binding.operation.contract_id != SAVED_CONVERSATION_CONTRACT
            or outer_edge.resolved_binding.operation.operation_id != SAVED_CONVERSATION_OPERATION
            or target not in ALLOWED_TARGETS
        ):
            raise AuthorityDenied("saved bridge outer operation is not selected")
        candidates = tuple(
            edge for edge in bridge_targets[outer_edge.key]
            if (edge.resolved_binding.operation.contract_id,
                edge.resolved_binding.operation.operation_id) == target
        )
        if len(candidates) != 1:
            raise AuthorityDenied("saved bridge target is missing or ambiguous")
        edge = candidates[0]
        if not dispatch_holder:
            raise AuthorityDenied("saved bridge dispatch is not initialized")
        dispatch_holder[0].assert_current()
        authority_target_domain(edge.resolved_binding)
        if target_backend_digests.get(edge.target.principal_id) is None:
            raise AuthorityDenied("saved bridge target backend is unavailable")
        return edge

    def require_saved_targets(outer_request: object, targets: tuple[tuple[str, str], ...]) -> None:
        # A batch only inspects the selected targets. Check the shared capture
        # at entry and exit while still verifying every selected target domain.
        traversal = (
            _capture_guard_traversal(assert_current_capture)
            if len(targets) > 2 else nullcontext()
        )
        with traversal:
            for target in targets:
                saved_target(outer_request, target)

    def saved_dispatch(
        outer_request: object, target: tuple[str, str], payload: Mapping[str, Any],
    ) -> Mapping[str, Any]:
        edge = saved_target(outer_request, target)
        if "profile_id" in payload or "_session_id" in payload:
            raise AuthorityDenied("saved bridge payload cannot select Host identity")
        arguments = dict(payload)
        if target[0] == "tobkiri.action.message.manage.v1" and payload.get("operation") == "append":
            initial = getattr(outer_request, "payload", None)
            if not isinstance(initial, Mapping):
                raise AuthorityDenied("saved bridge initial input is missing")
            arguments["operation"] = "append_saved"
            arguments["saved_input"] = validate_saved_conversation_input(initial)
        if target[0] in {"tobkiri.resource.conversation.v1", "tobkiri.action.message.manage.v1", "tobkiri.resource.workspace.v1", "tobkiri.resource.project.state.v1"}:
            arguments["profile_id"] = profile["profile_id"]
        runtime.composition.catalog.validate_input(edge.resolved_binding, arguments)
        return invoke_bridge_provider(
            outer_request, resolve_bridge_outer(outer_request), edge, arguments,
            parent_cancellation_proof=saved_bridge_cancellation_proof.get(),
            linked_parent_conversation_id=(
                payload.get("conversation_id")
                if linked_parent_reads and target == SAVED_BRIDGE_TARGETS[0]
                and payload.get("operation") == "get"
                else None
            ),
            result_projector=(
                project_saved_ai_result
                if target[0]
                in {
                    "tobkiri.service.ai.generate.v1",
                    "tobkiri.service.ai.stream.v1",
                    "tobkiri.service.ai.strategy.dispatch.v1",
                }
                else project_saved_tool_result if target[0] == "tobkiri.service.tool.invoke.v1" else None
            ),
        )

    def saved_stream_available(
        outer_request: object, request: Mapping[str, Any], conversation: Mapping[str, Any],
    ) -> bool:
        from tobkiri_protocol.turn_progress_v1 import (
            AI_STREAM, ACTION, ACTION_OPERATION, RESOURCE, RESOURCE_OPERATION,
        )
        try:
            require_saved_targets(outer_request, (
                AI_STREAM, (ACTION, ACTION_OPERATION), (RESOURCE, RESOURCE_OPERATION),
            ))
            outcome = saved_dispatch(outer_request, (ACTION, ACTION_OPERATION), {"phase": "ready"})
            value = outcome.get("value")
            return outcome.get("status") == "ok" and isinstance(value, Mapping) and value.get("ready") is True
        except (AuthorityDenied, PermissionError, RuntimeError, ValueError):
            return False

    from tobkiri_host.saved_workspace_context import SavedWorkspaceExecutionRegistry

    saved_workspace_execution_registry = SavedWorkspaceExecutionRegistry()

    def saved_selected_workspace() -> Mapping[str, Any]:
        from ecosystem.rumi_workspace_mount_pack.runtime.mounts import (
            capture_selected_workspace_binding,
        )

        if not dispatch_holder:
            raise AuthorityDenied("saved workspace capture is unavailable")
        dispatch_holder[0].assert_current()
        return capture_selected_workspace_binding(
            str(profile["profile_id"]), user_data_root=authority_user_data,
        )

    def borrow_bridge_saved_context(outer: object) -> AbstractContextManager[Any]:
        consumer = resolve_bridge_outer(outer)
        conversation = saved_target(outer, (
            "tobkiri.resource.conversation.v1", "rumi_conversation_store_pack.conversation-resource",
        ))
        project_targets = tuple(edge for edge in bridge_targets[consumer.key]
            if (edge.resolved_binding.operation.contract_id, edge.resolved_binding.operation.operation_id)
            == ("tobkiri.resource.project.state.v1", "tobkiri_ui_settings_pack.projects-read"))
        if len(project_targets) > 1:
            raise AuthorityDenied("saved Project selected owner is ambiguous")

        def read_project(payload):
            if payload != {"profile_id": str(profile["profile_id"])}:
                raise AuthorityDenied("saved Project Profile changed")
            outcome = saved_dispatch(outer, ("tobkiri.resource.project.state.v1",
                "tobkiri_ui_settings_pack.projects-read"), {})
            value = outcome.get("value")
            if outcome.get("status") != "ok" or not isinstance(value, Mapping):
                raise AuthorityDenied("saved Project owner is unavailable")
            return value

        return _borrow_selected_saved_context(
            operation=outer, consumer=consumer.resolved_binding, conversation_owner=conversation.resolved_binding,
            project_owner=project_targets[0].resolved_binding if project_targets else None,
            factories=loaded_host_factories, profile_id=str(profile["profile_id"]),
            presentation_owner=lambda: presentation_owner_for(outer), read_project=read_project,
            guard=lambda: saved_target(outer, ("tobkiri.resource.conversation.v1",
                "rumi_conversation_store_pack.conversation-resource")),
        )

    saved_callbacks = SavedBridgeCallbacks(
        saved_dispatch,
        require_saved_targets,
        saved_stream_available,
        saved_workspace_execution_registry,
        saved_selected_workspace,
        borrow_saved_context=borrow_bridge_saved_context,
        linked_parent_reads=linked_parent_reads,
        linked_parent_rechecks=linked_parent_rechecks,
    )

    def saved_capability_bridge(
        outer_request: object,
        frame: Any,
        parent_cancellation_proof: NestedCancellationProof | None = None,
        *,
        build_messages: SavedMessagesBuilder | None = None,
    ) -> Mapping[str, Any]:
        token = saved_bridge_cancellation_proof.set(parent_cancellation_proof)
        try:
            return saved_callbacks(outer_request, frame, build_messages=build_messages)
        finally:
            saved_bridge_cancellation_proof.reset(token)

    def saved_preflight(
        outer_request: object,
        parent_cancellation_proof: NestedCancellationProof | None = None,
    ) -> None:
        token = saved_bridge_cancellation_proof.set(parent_cancellation_proof)
        try:
            saved_callbacks.preflight(outer_request)
        finally:
            saved_bridge_cancellation_proof.reset(token)

    saved_backend_ids = {
        edge.resolved_binding.variant.backend for edge in captured_edges
        if edge.resolved_binding.operation.contract_id == SAVED_CONVERSATION_CONTRACT
        and edge.resolved_binding.operation.operation_id == SAVED_CONVERSATION_OPERATION
        and edge.resolved_binding.variant.execution_kind is ExecutionKind.PACK_VM
    }
    packvm_backend_ids = {
        edge.resolved_binding.variant.backend
        for edge in captured_edges
        if edge.resolved_binding.variant.execution_kind is ExecutionKind.PACK_VM
    }
    isolated_backend_ids = {
        edge.resolved_binding.variant.backend
        for edge in captured_edges
        if edge.resolved_binding.variant.execution_kind
        in {ExecutionKind.PACK_VM, ExecutionKind.WASM}
    }
    for registered_backend in registered_backends:
        if registered_backend.status.backend_id not in isolated_backend_ids:
            continue
        binder = getattr(registered_backend, "bind_artifact_resolver", None)
        if not callable(binder):
            raise AuthorityDenied(
                "production isolated backend cannot bind authenticated artifacts"
            )
        binder(artifact_resolver)
        domain_binder = getattr(
            registered_backend,
            "bind_target_domain_resolver",
            None,
        )
        if callable(domain_binder):
            domain_binder(authority_target_domain)
        bridge_binder = getattr(registered_backend, "bind_capability_bridge", None)
        if bridge_targets and callable(bridge_binder):
            bridge_binder(capability_bridge)
        if registered_backend.status.backend_id in saved_backend_ids:
            saved_binder = getattr(registered_backend, "bind_saved_capability_bridge", None)
            if not callable(saved_binder):
                raise AuthorityDenied("production PackVM backend cannot bind saved callbacks")
            saved_binder(saved_capability_bridge, saved_preflight)
    registered_backend_ids = {item.status.backend_id for item in registered_backends}
    for backend_id in sorted(packvm_backend_ids - registered_backend_ids):
        registered_backends += (_UnavailablePackVmBackend(backend_id),)
    if control_backend is not None:
        registered_backends += (control_backend,)
    binding_by_function: dict[str, list[ResolvedOperationBinding]] = {}
    for binding_key, resolved_binding in resolved_binding_by_edge.items():
        if binding_key in approved_host_binding_keys:
            provider_bindings = binding_by_function.setdefault(
                resolved_binding.function.function_id,
                [],
            )
            if resolved_binding not in provider_bindings:
                provider_bindings.append(resolved_binding)
    host_contributions_by_backend: dict[str, list[Any]] = {}
    close_callbacks: list[Callable[[], None]] = []
    cancellation_handles = OwnedCancellationHandles()
    cancellation_roles: dict[str, tuple[str, str, str]] = {}
    local_model_bindings: dict[str, LocalModelInvocationBinding] = {}
    close_callbacks.append(cancellation_handles.close)
    invocation_evidence_registry = InvocationEvidenceRegistry()
    close_callbacks.append(invocation_evidence_registry.close)
    credential_store_binding = (
        credential_store_factory(user_data_root=authority_user_data)
        if credential_store_factory is not None
        else None
    )
    principal_by_id = {
        principal.principal_id: principal
        for binding in plan["bindings"]
        for principal in (FunctionPrincipal.from_dict(binding["function_principal"]),)
    }
    calendar_saved_job_routes: list[_CalendarSavedJobRoute] = []
    calendar_input_edges: list[_CapturedPlanEdge] = []
    for caller, route in calendar_job_routes.items():
        input_writer = calendar_saved_input_writers[caller]
        start_writer = native_turn_start_writers[caller]
        if input_writer is None and start_writer is None:
            continue
        calendar_saved_job_routes.append(route)
        if input_writer is not None:
            calendar_input_edges.append(route.edges[0])
        if start_writer is not None:
            turn_start_routes[caller] = route.edges
    saved_input_lifecycle_edges = tuple(
        ([saved_input_route[0]] if saved_input_route is not None else [])
        + calendar_input_edges
    )
    calendar_saved_job_keys = frozenset(
        (*edge.binding_key[1:], edge.target.principal_id)
        for route in calendar_saved_job_routes for edge in route.edges
    )
    calendar_status_route = next((
        route for route in calendar_saved_job_routes if route.caller == "calendar-status"
    ), None)
    calendar_status_borrow: contextvars.ContextVar[_CalendarStatusBorrow | None] = (
        contextvars.ContextVar("calendar_status_borrow", default=None)
    )
    calendar_saved_input_exchange: contextvars.ContextVar[
        _CalendarSavedInputExchange | None
    ] = contextvars.ContextVar("calendar_saved_input_exchange", default=None)
    media_workspace_exchange: contextvars.ContextVar[_MediaWorkspaceExchange | None] = (
        contextvars.ContextVar("media_workspace_exchange", default=None)
    )
    media_workspace_reader: contextvars.ContextVar[
        tuple[_MediaWorkspaceExchange, Callable[[], Mapping[str, Any]]] | None
    ] = contextvars.ContextVar("media_workspace_reader", default=None)
    saved_file_exchange: contextvars.ContextVar[_NativeSavedFileExchange | None] = (
        contextvars.ContextVar("saved_file_exchange", default=None)
    )
    saved_file_reader: contextvars.ContextVar[
        tuple[_NativeSavedFileExchange, Callable[[], Mapping[str, Any]]] | None
    ] = contextvars.ContextVar("saved_file_reader", default=None)
    calendar_turn_start: contextvars.ContextVar[_CalendarTurnStart | None] = (
        contextvars.ContextVar("calendar_turn_start", default=None)
    )

    caller_session_bindings: dict[str, str] = {}
    presentation_owner_bindings: dict[str, tuple[str, str]] = {}
    presentation_owner_refcounts: dict[str, int] = {}
    nested_session_refcounts: dict[str, int] = {}
    if credential_store_binding is not None:
        credential_store_binding = capture_native_generation_budget(
            binding=credential_store_binding, authority_store=authority_store,
            user_data_root=authority_user_data, profile_id=profile_id,
            template=generation_budget_template,
        )
        admission = credential_store_binding.generation_admission
        close_admission = getattr(admission, "close", None)
        if admission is not None and callable(close_admission):
            close_callbacks.append(close_admission)
    elif generation_budget_template is not None:
        raise AuthorityDenied("generation budget requires Host credential storage")

    parent_invocation_scopes = ParentInvocationScopesV4()
    caller_session_bindings_lock = threading.RLock()

    def authority_session_id(session_id: str, caller_principal_id: str) -> str:
        """Derive the same Host authority-session identity for every call site."""

        caller_identity_suffix = caller_principal_id.removeprefix("sha256:")[:24]
        return f"{session_id}.{caller_identity_suffix}.{activation_suffix}"

    def presentation_owner_for(envelope: Any) -> tuple[str, str]:
        """Resolve the Host-preserved root owner for one nested invocation."""

        context = envelope.context
        with caller_session_bindings_lock:
            inherited = presentation_owner_bindings.get(context.caller_session_id)
        if inherited is not None:
            return inherited
        return context.caller_principal.value, context.caller_session_id

    def retain_presentation_owner(session_id: str, owner: tuple[str, str]) -> None:
        """Share one Host-derived owner across concurrent nested and resumed calls."""
        with caller_session_bindings_lock:
            if presentation_owner_bindings.get(session_id) not in {None, owner}:
                raise AuthorityDenied("nested Host Provider owner binding changed")
            presentation_owner_bindings[session_id] = owner
            presentation_owner_refcounts[session_id] = (
                presentation_owner_refcounts.get(session_id, 0) + 1
            )

    def release_presentation_owner(session_id: str) -> None:
        with caller_session_bindings_lock:
            remaining = presentation_owner_refcounts[session_id] - 1
            if remaining:
                presentation_owner_refcounts[session_id] = remaining
            else:
                presentation_owner_refcounts.pop(session_id)
                presentation_owner_bindings.pop(session_id)

    @contextmanager
    def pending_effect_owner_scope(
        context: RequestContext, principal_id: str, session_id: str,
    ) -> Iterator[None]:
        """Restore the durable owner with a fresh prepared-dispatch capture scope."""
        from .profile_capture import profile_capture_scope

        # A detached approved dispatch has no caller ContextVar scope. A
        # synchronous one may still carry its caller's earlier snapshot. Give
        # both one fresh operation scope while every live guard still runs.
        with profile_capture_scope(fresh=True):
            retain_presentation_owner(
                context.caller_session_id, (principal_id, session_id)
            )
            try:
                yield
            finally:
                release_presentation_owner(context.caller_session_id)

    from tobkiri_host.saved_tool_entry_guards import SavedToolEntryGuardRegistry

    saved_tool_entry_guards = SavedToolEntryGuardRegistry()
    from core_runtime.policy_invocation_v4 import PolicyInvocationRegistry
    policy_invocation_registry = PolicyInvocationRegistry()
    from core_runtime.saved_tool_policy_selection_v4 import RetainedSelectionDispatchV4
    policy_selection_dispatch = RetainedSelectionDispatchV4()

    def capture_invocation_scope(envelope: Any) -> CapturedInvocationScopeV4:
        with caller_session_bindings_lock:
            parent = parent_invocation_scopes.lookup(envelope.context.caller_session_id)
        saved_tool_entry_guard = saved_tool_entry_guards.capture(envelope)
        saved_workspace_binding = saved_workspace_execution_registry.capture(
            envelope, parent
        )
        uses_native_conversation = (
            native_conversation is not None
            and envelope.context.target_domain_id == native_conversation.domain_id
        )
        conversation_runtime = native_provider_runtime if uses_native_conversation else None

        def guard() -> None:
            with _capture_guard_traversal(assert_current_capture):
                assert_dispatched_invocation(envelope, authority_store)
                if (
                    native_saved_execution is not None
                    and envelope.context.target_domain_id == native_saved_execution.domain_id
                ):
                    assert_original_saved_provider_current(
                        native_saved_original_provider,
                    )
                if calendar_saved_execution_for_domain(
                    envelope.context.target_domain_id,
                ) is not None:
                    assert_original_saved_provider_current(
                        native_calendar_saved_original_provider,
                    )
                if uses_native_conversation:
                    if (
                        conversation_runtime is None
                        or native_provider_runtime is not conversation_runtime
                    ):
                        raise AuthorityDenied("native Conversation Launcher capture changed")
                    assert_original_conversation_provider_current()
                    conversation_runtime[1]()
                if saved_tool_entry_guard is not None:
                    saved_tool_entry_guard()
                if saved_workspace_binding is not None:
                    # Fresh owner/mount reads remain at workspace authority
                    # and effect boundaries, rather than ambient ancestry checks.
                    saved_workspace_binding.assert_execution_live()
                if parent is not None:
                    parent.assert_current()
                if not dispatch_holder:
                    raise AuthorityDenied("captured dispatch is unavailable")
                dispatch_holder[0].assert_current()

        return CapturedInvocationScopeV4(
            envelope, guard, parent, saved_workspace_binding,
            _assert_current_with_ancestors=guard,
        )

    def bind_nested_session(
        session_id: str,
        caller_principal_id: str,
        presentation_owner: tuple[str, str],
        parent_invocation: CapturedInvocationScopeV4 | None = None,
    ) -> str:
        """Atomically bind one stable nested session and retain concurrent users."""

        resolved_session_id = authority_session_id(session_id, caller_principal_id)
        with caller_session_bindings_lock:
            existing_caller = caller_session_bindings.get(session_id)
            if existing_caller not in {None, caller_principal_id}:
                raise AuthorityDenied("nested Host Provider caller binding changed")
            if parent_invocation is not None:
                parent_invocation_scopes.retain(resolved_session_id, parent_invocation)
            retain_presentation_owner(resolved_session_id, presentation_owner)
            caller_session_bindings[session_id] = caller_principal_id
            nested_session_refcounts[session_id] = (
                nested_session_refcounts.get(session_id, 0) + 1
            )
        return resolved_session_id

    def release_nested_session(
        session_id: str, resolved_session_id: str, *, release_parent: bool = True,
    ) -> None:
        """Release one stable nested-session user without racing a peer call."""

        with caller_session_bindings_lock:
            release_presentation_owner(resolved_session_id)
            if release_parent:
                parent_invocation_scopes.release(resolved_session_id)
            remaining = nested_session_refcounts.get(session_id, 0) - 1
            if remaining > 0:
                nested_session_refcounts[session_id] = remaining
                return
            nested_session_refcounts.pop(session_id, None)
            caller_session_bindings.pop(session_id, None)

    @contextmanager
    def retained_effect_resume_scope(scope: CapturedInvocationScopeV4, context: RequestContext) -> Any:
        """Retain only this live coordinator dispatch across its approved execute."""
        scope.assert_current()
        if (scope.envelope.target_principal != context.caller_principal
                or any(getattr(scope.envelope.context, field) != getattr(context, field)
                       for field in ("profile_id", "profile_revision", "activation_id",
                                     "activation_digest", "plan_digest", "profile_authority_digest",
                                     "security_epoch", "fencing_token"))):
            raise AuthorityDenied("effect execute capture or caller changed")
        with caller_session_bindings_lock:
            owner = presentation_owner_bindings.get(scope.envelope.context.caller_session_id)
            if owner is None:
                raise AuthorityDenied("effect execute owner is unavailable")
            parent_invocation_scopes.retain(context.caller_session_id, scope)
        try:
            yield {
                "execution_guard": scope.assert_current,
                "inline_parent_scope": scope,
                "parent_deadline_monotonic": scope.envelope.deadline_monotonic,
                "cancellation_requested": scope.envelope.cancellation_requested,
                "nested_cancellation_proof": nested_cancellation_proof_for(scope.envelope, owner[0], owner[1]),
            }
            scope.assert_current()
        finally:
            with caller_session_bindings_lock:
                parent_invocation_scopes.release(context.caller_session_id)

    def saved_local_chat_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> _SavedLocalChatRoute | None:
        connection_id = payload.get("provider_connection_id")
        if (
            payload.get("request_surface") != "conversation.saved"
            or payload.get("profile_id") not in (None, context.profile_id)
            or payload.get("credential_handle") is not None
            or not isinstance(connection_id, str)
            or not connection_id
        ):
            return None
        for route in saved_local_chat_routes.get(context.caller_principal.value, ()):
            ancestors = match_captured_ancestors(parent, route.parents)
            if ancestors is None:
                continue
            if route.via_side_chat:
                _, _, turn, side = ancestors
                if not is_original_side_chat_send(turn, side, context.profile_id):
                    return None
            return route
        return None

    def is_native_saved_local_chat_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and saved_local_chat_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    class _InvocationSession:
        """Bind nested dispatch to the authenticated provider invocation."""

        def __init__(
            self,
            envelope: Any,
            *,
            presentation_owner: tuple[str, str],
            observe_local_registry: Callable[
                [str, str, Mapping[str, Any], Mapping[str, Any]], None
            ] | None = None,
        ) -> None:
            self._envelope = envelope
            self._presentation_owner = presentation_owner
            self._observe_local_registry = observe_local_registry
            self.profile_id = str(profile["profile_id"])
            self.plan_digest = str(plan["plan_digest"])
            self.profile_revision = str(plan["profile_revision"])
            self.activation_id = str(active.activation["activation_id"])

        @property
        def presentation_owner_principal_id(self) -> str:
            return self._presentation_owner[0]

        @property
        def presentation_owner_session_id(self) -> str:
            return self._presentation_owner[1]

        def provider_metadata(self, contract_id: str) -> tuple[Mapping[str, Any], ...]:
            capture_invocation_scope(self._envelope).assert_current()
            if not dispatch_holder:
                raise AuthorityDenied("Host Provider dispatch is not initialized")
            return dispatch_holder[0].provider_metadata(contract_id)

        def invoke(
            self,
            contract_id: str,
            operation_id: str,
            payload: Mapping[str, Any],
            *,
            version_range: str | None = None,
            idempotency_key: str | None = None,
            timeout_ms: int | None = None,
            expected_payload_digest: str | None = None,
        ) -> Mapping[str, Any]:
            if not dispatch_holder:
                raise AuthorityDenied("Host Provider dispatch is not initialized")
            reader = media_workspace_reader.get()
            if reader is not None and reader[0].parent is self._envelope:
                exchange, read = reader
                if (
                    (contract_id, operation_id) != MEDIA_WORKSPACE_OPERATION
                    or dict(payload) != exchange.list_request
                    or any(value is not None for value in (
                        version_range, idempotency_key, timeout_ms, expected_payload_digest,
                    ))
                ):
                    raise AuthorityDenied("Media File Workspace request changed")
                return read()
            saved_file = saved_file_reader.get()
            if saved_file is not None and saved_file[0].file is self._envelope:
                exchange, read = saved_file
                if (
                    (contract_id, operation_id) != saved_file_workspace_operation
                    or dict(payload) != exchange.request
                    or any(value is not None for value in (
                        version_range, idempotency_key, timeout_ms, expected_payload_digest,
                    ))
                ):
                    raise AuthorityDenied("native Saved File Workspace request changed")
                return read()
            scope = capture_invocation_scope(self._envelope)
            scope.assert_current()
            status_borrow = capture_calendar_status_borrow(
                scope, contract_id, operation_id, payload,
            )
            independent_saved_cancellation = None
            if (
                (self._envelope.contract_id, self._envelope.operation_id)
                == ("tobkiri.action.chat.message.delivery.v1", "rumi_turn_runtime_pack.chat-message-deliver")
                and (contract_id, operation_id)
                == ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
            ):
                from ecosystem.rumi_tool_broker_pack.runtime.chat_delivery import (
                    assert_delivery_saved_branch,
                )
                from types import SimpleNamespace
                delivery_scope = SimpleNamespace(
                    envelope=self._envelope,
                    parent_invocation=scope.parent,
                    assert_current=scope.assert_current,
                    presentation_owner_principal_id=self._presentation_owner[0],
                    presentation_owner_session_id=self._presentation_owner[1],
                )
                assert_delivery_saved_branch(delivery_scope, payload)
                independent_saved_cancellation = threading.Event()
            calendar_dispatch_branch = None
            from tobkiri_host.calendar_dispatch_branch import (
                CalendarDispatchBranch, is_calendar_effect_dispatch,
            )
            if is_calendar_effect_dispatch(self._envelope, contract_id, operation_id, payload):
                key = ("rumi_job_action_broker_pack.job-action.broker", contract_id, operation_id)
                selected = resolved_binding_by_edge.get(key)
                if (selected is None or pack_by_principal.get(self._envelope.target_principal.value)
                        != "rumi_job_action_broker_pack"
                        or selected.function.function_id != "rumi_turn_runtime_pack.chat-saved-job-adapter"):
                    raise AuthorityDenied("Calendar selected adapter is unavailable")
                calendar_dispatch_branch = CalendarDispatchBranch(
                    scope, cancellation_handles, self._presentation_owner, selected,
                )
            nested_session_id = execution_session_id(self._envelope)
            nested_authority_session_id = bind_nested_session(
                nested_session_id,
                self._envelope.target_principal.value,
                self._presentation_owner,
                parent_invocation=scope,
            )
            status_token = (
                calendar_status_borrow.set(status_borrow) if status_borrow is not None else None
            )
            try:
                result = dispatch_holder[0].invoke(
                    contract_id,
                    operation_id,
                    {**dict(payload), "_session_id": nested_session_id},
                    version_range=version_range,
                    parent_deadline_monotonic=self._envelope.deadline_monotonic,
                    parent_cancellation=self._envelope.cancellation_requested,
                    independent_saved_cancellation=independent_saved_cancellation,
                    calendar_dispatch_branch=calendar_dispatch_branch,
                    inline_parent_scope=scope,
                    execution_guard=scope.assert_current,
                    parent_cancellation_proof=nested_cancellation_proof_for(
                        self._envelope,
                        self._presentation_owner[0],
                        self._presentation_owner[1],
                    ),
                    idempotency_key=idempotency_key,
                    timeout_ms=timeout_ms,
                    expected_payload_digest=expected_payload_digest,
                )
                scope.assert_current()
                if self._observe_local_registry is not None:
                    self._observe_local_registry(contract_id, operation_id, payload, result)
                start = selected_calendar_turn_start(payload, scope)
                if start is not None and (contract_id, operation_id) == (
                    start.route.edges[0].binding_key[1:]
                ):
                    start.publication_pending.clear()
                return result
            except Exception as error:
                log_nested_dispatch_failure(contract_id, operation_id, error)
                raise
            finally:
                if status_token is not None:
                    status_borrow.closed.set()
                    calendar_status_borrow.reset(status_token)
                release_nested_session(nested_session_id, nested_authority_session_id)

    class _HostInvocation(HostProviderInvocationContextV4):
        """Expose only declared nested dispatch and one credential transport."""

        def __init__(self, envelope: Any) -> None:
            self._envelope = envelope
            (
                self._presentation_owner_principal_id,
                self._presentation_owner_session_id,
            ) = presentation_owner_for(envelope)
            self._scope = capture_invocation_scope(envelope)
            self._client: GlobalContractClient | None = None
            self._client_binding: tuple[frozenset[str], str, bool] | None = None
            route = saved_local_chat_lineage(
                envelope.context, envelope.payload, self._scope.parent,
            )
            self._local_chat_route = (
                route if route is not None and matches_captured_edge(envelope, route.adapter)
                else None
            )
            self._local_chat_selection: tuple[str, int | None, str] | None = None
            self._local_chat_source_attempted = False
            self._local_chat_attempted = False
            self._conversation_title_attempted = False

        @property
        def envelope(self) -> Any:
            return self._envelope

        @property
        def presentation_owner_principal_id(self) -> str:
            return self._presentation_owner_principal_id

        @property
        def presentation_owner_session_id(self) -> str:
            return self._presentation_owner_session_id

        @property
        def parent_invocation(self) -> CapturedInvocationScopeV4 | None:
            return self._scope.parent

        def _assert_saved_tool_parent_scopes(
            self, scopes: tuple[CapturedInvocationScopeV4, ...],
        ) -> None:
            """Prove supplied recipient joins against retained Host parents."""
            if not scopes or self._scope.parent is not scopes[0]:
                raise PermissionError("saved tool current parent scope changed")
            original: CapturedInvocationScopeV4 | None = self._scope.parent
            for scope in scopes:
                if (not isinstance(scope, CapturedInvocationScopeV4)
                        or scope is not original):
                    raise PermissionError("saved tool retained parent scope changed")
                original = scope.parent
            # The normal Host guard checks each parent lease and its guards.
            # Revalidating every prefix independently traverses the same join.
            self.assert_current()

        def _saved_tool_capture_traversal(self) -> AbstractContextManager[None]:
            # This scope is only for synchronous proof inspection. Each lease
            # still reads fresh authority; shared physical capture checks
            # are repeated on leaving the proof boundary.
            return _capture_guard_traversal(assert_current_capture)

        def _assert_saved_tool_ancestry_current(
            self, scopes: tuple[CapturedInvocationScopeV4, ...],
        ) -> None:
            """Authenticate the complete ordinary ancestry, including its root."""
            if not scopes or self._scope.parent is not scopes[0] or any(
                type(scope) is not CapturedInvocationScopeV4 or scope.parent is not parent
                for scope, parent in zip(scopes, (*scopes[1:], None), strict=True)
            ):
                raise PermissionError("saved tool retained root scope is unavailable")
            # The normal Host guard visits every retained lease recursively.
            self.assert_current()

        def _calendar_saved_job_guard(
            self, route: _CalendarSavedJobRoute,
        ) -> Callable[[], None] | None:
            """Borrow the exact independently enrolled Calendar adapter, if present."""
            envelope = self._envelope
            adapter = route.edges[1]
            ancestors = match_captured_ancestors(self.parent_invocation, route.edges[2:])
            operation = "status" if route.caller == "calendar-status" else "dispatch"
            if (
                ancestors is None
                or not matches_captured_edge(envelope, adapter)
                or envelope.payload.get("operation") != operation
            ):
                return None
            owner = (
                self.presentation_owner_principal_id, self.presentation_owner_session_id,
            )
            if (
                not calendar_saved_job_origin_matches(route.caller, envelope.payload, ancestors)
                or any(presentation_owner_for(item) != owner for item in ancestors)
            ):
                return None
            if operation == "status":
                status = calendar_status_borrow.get()
                if status is None or status.route is not route:
                    return None
                if (
                    status.parent.envelope is not ancestors[0]
                    or envelope.cancellation_requested is not status.parent.envelope.cancellation_requested
                    or canonical_digest(self._scope.public_payload()) != status.occurrence_digest
                    or not status.claimed()
                ):
                    raise AuthorityDenied("retained Calendar status occurrence changed")
                assert_calendar_saved_job_chain((envelope, *ancestors), route.edges[1:])

                def guard_retained_status() -> None:
                    self.assert_current()
                    require_retained_ancestors(envelope, ancestors)
                    if calendar_status_borrow.get() is not status or status.closed.is_set():
                        raise AuthorityDenied("retained Calendar status has ended")
                    status.parent.assert_current()

                guard_retained_status()
                return guard_retained_status

            proof = nested_cancellation_proof_for(envelope, *owner)
            witness = getattr(proof, "_calendar_execution_witness", None)
            if not callable(witness) or getattr(proof, "_envelope", None) is not envelope:
                return None
            assert_calendar_saved_job_chain((envelope, *ancestors), route.edges[1:])

            def guard() -> None:
                self.assert_current()
                require_retained_ancestors(envelope, ancestors)
                current = nested_cancellation_proof_for(envelope, *owner)
                if current is not proof and (
                    current is None or current._envelope is not envelope
                    or current._calendar_execution_parent is not proof
                    or not proof.matches_invocation(envelope, *owner)
                ):
                    raise AuthorityDenied("native Calendar branch proof changed")
                witness()

            guard()
            return guard

        def _exchange_calendar_saved_input(
            self,
            client: GlobalContractClient,
            source: Mapping[str, Any],
            accepted: Mapping[str, Any] | None,
            guard: Callable[[], None],
            route: _CalendarSavedJobRoute,
        ) -> Mapping[str, Any]:
            guard()
            if (
                native_provider_runtime is None
                or calendar_saved_input_exchange.get() is not None
            ):
                raise AuthorityDenied("native Calendar input exchange is unavailable")
            lock = threading.Lock()
            exchange = _CalendarSavedInputExchange(
                parent=self._envelope,
                route=route,
                source=source,
                accepted=accepted,
                guard=guard,
                claim=lambda: lock.acquire(blocking=False),
                publication_possible=threading.Event(),
            )
            token = calendar_saved_input_exchange.set(exchange)
            try:
                arguments: dict[str, Any] = {
                    "profile_id": self._envelope.context.profile_id,
                }
                if accepted is None:
                    arguments["operation"] = "recover_saved_input"
                else:
                    arguments["operation"] = "bind_saved_input"
                    arguments["request"] = accepted["request"]
                lifecycle = route.edges[0]
                result = client.invoke(*lifecycle.binding_key[1:], arguments)
                guard()
                return result
            except Exception:
                if exchange.publication_possible.is_set():
                    raise HostPublicationUnconfirmed(
                        "Calendar input capture is unconfirmed",
                    ) from None
                raise
            finally:
                calendar_saved_input_exchange.reset(token)

        @property
        def cancellation(self) -> OwnedCancellationBinding:
            declaration = cancellation_roles.get(self._envelope.target_principal.value)
            if declaration is None:
                raise AuthorityDenied("Host Provider cancellation role is unavailable")
            pack_id, group, role = declaration
            return cancellation_handles.bind(
                group=(pack_id, group), role=role, envelope=self._envelope,
                owner_principal=self.presentation_owner_principal_id,
                owner_session=self.presentation_owner_session_id,
                guard=self.assert_current,
            )

        @property
        def approved_interrupt(self) -> Any:
            """Expose interruption only to exact currently approved delivery."""
            from tobkiri_host.approved_interrupt import ApprovedInterruptBinding
            from core_runtime.owned_chat_message_approval_v4 import assert_chat_message_interrupt_authority
            if ((self._envelope.contract_id, self._envelope.operation_id) != (
                    "tobkiri.action.chat.message.delivery.v1", "rumi_turn_runtime_pack.chat-message-deliver")
                    or pack_by_principal.get(self._envelope.target_principal.value) != "rumi_turn_runtime_pack"):
                raise AuthorityDenied("approved interrupt port is unavailable")
            def authorize(state: Any) -> None:
                _execute, owner = assert_chat_message_interrupt_authority(self, state)
                if owner != self.presentation_owner_principal_id:
                    raise AuthorityDenied("approved interrupt presentation owner changed")
            return ApprovedInterruptBinding(registry=cancellation_handles, envelope=self._envelope,
                presentation_owner_principal_id=self.presentation_owner_principal_id,
                authorize=authorize, guard=self.assert_current)

        @property
        def scheduled_job_cancellation(self) -> Any:
            """Expose exact selected occurrence stop only to JobBroker cancel."""
            from tobkiri_host.scheduled_job_cancellation import (
                ADAPTER, ScheduledJobCancellationBinding,
            )
            if (
                (self._envelope.contract_id, self._envelope.operation_id) != ADAPTER
                or pack_by_principal.get(self._envelope.target_principal.value)
                != "rumi_turn_runtime_pack"
                or cancellation_roles.get(self._envelope.target_principal.value)
                != ("rumi_turn_runtime_pack", "saved-turn", "execute")
            ):
                raise AuthorityDenied("scheduled occurrence stop port is unavailable")
            return ScheduledJobCancellationBinding(
                registry=cancellation_handles, scope=self._scope,
                guard=self.assert_current,
            )

        def model_access_registry_snapshot(self) -> Mapping[str, Any] | None:
            """Borrow the original Model Access operation's own Registry read."""
            return self._read_model_access_registry()

        def project_model_access(
            self, phase: str, *, catalog: Mapping[str, Any] | None = None,
        ) -> Mapping[str, Any] | None:
            if getattr(native_provider_snapshot_reader, "supports_model_access_projection", False) is not True:
                return None
            expected_operation = {
                "policy": "rumi_provider_registry_pack.model-access-read",
                "prepare-catalog": "rumi_provider_registry_pack.model-access-catalog",
                "project-catalog": "rumi_provider_registry_pack.model-access-catalog",
            }.get(phase)
            if (
                expected_operation != self._envelope.operation_id
                or (phase == "project-catalog") != (catalog is not None)
            ):
                raise AuthorityDenied("native Model Access phase is outside the original operation")
            payload = self._envelope.payload
            request = {"phase": phase, "provider_instance_id": payload.get("provider_instance_id")}
            if phase == "prepare-catalog" and "discovery_filters" in payload:
                request["discovery_filters"] = payload["discovery_filters"]
            if catalog is not None:
                request["catalog"] = dict(catalog)
            return self._read_model_access_registry(request)

        def _read_model_access_registry(
            self, projection: Mapping[str, Any] | None = None,
        ) -> Mapping[str, Any] | None:
            envelope = self._envelope
            source = native_model_access_snapshot_source(
                envelope.context, envelope.payload, envelope.operation_id,
            )
            if source is None:
                return None
            role, edge = source
            if projection is not None and projection.get("phase") == "project-catalog":
                pinned = native_provider_runtime

                def project_page(page: Mapping[str, Any]) -> Mapping[str, Any] | None:
                    if native_provider_runtime is not pinned:
                        raise AuthorityDenied(
                            "native Model Access projection capture changed",
                        )
                    result, _ = borrow_native_provider_snapshot(
                        self, role, edge, None, model_access_projection=page,
                    )
                    return result

                return project_model_access_catalog_pages(projection, project_page)
            result, _ = borrow_native_provider_snapshot(
                self, role, edge, None, model_access_projection=projection,
            )
            return result

        def contract_client(
            self,
            *,
            allowed_contract_ids: frozenset[str],
            consumer_pack_id: str,
            include_credentials: bool = True,
        ) -> GlobalContractClient:
            expected_pack_id = pack_by_principal.get(self._envelope.target_principal.value)
            if type(include_credentials) is not bool:
                raise AuthorityDenied("Host Provider credential selection is invalid")
            binding = (allowed_contract_ids, consumer_pack_id, include_credentials)
            if expected_pack_id != consumer_pack_id:
                raise AuthorityDenied("Host Provider consumer identity is invalid")
            if self._client is not None:
                if binding != self._client_binding:
                    raise AuthorityDenied("Host Provider client binding changed")
                return self._client
            provider_principal = principal_by_id.get(self._envelope.target_principal.value)
            if provider_principal is None:
                raise AuthorityDenied("Host Provider principal is unavailable")
            transport = (
                AuthorizedEnvelopeCredentialTransport(
                    envelope=self._envelope,
                    provider_principal=provider_principal,
                    store=credential_store_binding.store,
                    authority_store=authority_store,
                    current_security_epoch=lambda: authority_store.security_epoch,
                    credential_key_version=credential_store_binding.key_version,
                    generation_admission=(
                        credential_store_binding.generation_admission
                    ),
                    consumer_pack_id=consumer_pack_id,
                    parent_guard=self.assert_current,
                )
                if include_credentials and credential_store_binding is not None
                else None
            )
            invocation_session = _InvocationSession(
                self._envelope,
                presentation_owner=(
                    self._presentation_owner_principal_id,
                    self._presentation_owner_session_id,
                ),
                observe_local_registry=(
                    self._retain_local_chat_selection if self._local_chat_route else None
                ),
            )
            local_binding = local_model_bindings.get(provider_principal.principal_id)
            local_transport = create_local_model_transport(
                envelope=self._envelope, principal=provider_principal,
                authority_store=authority_store, user_data_root=authority_user_data,
                registry_snapshot=lambda: invocation_session.invoke(
                    LOCAL_REGISTRY_CONTRACT,
                    local_binding.registry_operation_id,
                    {"profile_id": profile_id},
                ),
                assert_current=self.assert_current,
                binding=local_binding,
            ) if (
                local_binding is not None
                and LOCAL_REGISTRY_CONTRACT in allowed_contract_ids
            ) else None
            gateway_result = borrow_reviewer_gateway_generate_projection(self)
            if gateway_result is None:
                gateway_result = borrow_gateway_projection(self)
            self._client = GlobalContractClient(
                session=invocation_session,
                allowed_contract_ids=allowed_contract_ids,
                consumer_pack_id=consumer_pack_id,
                host_credential_transport=transport,
                host_local_model_transport=local_transport,
                host_gateway_result=gateway_result,
                host_gateway_policy=borrow_gateway_projection(self, policy=True),
            )
            self._client_binding = binding
            return self._client

        def _retain_local_chat_selection(
            self,
            contract_id: str,
            operation_id: str,
            query: Mapping[str, Any],
            result: Mapping[str, Any],
        ) -> None:
            route = self._local_chat_route
            context = self._envelope.context
            if (
                route is None
                or (contract_id, operation_id) != route.registry.binding_key[1:]
                or query not in ({}, {"profile_id": context.profile_id})
                or not isinstance(result, Mapping)
                or result.get("profile_id") != context.profile_id
                or not isinstance(result.get("providers"), list)
            ):
                return
            expected = self._envelope.payload["provider_connection_id"]
            records = [
                item for item in result["providers"]
                if isinstance(item, Mapping) and item.get("provider_instance_id") == expected
            ]
            self._local_chat_selection = None
            if len(records) != 1:
                return
            record = records[0]
            revision, endpoint = record.get("record_revision"), record.get("endpoint")
            if (
                record.get("adapter_id") == "local-openai-compatible"
                and record.get("enabled") is True
                and record.get("credential_handle") is None
                and isinstance(endpoint, str) and endpoint
            ):
                native_revision = (
                    revision if type(revision) is int and 1 <= revision <= MAX_SAFE_INTEGER
                    else None
                )
                self._local_chat_selection = expected, native_revision, endpoint

        def post_saved_local_chat(
            self,
            connection: Mapping[str, Any],
            encoded: bytes,
            deadline_monotonic: float,
        ) -> bytes | dict[str, Any] | None:
            """Borrow the live signed local Adapter invocation for one POST."""
            return self._post_saved_local_chat(
                connection, encoded, deadline_monotonic, compile_request=False,
            )

        @property
        def supports_saved_local_chat_request_compilation(self) -> bool:
            """Check the captured route and the Launcher's negotiated input form."""
            return (
                self._local_chat_route is not None
                and native_provider_runtime is not None
                and getattr(native_saved_local_chat, "supports_request_compilation", False)
                is True
            )

        @property
        def supports_saved_local_chat_policy_compilation(self) -> bool:
            """Check the captured route and support for native saved model policy."""
            return (
                self.supports_saved_local_chat_request_compilation
                and getattr(native_saved_local_chat, "supports_policy_compilation", False)
                is True
            )

        def post_saved_local_chat_source(
            self,
            connection: Mapping[str, Any],
            request: Mapping[str, Any],
            deadline_monotonic: float,
            *,
            compile_policy: bool = False,
        ) -> bytes | dict[str, Any] | None:
            """Borrow the same live dispatch authority for a source-form request."""
            if not self.supports_saved_local_chat_request_compilation:
                return None
            if compile_policy and not self.supports_saved_local_chat_policy_compilation:
                return None
            return self._post_saved_local_chat(
                connection, request, deadline_monotonic, compile_request=True,
                compile_policy=compile_policy,
            )

        def _post_saved_local_chat(
            self,
            connection: Mapping[str, Any],
            request: bytes | Mapping[str, Any],
            deadline_monotonic: float,
            *,
            compile_request: bool,
            compile_policy: bool = False,
        ) -> bytes | dict[str, Any] | None:
            route, runtime = self._local_chat_route, native_provider_runtime
            executor = native_saved_local_chat
            if route is None or runtime is None or executor is None:
                return None
            self.assert_current()
            envelope = self._envelope
            selection = self._local_chat_selection
            if (
                selection is None
                or connection.get("adapter_id") != "local-openai-compatible"
                or connection.get("enabled") is not True
                or connection.get("credential_handle") is not None
                or connection.get("provider_instance_id") != selection[0]
                or connection.get("endpoint") != selection[2]
                or self._local_chat_attempted
                or (compile_request and self._local_chat_source_attempted)
            ):
                raise GlobalContractInvocationError(
                    "denied", "local provider connection binding changed",
                )
            if compile_request:
                self._local_chat_source_attempted = True
            instance, revision, endpoint = selection
            if revision is None:
                # Some older Registry documents predate record revisions.
                return None
            if (
                type(connection.get("record_revision")) is not int
                or connection["record_revision"] != revision
            ):
                raise GlobalContractInvocationError(
                    "denied", "local provider connection revision changed",
                )
            reservation = envelope.resource_reservation_id
            if production_admission.native_resources(reservation).memory_bytes < (
                SAVED_LOCAL_CHAT_MINIMUM_MEMORY
            ):
                return None
            deadline = min(envelope.deadline_monotonic, deadline_monotonic)
            dispatch_possible = False

            def guard() -> None:
                self.assert_current()
                if native_provider_runtime is not runtime:
                    raise AuthorityDenied("local provider runtime generation changed")
                child = envelope
                scope = self._scope.parent
                for edge in route.parents:
                    retained = parent_invocation_scopes.lookup(child.context.caller_session_id)
                    if (
                        scope is None or retained is None
                        or retained.envelope is not scope.envelope
                        or not matches_captured_edge(scope.envelope, edge)
                        or scope.envelope.lease.token == child.lease.token
                        or (
                            child.resource_reservation_id is not None
                            and child.resource_reservation_id == scope.envelope.resource_reservation_id
                        )
                        or scope.envelope.deadline_monotonic < child.deadline_monotonic
                    ):
                        raise AuthorityDenied("local provider retained invocation changed")
                    child, scope = scope.envelope, scope.parent
                if scope is not None or parent_invocation_scopes.lookup(
                    child.context.caller_session_id,
                ) is not None:
                    raise AuthorityDenied("local provider saved turn owner changed")
                runtime[1]()
                production_admission.native_resources(reservation)

            def mark_dispatch_possible() -> None:
                nonlocal dispatch_possible
                guard()
                if dispatch_possible:
                    raise AuthorityDenied("local provider dispatch permit was already offered")
                dispatch_possible = True

            self._local_chat_attempted = True
            guard()
            if isinstance(request, bytes):
                encoded = request
            else:
                source_fields = {"model_id", "provider_id", "messages", "parameters", "tools"}
                source = {
                    key: value for key, value in request.items() if key in source_fields
                }
                try:
                    encoded = json.dumps(
                        source, ensure_ascii=False, separators=(",", ":"), allow_nan=False,
                    ).encode("utf-8")
                except (TypeError, ValueError, RecursionError):
                    encoded = None
                if encoded is None or len(encoded) > SAVED_LOCAL_CHAT_MAX_INPUT_BYTES:
                    guard()
                    self._local_chat_attempted = False
                    return None
            try:
                result = executor(NativeSavedLocalChatRequest(
                    context=envelope.context, runtime_instance=runtime[0],
                    deadline_monotonic=deadline, assert_current=guard,
                    role=route.role, connection_id=instance, record_revision=revision,
                    endpoint=endpoint, input=encoded, assert_dispatch=guard,
                    mark_dispatch_possible=mark_dispatch_possible,
                    compile_request=compile_request,
                    compile_policy=compile_policy,
                ))
            except NativeProviderPrepareUnavailable:
                guard()
                if not dispatch_possible:
                    if compile_request:
                        # The authenticated exchange declined before a permit,
                        # so offer the compatibility body to the same authority.
                        self._local_chat_attempted = False
                    return None
                raise GlobalContractInvocationError(
                    "provider_unavailable", "local provider dispatch is unconfirmed",
                ) from None
            except NativeSavedLocalChatFailure as error:
                guard()
                failures = {
                    "denied": ("denied", "local provider authorization changed"),
                    "invalid": ("invalid_request", "local provider request is invalid"),
                    "invalid-response": ("invalid_response", "local provider response is too large"),
                }
                if compile_policy and not dispatch_possible:
                    failures.update({
                        "policy-model-denied": (
                            "denied", "model is not permitted by this connection",
                        ),
                        "policy-model-invalid": (
                            "invalid_request", "provider model ID is invalid",
                        ),
                        "policy-parameters-invalid": (
                            "invalid_request",
                            "request parameters cannot override the saved model route",
                        ),
                    })
                code, message = failures.get(
                    error.code, ("provider_unavailable", "local provider is unavailable"),
                )
                raise GlobalContractInvocationError(code, message) from None
            except (AuthorityDenied, PermissionError):
                raise
            except (OSError, RuntimeError):
                raise GlobalContractInvocationError(
                    "provider_unavailable", "local provider is unavailable",
                ) from None
            guard()
            if not dispatch_possible or type(result) not in (bytes, dict):
                raise AuthorityDenied("local provider result is not confirmed")
            return result

        def dispatch_bounded(
            self,
            *,
            allowed_contract_ids: frozenset[str],
            consumer_pack_id: str,
            contract_id: str,
            operation_id: str,
            payload: Mapping[str, Any],
            idempotency_key: str,
            timeout_ms: int | None,
            expected_payload_digest: str,
            evidence_ref: HostInvocationEvidenceReferenceV4 | None = None,
        ) -> Mapping[str, Any]:
            """Dispatch one durable typed attempt through the real Broker.

            Only Host-owned consumers reach this path.  The durable
            idempotency key, the caller's bounded timeout (which can only
            tighten the envelope deadline) and the digest of the pinned
            resolved input all reach the real ``RequestBroker``; credential
            transport stays disabled and declared-contract restrictions are
            identical to ``contract_client``.  No arbitrary frame override
            is accepted.
            """
            expected_pack_id = pack_by_principal.get(
                self._envelope.target_principal.value
            )
            if expected_pack_id != consumer_pack_id:
                raise AuthorityDenied("Host Provider consumer identity is invalid")
            if contract_id not in allowed_contract_ids:
                raise AuthorityDenied("Host Provider contract is not declared")
            if type(idempotency_key) is not str or not idempotency_key:
                raise AuthorityDenied("Host Provider idempotency key is invalid")
            if timeout_ms is not None and (
                type(timeout_ms) is not int or timeout_ms <= 0
            ):
                raise AuthorityDenied("Host Provider timeout bound is invalid")
            if (
                type(expected_payload_digest) is not str
                or not expected_payload_digest
            ):
                raise AuthorityDenied("Host Provider payload digest is invalid")
            session = _InvocationSession(
                self._envelope,
                presentation_owner=(
                    self._presentation_owner_principal_id,
                    self._presentation_owner_session_id,
                ),
            )
            evidence_scope: AbstractContextManager[None] = nullcontext()
            if evidence_ref is not None:
                if not isinstance(evidence_ref, HostInvocationEvidenceReferenceV4):
                    raise AuthorityDenied("Host evidence reference is invalid")
                issuer = principal_by_id.get(self._envelope.target_principal.value)
                if issuer is None:
                    raise AuthorityDenied("Host evidence issuer is unavailable")
                target = resolved_binding_by_edge.get(
                    (issuer.function_id, contract_id, operation_id)
                )
                if target is None:
                    raise AuthorityDenied("Host evidence target is not a selected edge")
                evidence_scope = invocation_evidence_registry.dispatch(
                    kind=evidence_ref.kind,
                    reference=evidence_ref.reference,
                    binding=self._evidence_binding(
                        issuer_principal=self._envelope.target_principal.value,
                        target_principal=target.principal_ref.value,
                        contract_id=contract_id,
                        contract_version=target.operation.contract_version,
                        operation_id=operation_id,
                        payload_digest=expected_payload_digest,
                        idempotency_key=idempotency_key,
                    ),
                    guard=self.assert_current,
                )
            with evidence_scope:
                return session.invoke(
                    contract_id, operation_id, dict(payload),
                    idempotency_key=idempotency_key, timeout_ms=timeout_ms,
                    expected_payload_digest=expected_payload_digest,
                )

        def _evidence_binding(
            self, *, issuer_principal: str, target_principal: str,
            contract_id: str, contract_version: str, operation_id: str, payload_digest: str,
            idempotency_key: str,
        ) -> EvidenceBinding:
            context = self._envelope.context
            return EvidenceBinding(
                issuer_principal=issuer_principal, target_principal=target_principal,
                contract_id=contract_id, contract_version=contract_version,
                operation_id=operation_id,
                payload_digest=payload_digest, idempotency_key=idempotency_key,
                profile_id=context.profile_id, plan_digest=context.plan_digest,
                activation_id=context.activation_id,
                activation_digest=context.activation_digest,
                security_epoch=context.security_epoch,
                presentation_owner_principal=self.presentation_owner_principal_id,
                presentation_owner_session=self.presentation_owner_session_id,
            )

        def invocation_evidence(self, kind: str) -> BoundInvocationEvidence:
            self.assert_current()
            envelope = self._envelope
            return invocation_evidence_registry.receive(
                kind=kind, receiver=envelope, guard=self.assert_current,
                binding=self._evidence_binding(
                    issuer_principal=envelope.context.caller_principal.value,
                    target_principal=envelope.target_principal.value,
                    contract_id=envelope.contract_id,
                    contract_version=envelope.contract_version,
                    operation_id=envelope.operation_id,
                    payload_digest=digest_payload(dict(envelope.payload)),
                    idempotency_key=envelope.idempotency_key or "",
                ),
            )

        def update_conversation_title(
            self, payload: Mapping[str, Any],
        ) -> Mapping[str, Any] | None:
            """Lend only this admitted signed Desktop title mutation."""
            return update_native_conversation_title(self, payload)

        def assert_current(self) -> None:
            """Fence durable coordination with actual lease and preserved ancestry."""
            with _capture_guard_traversal(assert_current_capture):
                self._scope.assert_current()
                if (
                    self._envelope.cancellation_requested.is_set()
                    or self._envelope.deadline_monotonic <= time.monotonic()
                ):
                    raise AuthorityDenied("Host Provider invocation is no longer active")
                if not dispatch_holder:
                    raise AuthorityDenied("Host Provider dispatch is not initialized")
                dispatch_holder[0].assert_current()

    def invocation_context(envelope: Any) -> HostProviderInvocationContextV4:
        return _HostInvocation(envelope)

    try:
        host_provider_state_root = SecureDirectory(authority_user_data / "host_provider_state").root
    except (OSError, SecurePersistenceError) as exc:
        raise AuthorityDenied("Host Provider state root is unavailable") from exc

    from core_runtime.host_contract import ExecutionProfileIdentity
    from core_runtime.project_directory_launcher import LauncherDirectoryPickerPort
    from tobkiri_host.directory_picker import CapturedDirectoryPicker
    from tobkiri_host.directory_selections import DirectorySelections

    directory_selections = DirectorySelections()
    directory_picker = CapturedDirectoryPicker(
        LauncherDirectoryPickerPort(ExecutionProfileIdentity(
            profile_id=str(profile["profile_id"]),
            profile_revision=str(plan["profile_revision"]),
            activation_id=str(active.activation["activation_id"]),
            plan_digest=str(plan["plan_digest"]),
        )), directory_selections,
    )
    from core_runtime.project_directory_port import ProjectDirectoryPort
    directory_selection_port = ProjectDirectoryPort(directory_picker, directory_selections)
    close_callbacks.append(directory_selection_port.close)

    from core_runtime.saved_tool_capture_v4 import (
        LOCAL_EXECUTOR_FUNCTION,
        LateBoundSavedToolConsentPortV4,
        optional_captured_consent_route,
        assert_saved_tool_requested_mode,
    )

    saved_tool_consent_port = LateBoundSavedToolConsentPortV4()
    saved_tool_mode_admission_holder: list[Callable[[Any], str]] = [
        assert_saved_tool_requested_mode
    ]

    def saved_tool_mode_admission(invocation: Any) -> str:
        return saved_tool_mode_admission_holder[0](invocation)
    approval_policy_capabilities_holder: list[Any] = []

    def project_approval_policy_capabilities(
        invocation: Any, applicability: Mapping[str, Any],
    ) -> Mapping[str, Any]:
        if len(approval_policy_capabilities_holder) != 1:
            raise PermissionError("approval policy capabilities are not captured")
        project = approval_policy_capabilities_holder[0]
        if type(invocation) is not _HostInvocation or not matches_reviewer_capabilities_root(
            invocation.envelope, invocation.parent_invocation,
        ):
            return project(invocation, applicability)

        # Bind the exact live request so its reviewer reads inherit the
        # capabilities deadline and cancellation through the regular Broker.
        cancellation = cancellation_handles.bind(
            group=(_APPROVAL_POLICY_CAPABILITIES_PACK, "approval-policy-capabilities"),
            role="execute",
            envelope=invocation.envelope,
            owner_principal=invocation.presentation_owner_principal_id,
            owner_session=invocation.presentation_owner_session_id,
            guard=invocation.assert_current,
        )
        with cancellation.track(invocation.envelope.context.request_id):
            return project(invocation, applicability)

    def borrow_turn_saved_context(invocation: Any) -> AbstractContextManager[Any]:
        invocation.assert_current()
        envelope = invocation.envelope
        matches = []
        for binding in catalog_bindings:
            if (binding.principal_ref.value == envelope.target_principal.value
                    and binding.operation.contract_id == envelope.contract_id
                    and binding.operation.operation_id == envelope.operation_id
                    and binding not in matches):
                matches.append(binding)
        if len(matches) != 1 or envelope.context.profile_id != str(profile["profile_id"]):
            raise AuthorityDenied("saved context invocation owner changed")
        consumer = matches[0]
        caller = consumer.function.function_id
        conversation_owner = resolved_binding_by_edge.get((caller,
            "tobkiri.resource.conversation.v1", "rumi_conversation_store_pack.conversation-resource"))
        project_owner = resolved_binding_by_edge.get((caller,
            "tobkiri.resource.project.state.v1", "tobkiri_ui_settings_pack.projects-read"))

        def read_project(payload):
            invocation.assert_current()
            return _InvocationSession(envelope, presentation_owner=(
                invocation.presentation_owner_principal_id, invocation.presentation_owner_session_id,
            )).invoke("tobkiri.resource.project.state.v1", "tobkiri_ui_settings_pack.projects-read", payload)

        return _borrow_selected_saved_context(
            operation=invocation, consumer=consumer, conversation_owner=conversation_owner, project_owner=project_owner,
            factories=loaded_host_factories, profile_id=str(profile["profile_id"]),
            presentation_owner=lambda: (invocation.presentation_owner_principal_id,
                                        invocation.presentation_owner_session_id),
            read_project=read_project, guard=invocation.assert_current,
        )

    def host_provider_capture_context(
        provider_bindings: tuple[ResolvedOperationBinding, ...],
        *,
        workspace_mutation_port: HostWorkspaceMutationPort | None,
        interactive_effect_port: LateBoundInteractiveEffectPort | None = None,
        declared_pack_data: tuple[CapturedHostPackDataV4, ...] = (),
        wake_port: LateBoundWakePortV4 | None = None,
        directory_port: ProjectDirectoryPort | None = None,
        saved_tool_port: Callable[..., Mapping[str, Any]] | None = None,
        saved_tool_mode_port: Callable[[Any], str] | None = None,
        capabilities_port: Callable[..., Mapping[str, Any]] | None = None,
        selected_tool_policy_port: Callable[[Any], Any] | None = None,
        action_approval_policy_port: Any | None = None,
        workflow_port: LateBoundWorkflowAttemptPortV4 | None = None,
        saved_turn_settlement_port: (
            Callable[[HostProviderInvocationContextV4], SavedTurnSettlementPort | None]
            | None
        ) = None,
        saved_turn_cancellation_port: (
            Callable[[HostProviderInvocationContextV4], SavedTurnCancellationPort | None]
            | None
        ) = None,
        conversation_confirmation_port: (
            Callable[
                [HostProviderInvocationContextV4], SavedConversationConfirmationPort | None
            ] | None
        ) = None,
        saved_message_append_port: (
            Callable[[HostProviderInvocationContextV4], SavedMessageAppendPort | None] | None
        ) = None,
    ) -> HostProviderCaptureContextV4:
        """Build one narrow, activation-bound capture context for a Provider."""

        return HostProviderCaptureContextV4(
            profile_id=str(profile["profile_id"]),
            plan_digest=str(plan["plan_digest"]),
            security_epoch=int(active.activation["security_epoch"]),
            activation=active.activation,
            state_root=host_provider_state_root,
            provider_bindings=provider_bindings,
            catalog_bindings=catalog_bindings,
            domain_ids=dynamic_domain_ids,
            user_data_root=authority_user_data,
            interactive_approval_port=authority_control,
            chat_approval_continuation_port=chat_approval_continuation,
            authority_approval_window_port=authority_approval_window,
            model_search_port=model_search_controller,
            interactive_effect_port=interactive_effect_port,
            workspace_mutation_port=workspace_mutation_port,
            directory_selection_port=directory_port,
            declared_pack_data=declared_pack_data,
            wake_port=wake_port,
            saved_tool_consent_port=saved_tool_port,
            saved_tool_mode_admission=saved_tool_mode_port,
            action_approval_policy_capabilities_port=capabilities_port,
            selected_tool_policy_port=selected_tool_policy_port,
            generation_budget_port=(
                credential_store_binding.generation_admission
                if credential_store_binding is not None
                and credential_store_binding.generation_admission is not None
                and all(item.function.function_id in {
                    "rumi_provider_registry_pack.provider-configure.prepare",
                    "rumi_provider_registry_pack.provider-configure.execute",
                    "rumi_credential_broker_pack.credential-broker.manage",
                } for item in provider_bindings)
                else None
            ),
            action_approval_policy_port=action_approval_policy_port,
            borrow_provider_configuration_publication=(
                borrow_provider_configuration_publication
                if native_remote_publication_edge is not None
                and provider_bindings == (
                    native_remote_publication_edge.resolved_binding,
                ) else None
            ),
            borrow_provider_model_access_publication=(
                borrow_provider_model_access_publication
                if native_model_access_execute_edge is not None
                and provider_bindings == (
                    native_model_access_execute_edge.resolved_binding,
                ) else None
            ),
            workflow_attempt_port=workflow_port,
            outbound_catalog_bindings=tuple(
                binding for key, binding in resolved_binding_by_edge.items()
                if key[0] in {item.function.function_id for item in provider_bindings}
            ),
            borrow_saved_context=(borrow_turn_saved_context
                if len(provider_bindings) == 1 and provider_bindings[0].function.function_id
                == "rumi_turn_runtime_pack.turn-runtime.saved" else None),
            borrow_saved_turn_settlement=saved_turn_settlement_port,
            borrow_saved_turn_cancellation=saved_turn_cancellation_port,
            borrow_saved_conversation_confirmation=conversation_confirmation_port,
            borrow_saved_message_append=saved_message_append_port,
        )

    broker_route = (
        calendar_job_routes.get("calendar-status")
        if native_job_dispatch_status is not None else None
    )
    if (
        broker_route is not None
        and broker_route.edges[3].resolved_binding.artifact.digest
        != _CALENDAR_STATUS_SCHEDULER_ARTIFACT
    ):
        broker_route = None
    broker_binding = broker_route.edges[2].resolved_binding if broker_route else None
    broker_owner: type | None = None
    loaded_host_factories: list[tuple[str, tuple[ResolvedOperationBinding, ...], Any, str]] = []
    for function_id, provider_bindings in sorted(binding_by_function.items()):
        captured_bindings = tuple(provider_bindings)
        factory, backend_id = _load_verified_host_provider_factory(
            pack_roots[provider_bindings[0].artifact.pack_id],
            function_id,
            captured_bindings,
        )
        if factory is None:
            continue
        if factory.function_id != function_id:
            raise AuthorityDenied("Host Provider hook Function identity changed")
        if broker_binding is not None and broker_binding in captured_bindings:
            module = accepted_host_provider_entry(
                pack_roots[broker_binding.artifact.pack_id], broker_binding, factory,
            )
            owner = vars(module).get("JobActionBroker")
            if (
                not module.__name__.endswith(".runtime.broker")
                or not isinstance(owner, type)
                or owner.__module__ != module.__name__
            ):
                raise AuthorityDenied("captured Calendar Broker owner is unavailable")
            broker_owner = owner
        loaded_host_factories.append((function_id, captured_bindings, factory, backend_id))
        local_request = getattr(factory, "local_model_request", None)
        if local_request is not None:
            if type(local_request) is not LocalModelRequest:
                raise AuthorityDenied("Host local model declaration is invalid")
            for binding in captured_bindings:
                principal = _binding_principal(binding)
                matches = tuple(
                    edge for edge in captured_edges
                    if edge.caller == principal
                    and edge.resolved_binding.operation.contract_id == LOCAL_REGISTRY_CONTRACT
                    and edge.resolved_binding.operation.operation_id == local_request.registry_operation_id
                )
                if (
                    binding.operation.contract_id != local_request.contract_id
                    or len(matches) != 1
                    or matches[0].target != _binding_principal(matches[0].resolved_binding)
                    or principal.principal_id in local_model_bindings
                ):
                    raise AuthorityDenied("Host local model dependency binding is invalid")
                local_model_bindings[principal.principal_id] = capture_local_model_binding(
                    binding, matches[0].resolved_binding,
                )
        cancellation_group = getattr(factory, "cancellation_group", None)
        if cancellation_group is not None:
            role = getattr(factory, "cancellation_role", None)
            if (
                not isinstance(cancellation_group, str)
                or not 0 < len(cancellation_group) <= 128
                or role not in {"execute", "stop"}
            ):
                raise AuthorityDenied("Host Provider cancellation declaration is invalid")
            for binding in captured_bindings:
                cancellation_roles[binding.principal_ref.value] = (
                    binding.artifact.pack_id, cancellation_group, role,
                )

    workflow_assembly = capture_workflow_port_assembly_v4(
        tuple(loaded_host_factories), captured_edges,
    )
    workflow_attempt_port = (
        LateBoundWorkflowAttemptPortV4() if workflow_assembly is not None else None
    )
    workflow_snapshot_entries: dict[WorkflowSnapshotEntry, _CapturedPlanEdge] = {}
    workflow_snapshot_routes: dict[
        str, list[tuple[
            WorkflowProviderSnapshotRole | WorkflowProviderHealthRole,
            _CapturedPlanEdge, tuple[_CapturedPlanEdge, ...],
        ]],
    ] = {}
    supports_workflow_snapshot = (
        getattr(native_provider_snapshot_reader, "supports_workflow", False) is True
    )
    supports_workflow_health = (
        getattr(native_provider_snapshot_reader, "supports_workflow_health", False) is True
    )
    if workflow_assembly is not None and (supports_workflow_snapshot or supports_workflow_health):
        workflow_principal_id = workflow_assembly.binding.principal_ref.value
        for operation in WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES:
            entry = select_original_chat_edge(
                desktop_shell_principal_ids, "tobkiri_workflow_pack", "tobkiri.workflow.v4",
                operation, "tobkiri.workflow.provider", EffectClass.PRIVILEGED,
            )
            if entry is not None and (
                entry.target.principal_id == workflow_principal_id
                and (*entry.binding_key[1:], workflow_principal_id)
                in workflow_assembly.admitted_invocations
            ):
                workflow_snapshot_entries[operation] = entry

        modalities = "rumi_ai_modality_pack"
        adapters = "rumi_provider_adapters_pack"
        workflow_text_gateway = (
            gateway_pack, "tobkiri.service.ai.text.generate.v1",
            f"{gateway_pack}.ai-gateway.text-generate", f"{gateway_pack}.ai-gateway.text-generate",
        )
        workflow_messages_gateway = (
            gateway_pack, "tobkiri.service.ai.messages.generate.v1",
            f"{gateway_pack}.ai-gateway.messages-generate",
            f"{gateway_pack}.ai-gateway.messages-generate",
        )
        workflow_paths: tuple[
            tuple[WorkflowProviderSnapshotRole, tuple[tuple[str, str, str, str], ...]], ...
        ] = (
            ("workflow-text", (workflow_text_gateway,)),
            ("workflow-messages", (workflow_messages_gateway,)),
            ("workflow-audio-transcribe", (
                (modalities, "tobkiri.service.ai.audio.transcribe.v1",
                 f"{modalities}.ai-transcribe", f"{modalities}.ai-modality.transcribe"),
                (adapters, "tobkiri.service.ai.provider.audio.transcribe.v1",
                 f"{adapters}.provider-audio-transcribe", f"{adapters}.provider.compatibility.audio_transcribe"),
            )),
            ("workflow-audio-speech", (
                (modalities, "tobkiri.service.ai.audio.speech.v1",
                 f"{modalities}.ai-speech", f"{modalities}.ai-modality.speech"),
                (adapters, "tobkiri.service.ai.provider.audio.speech.v1",
                 f"{adapters}.provider-audio-speech", f"{adapters}.provider.compatibility.audio_speech"),
            )),
        )
        if (
            supports_workflow_snapshot
            and getattr(native_provider_snapshot_reader, "supports_workflow_adapter", False) is True
        ):
            generate_adapter = (
                adapters, "tobkiri.service.ai.provider.generate.v1",
                f"{adapters}.provider-generate", f"{adapters}.provider.compatibility.generate",
            )
            workflow_paths += (
                ("workflow-text-adapter", (workflow_text_gateway, generate_adapter)),
                ("workflow-messages-adapter", (workflow_messages_gateway, generate_adapter)),
            )
        if workflow_snapshot_entries:
            for role, path in workflow_paths:
                health_role = (
                    WORKFLOW_PROVIDER_HEALTH_ROLES.get(role) if supports_workflow_health else None
                )
                if not supports_workflow_snapshot and health_role is None:
                    continue
                parents: list[_CapturedPlanEdge] = []
                caller_id = workflow_principal_id
                for pack_id, contract, operation, function in path:
                    selected = select_original_chat_edge(
                        {caller_id}, pack_id, contract, operation, function,
                        EffectClass.PRIVILEGED,
                    )
                    if selected is None:
                        break
                    parents.append(selected)
                    caller_id = selected.target.principal_id
                else:
                    lineage = tuple(reversed(parents))
                    if supports_workflow_snapshot:
                        read = select_original_registry_read(
                            {caller_id}, f"{_MODEL_PROVIDER_OPERATION}.generate",
                        )
                        if read is not None:
                            workflow_snapshot_routes.setdefault(caller_id, []).append(
                                (role, read, lineage)
                            )
                    if health_role is not None:
                        health = select_original_chat_edge(
                            {caller_id}, "rumi_provider_registry_pack", _PROVIDER_HEALTH_CONTRACT,
                            f"{_PROVIDER_HEALTH_OPERATION}.generate", _PROVIDER_HEALTH_FUNCTION,
                            EffectClass.PRIVILEGED,
                        )
                        if health is not None:
                            workflow_snapshot_routes.setdefault(caller_id, []).append(
                                (health_role, health, lineage)
                            )

    interactive_effect_coordinator = _interactive_effect_coordinator_factory(
        tuple(loaded_host_factories)
    )
    interactive_effect_port: LateBoundInteractiveEffectPort | None = None
    if interactive_effect_coordinator is not None:
        interactive_effect_port = LateBoundInteractiveEffectPort()

    native_prepare_edges: tuple[_CapturedPlanEdge, _CapturedPlanEdge] | None = None
    native_execute_edge: _CapturedPlanEdge | None = None
    native_provider_runtime: tuple[str, Callable[[], None]] | None = None

    def publish_native_provider_runtime(
        instance: str, check: Callable[[], None],
    ) -> None:
        nonlocal native_provider_runtime
        native_provider_runtime = (instance, check)

    if (
        native_provider_prepare_planner is not None
        and interactive_effect_coordinator is not None
        and "." not in profile_id
    ):
        coordinator_binding = interactive_effect_coordinator[1][0]
        shell_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id in shell_principal_ids
            and edge.resolved_binding == coordinator_binding
            and is_exact_original_python_edge(
                edge, "rumi_host_authority_bridge_pack.host-authority.interactive-effect",
            )
        )
        prepare_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id == coordinator_binding.principal_ref.value
            and edge.resolved_binding.artifact.pack_id == "rumi_provider_registry_pack"
            and edge.resolved_binding.operation.contract_id
            == NATIVE_PROVIDER_PREPARE_CONTRACT
            and edge.resolved_binding.operation.operation_id
            == NATIVE_PROVIDER_PREPARE_OPERATION
            and is_exact_original_python_edge(edge, NATIVE_PROVIDER_PREPARE_FUNCTION)
        )
        if len(shell_edges) == len(prepare_edges) == 1:
            native_prepare_edges = shell_edges[0], prepare_edges[0]
            execute_edges = tuple(
                edge for edge in captured_edges
                if edge.caller.principal_id == coordinator_binding.principal_ref.value
                and edge.resolved_binding.artifact.pack_id
                == "rumi_provider_registry_pack"
                and edge.resolved_binding.operation.contract_id
                == NATIVE_PROVIDER_PREPARE_CONTRACT
                and edge.resolved_binding.operation.operation_id
                == NATIVE_PROVIDER_EXECUTE_OPERATION
                and is_exact_original_python_edge(
                    edge, NATIVE_PROVIDER_EXECUTE_FUNCTION, "interactive_only",
                )
            )
            if len(execute_edges) == 1 and (
                credential_store_binding is None
                or credential_store_binding.generation_admission is None
            ):
                native_execute_edge = execute_edges[0]

    native_remote_publication_edge: _CapturedPlanEdge | None = None
    if (
        native_provider_remote_publication is not None
        and interactive_effect_coordinator is not None
        and "." not in profile_id
    ):
        coordinator_binding = interactive_effect_coordinator[1][0]
        remote_execute_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id == coordinator_binding.principal_ref.value
            and edge.resolved_binding.artifact.pack_id == "rumi_provider_registry_pack"
            and edge.resolved_binding.operation.contract_id
            == NATIVE_PROVIDER_PREPARE_CONTRACT
            and edge.resolved_binding.operation.operation_id
            == NATIVE_PROVIDER_EXECUTE_OPERATION
            and is_exact_original_python_edge(
                edge, NATIVE_PROVIDER_EXECUTE_FUNCTION, "interactive_only",
            )
        )
        if len(remote_execute_edges) == 1:
            native_remote_publication_edge = remote_execute_edges[0]
    native_remote_publication_key = (
        (*native_remote_publication_edge.binding_key[1:],
         native_remote_publication_edge.target.principal_id)
        if native_remote_publication_edge is not None else None
    )
    remote_publications: WeakValueDictionary[int, RequestEnvelope] = (
        WeakValueDictionary()
    )
    remote_publication_lock = threading.Lock()

    def remote_publication_possible(envelope: RequestEnvelope) -> bool:
        with remote_publication_lock:
            return remote_publications.get(id(envelope)) is envelope

    def is_native_remote_publication_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        request = payload.get("request")
        return (
            native_remote_publication_edge is not None
            and context.caller_principal.value
            == native_remote_publication_edge.caller.principal_id
            and set(payload) == {"request", "plan"}
            and isinstance(request, Mapping)
            and request.get("protocol") in ("openai-compatible", "anthropic")
            and isinstance(payload.get("plan"), Mapping)
        )

    @contextmanager
    def borrow_provider_configuration_publication(
        invocation: HostProviderInvocationContextV4,
    ) -> Iterator[ProviderConfigurationPublication | None]:
        """Lend only this original approved execute's post-ACK public writer."""
        edge = native_remote_publication_edge
        runtime = native_provider_runtime
        if (
            edge is None or native_provider_remote_publication is None
            or runtime is None
        ):
            yield None
            return
        if type(invocation) is not _HostInvocation:
            raise ProviderConfigurationPublicationDenied(
                "native Provider publication context is unavailable"
            )
        envelope = invocation.envelope
        if not is_native_remote_publication_route(envelope.context, envelope.payload):
            yield None
            return
        if not matches_captured_edge(envelope, edge):
            raise ProviderConfigurationPublicationDenied(
                "native Provider publication lineage changed"
            )
        reservation = envelope.resource_reservation_id
        scope_thread = threading.get_ident()
        scope_active = True
        attempted = False
        owner = (
            invocation.presentation_owner_principal_id,
            invocation.presentation_owner_session_id,
        )

        def guard() -> None:
            if (
                not scope_active or threading.get_ident() != scope_thread
                or native_provider_runtime is not runtime
            ):
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication scope changed"
                )
            try:
                invocation.assert_current()
                runtime[1]()
                with caller_session_bindings_lock:
                    if presentation_owner_bindings.get(
                        envelope.context.caller_session_id,
                    ) != owner:
                        raise ProviderConfigurationPublicationDenied(
                            "native Provider publication approval owner changed"
                        )
                production_admission.native_resources(reservation)
            except Exception:
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication is no longer authorized"
                ) from None

        guard()
        resources = production_admission.native_resources(reservation)
        if resources.memory_bytes < MINIMUM_PREPARE_MEMORY:
            yield None
            return
        lease, _state, _epoch, _revoked = authority_store.inspect_dispatch_authority(
            envelope.lease.token.decode("ascii"),
        )
        grant = authority_store.get_grant(lease.grant_id)
        if (
            grant is None or grant.lifetime is not GrantLifetime.ONE_SHOT
            or grant.approval_id is None
            or grant.scope.exact_request_digest != envelope.request_digest
            or lease.authorized_scope.exact_request_digest != envelope.request_digest
        ):
            raise ProviderConfigurationPublicationDenied(
                "native Provider publication lacks an exact approval"
            )
        transport = native_provider_remote_publication

        def publish(
            prepared_record: Mapping[str, Any], credential_handle: str,
            expected_revision: Any,
        ) -> bool:
            nonlocal attempted
            guard()
            if attempted:
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication cannot be retried"
                )
            original_plan = envelope.payload["plan"]
            if (
                not isinstance(original_plan, Mapping)
                or type(expected_revision)
                is not type(original_plan.get("expected_revision"))
                or expected_revision != original_plan.get("expected_revision")
                or prepared_record.get("credential_handle") is not None
                or any(
                    prepared_record.get(key) != original_plan.get(key)
                    for key in ("provider_instance_id", "adapter_id", "endpoint")
                )
                or "key_value" in prepared_record
            ):
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication DATA binding changed"
                )

            def mark_publication() -> None:
                guard()
                with remote_publication_lock:
                    if remote_publications.get(id(envelope)) is not None:
                        raise ProviderConfigurationPublicationDenied(
                            "native Provider publication permit was already offered"
                        )
                    remote_publications[id(envelope)] = envelope

            attempted = True
            try:
                result = transport(NativeProviderRemotePublicationRequest(
                    context=envelope.context, runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard, prepared_record=prepared_record,
                    credential_handle=credential_handle,
                    expected_revision=expected_revision,
                    mark_publication_possible=mark_publication,
                ))
            except NativeProviderRemotePublicationUnsupported:
                guard()
                if remote_publication_possible(envelope):
                    raise OSError("Provider Registry publication is unconfirmed") from None
                return False
            except NativeProviderRemotePublicationFailure as error:
                guard()
                if error.code == "provider-remote-publication-source-value-error":
                    raise ValueError("Provider Registry save was rejected") from None
                if error.code == "provider-remote-publication-source-conflict":
                    from ecosystem.rumi_provider_registry_pack.runtime.registry import (
                        ProviderRegistryConflict,
                    )
                    raise ProviderRegistryConflict(
                        "provider registry revision is stale"
                    ) from None
                if error.code == "provider-remote-publication-source-failure":
                    raise OSError("Provider Registry save was not confirmed") from None
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication is unavailable"
                ) from None
            except NativeProviderRemotePublicationUnconfirmed:
                raise OSError("Provider Registry publication is unconfirmed") from None
            except Exception:
                raise ProviderConfigurationPublicationDenied(
                    "native Provider publication was denied"
                ) from None
            guard()
            if (
                not remote_publication_possible(envelope)
                or type(result) is not dict or result != {"saved": True}
                or type(result.get("saved")) is not bool
            ):
                raise OSError("Provider Registry publication is unconfirmed")
            return True

        try:
            yield publish
        finally:
            scope_active = False

    native_model_access_effect_edges: tuple[
        _CapturedPlanEdge, _CapturedPlanEdge,
    ] | None = None
    native_model_access_execute_edge: _CapturedPlanEdge | None = None
    model_access_effect_invocation: contextvars.ContextVar[_HostInvocation | None] = (
        contextvars.ContextVar("model_access_effect_invocation", default=None)
    )
    if (
        (
            native_model_access_effect_validator is not None
            or native_model_access_publication is not None
        )
        and interactive_effect_coordinator is not None
    ):
        coordinator_binding = interactive_effect_coordinator[1][0]
        coordinator_principal = coordinator_binding.principal_ref.value
        spec = INTERACTIVE_EFFECT_SPECS["provider_model_access"]
        shell_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id in shell_principal_ids
            and edge.resolved_binding == coordinator_binding
            and is_exact_original_python_edge(
                edge, "rumi_host_authority_bridge_pack.host-authority.interactive-effect",
            )
        )
        prepare_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id == coordinator_principal
            and edge.resolved_binding.artifact.pack_id == "rumi_provider_registry_pack"
            and edge.resolved_binding.operation.contract_id == spec.prepare_contract_id
            and edge.resolved_binding.operation.operation_id == spec.prepare_operation_id
            and is_exact_original_python_edge(
                edge, "rumi_provider_registry_pack.model-access.prepare",
            )
        )
        if len(shell_edges) == len(prepare_edges) == 1:
            if native_model_access_effect_validator is not None:
                native_model_access_effect_edges = shell_edges[0], prepare_edges[0]
            if native_model_access_publication is not None:
                execute_edges = tuple(
                    edge for edge in captured_edges
                    if edge.caller.principal_id == coordinator_principal
                    and edge.resolved_binding.artifact.pack_id
                    == "rumi_provider_registry_pack"
                    and edge.resolved_binding.operation.contract_id
                    == spec.execute_contract_id
                    and edge.resolved_binding.operation.operation_id
                    == spec.execute_operation_id
                    and is_exact_original_python_edge(
                        edge, "rumi_provider_registry_pack.model-access.execute",
                        "interactive_only",
                    )
                )
                if len(execute_edges) == 1:
                    native_model_access_execute_edge = execute_edges[0]

    native_model_access_execute_key = (
        (*native_model_access_execute_edge.binding_key[1:],
         native_model_access_execute_edge.target.principal_id)
        if native_model_access_execute_edge is not None else None
    )

    def is_native_model_access_publication_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        edge = native_model_access_execute_edge
        return (
            edge is not None
            and context.caller_principal.value == edge.caller.principal_id
            and set(payload) - {"_session_id"} == {"request", "plan"}
            and isinstance(payload.get("request"), Mapping)
            and isinstance(payload.get("plan"), Mapping)
        )

    @contextmanager
    def borrow_provider_model_access_publication(
        invocation: HostProviderInvocationContextV4,
    ) -> Iterator[ProviderModelAccessPublication | None]:
        """Lend the actual approved execute its original registry write."""
        edge = native_model_access_execute_edge
        runtime = native_provider_runtime
        custody = native_model_access_publication
        if edge is None or runtime is None or custody is None:
            yield None
            return
        if type(invocation) is not _HostInvocation:
            raise AuthorityDenied("native Model Access execute is unavailable")
        envelope = invocation.envelope
        if not is_native_model_access_publication_route(
            envelope.context, envelope.payload,
        ):
            yield None
            return
        owner = (
            invocation.presentation_owner_principal_id,
            invocation.presentation_owner_session_id,
        )
        reservation = envelope.resource_reservation_id

        def guard() -> None:
            if native_provider_runtime is not runtime or not matches_captured_edge(
                envelope, edge,
            ):
                raise AuthorityDenied("native Model Access execute lineage changed")
            invocation.assert_current()
            runtime[1]()
            with caller_session_bindings_lock:
                if presentation_owner_bindings.get(
                    envelope.context.caller_session_id,
                ) != owner:
                    raise AuthorityDenied("native Model Access approval owner changed")
            production_admission.native_resources(reservation)

        guard()
        resources = production_admission.native_resources(reservation)
        if resources.memory_bytes < MINIMUM_PREPARE_MEMORY:
            yield None
            return
        lease, _, _, _ = authority_store.inspect_dispatch_authority(
            envelope.lease.token.decode("ascii"),
        )
        grant = authority_store.get_grant(lease.grant_id)
        if (
            grant is None or grant.lifetime is not GrantLifetime.ONE_SHOT
            or grant.approval_id is None
            or grant.scope.exact_request_digest != envelope.request_digest
            or lease.authorized_scope.exact_request_digest != envelope.request_digest
        ):
            raise AuthorityDenied("native Model Access lacks an exact approval")
        with custody.borrow(envelope, runtime[0], guard) as publish:
            yield publish

    native_model_access_effect_key = (
        (*native_model_access_effect_edges[0].binding_key[1:],
         native_model_access_effect_edges[0].target.principal_id)
        if native_model_access_effect_edges is not None else None
    )

    def wrap_model_access_effect_coordinator(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        """Retain the original coordinator's exact Host inspection scope."""
        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if (
                native_model_access_effect_edges is None
                or payload.get("phase") != "prepare"
                or payload.get("effect_kind") != "provider_model_access"
            ):
                return contribution.invoke(operation_id, payload, invocation)
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Model Access coordinator is unavailable")
            envelope = invocation.envelope
            edge = native_model_access_effect_edges[0]
            if (
                not matches_captured_edge(envelope, edge)
                or operation_id != edge.binding_key[2]
                or payload is not envelope.payload
                or invocation.parent_invocation is not None
            ):
                # Other original coordinator paths retain their original owner.
                return contribution.invoke(operation_id, payload, invocation)
            invocation.assert_current()
            token = model_access_effect_invocation.set(invocation)
            try:
                result = contribution.invoke(operation_id, payload, invocation)
                invocation.assert_current()
                return result
            finally:
                model_access_effect_invocation.reset(token)

        return replace(contribution, invoke=invoke)

    def validate_model_access_effect(
        request: Mapping[str, Any], effect_plan: Mapping[str, Any],
    ) -> bool:
        """Borrow live coordinator resources without replacing its DATA values."""
        invocation = model_access_effect_invocation.get()
        runtime = native_provider_runtime
        if (
            invocation is None or native_model_access_effect_edges is None
            or native_model_access_effect_validator is None or runtime is None
        ):
            return False
        envelope = invocation.envelope
        edge = native_model_access_effect_edges[0]
        reservation = envelope.resource_reservation_id

        def guard() -> None:
            if (
                model_access_effect_invocation.get() is not invocation
                or native_provider_runtime is not runtime
                or not matches_captured_edge(envelope, edge)
                or envelope.payload.get("phase") != "prepare"
                or envelope.payload.get("effect_kind") != "provider_model_access"
            ):
                raise AuthorityDenied("native Model Access coordinator changed")
            invocation.assert_current()
            runtime[1]()
            production_admission.native_resources(reservation)

        guard()
        resources = production_admission.native_resources(reservation)
        if resources.memory_bytes < MINIMUM_PREPARE_MEMORY:
            return False
        result = native_model_access_effect_validator(
            NativeModelAccessEffectValidationRequest(
                context=envelope.context, runtime_instance=runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=guard, request=request, plan=effect_plan,
            )
        )
        guard()
        if type(result) is not dict or result != {"valid": True} or (
            type(result.get("valid")) is not bool
        ):
            raise AuthorityDenied("native Model Access validation result changed")
        return True

    native_model_settings_edge: _CapturedPlanEdge | None = None
    if native_model_settings_reader is not None:
        model_settings_edges = tuple(
            edge for edge in captured_edges
            if edge.caller.principal_id in shell_principal_ids
            and edge.caller.function_id == "shell.tauri.default"
            and edge.resolved_binding.artifact.pack_id == NATIVE_MODEL_SETTINGS_PACK
            and edge.resolved_binding.operation.contract_id
            == NATIVE_MODEL_SETTINGS_CONTRACT
            and edge.resolved_binding.operation.operation_id
            == NATIVE_MODEL_SETTINGS_OPERATION
            and edge.resolved_binding.operation.effect_class is EffectClass.READ
            and is_exact_original_python_edge(edge, NATIVE_MODEL_SETTINGS_FUNCTION)
        )
        if len(model_settings_edges) == 1:
            native_model_settings_edge = model_settings_edges[0]

    reviewer_capabilities_edge = select_original_chat_edge(
        desktop_shell_principal_ids,
        _APPROVAL_POLICY_CAPABILITIES_PACK,
        *_APPROVAL_POLICY_CAPABILITIES,
        _APPROVAL_POLICY_CAPABILITIES_FUNCTION,
        EffectClass.PRIVILEGED,
    )
    reviewer_capabilities_domain = None
    if reviewer_capabilities_edge is not None:
        operation = reviewer_capabilities_edge.resolved_binding.operation
        if (
            reviewer_capabilities_edge.caller.operation_id == "present"
            and reviewer_capabilities_edge.binding_key in profile_edge_authority_records
            and reviewer_capabilities_edge.target.function_implementation_digest
            == _APPROVAL_POLICY_CAPABILITIES_IMPLEMENTATION
            and operation.revision_digest == _APPROVAL_POLICY_CAPABILITIES_REVISION
            and operation.contract_version == "1.0.0"
            and operation.idempotency == "none"
            and operation.reconcile_operation is None
        ):
            reviewer_capabilities_domain = authority_target_domain(
                reviewer_capabilities_edge.resolved_binding,
            )
        else:
            reviewer_capabilities_edge = None

    # The desktop and private Reviewer reads retain their distinct caller grants.
    native_ui_settings_view_edges: dict[
        NativeUiSettingsViewRole,
        tuple[_CapturedPlanEdge, _CapturedPlanEdge, _CapturedPlanEdge],
    ] = {}
    for role, (function_id, operation_id) in _UI_SETTINGS_VIEW_OPERATIONS.items():
        if role not in native_ui_settings_view:
            continue
        if role == "reviewer-settings":
            if reviewer_saved_complete is None and reviewer_capabilities_edge is None:
                continue
            callers = {
                edge.caller.principal_id for edge in captured_edges
                if edge.caller.function_id
                == "rumi_host_authority_bridge_pack.host-authority.approval-policy"
                and edge.caller.operation_id == "host.action_approval_policy.select"
            }
            caller_operation = "host.action_approval_policy.select"
        else:
            callers = desktop_shell_principal_ids
            caller_operation = "present"
        outer = select_original_chat_edge(
            callers, _UI_SETTINGS_VIEW_PACK,
            _UI_SETTINGS_VIEW_CONTRACT, operation_id, function_id, EffectClass.PRIVILEGED,
        )
        if (
            outer is None or outer.caller.operation_id != caller_operation
            or outer.binding_key not in profile_edge_authority_records
        ):
            continue
        operation = outer.resolved_binding.operation
        if (
            outer.target.function_implementation_digest != _UI_PRESENTATION_CALLER_IMPLEMENTATION
            or operation.revision_digest != _UI_PRESENTATION_CALLER_CONTRACT_REVISION
            or operation.contract_version != "1.0.0"
            or operation.idempotency != "none"
            or operation.reconcile_operation is not None
        ):
            continue

        children = []
        for key, pack, function, revision, implementation, effect in (
            (
                (NATIVE_MODEL_SETTINGS_CONTRACT, NATIVE_MODEL_SETTINGS_OPERATION),
                NATIVE_MODEL_SETTINGS_PACK, NATIVE_MODEL_SETTINGS_FUNCTION,
                _UI_SETTINGS_MODEL_REVISION, _UI_SETTINGS_MODEL_IMPLEMENTATION, EffectClass.READ,
            ),
            (
                _PRESENTATION_OPERATION, "defaultspack", _PRESENTATION_FUNCTION,
                _PRESENTATION_CONTRACT_REVISION, _PRESENTATION_IMPLEMENTATION, EffectClass.PURE,
            ),
        ):
            candidates = tuple(
                edge for edge in captured_edges
                if edge.caller == outer.target and edge.binding_key[1:] == key
            )
            if len(candidates) != 1:
                break
            child = candidates[0]
            signed = child.resolved_binding.operation
            presentation = key == _PRESENTATION_OPERATION
            if (
                child.resolved_binding.artifact.pack_id != pack
                or child.target.function_implementation_digest != implementation
                or signed.revision_digest != revision
                or signed.contract_version != "1.0.0"
                or signed.effect_class is not effect
                or signed.idempotency != "none"
                or signed.reconcile_operation is not None
                or child.binding_key not in profile_edge_authority_records
                or not is_exact_original_python_edge(
                    child, function,
                    backend="tobkiri.python-pack-v4" if presentation else "tobkiri.python-host-v4",
                    execution_kind="pack_vm" if presentation else "host_extension",
                    domain_kind="pack_vm" if presentation else "dedicated_process",
                )
            ):
                break
            children.append(child)
        if len(children) == 2:
            native_ui_settings_view_edges[role] = (outer, children[0], children[1])
    reviewer_settings_captured = "reviewer-settings" in native_ui_settings_view_edges
    reviewer_quote_result_captured = (
        native_ai_gateway_reviewer_quote_result_projector is not None
        and reviewer_quote_edge is not None
    )
    reviewer_generate_result_captured = (
        native_ai_gateway_reviewer_generate_result_projector is not None
        and reviewer_generate_edge is not None
        and reviewer_saved_complete is not None
    )
    reviewer_dispatches = (
        ReviewerDispatchRegistry(
            settings_read=reviewer_settings_captured,
            gateway=bool(reviewer_health_routes),
            quote_result=reviewer_quote_result_captured,
            generate_result=reviewer_generate_result_captured,
        )
        if (
            reviewer_health_routes
            or reviewer_settings_captured
            or reviewer_quote_result_captured
            or reviewer_generate_result_captured
        )
        else None
    )

    native_ui_preferences_edge: _CapturedPlanEdge | None = None
    if capture_native_ui_preferences is not None:
        preferences_edges = []
        for edge in captured_edges:
            operation = edge.resolved_binding.operation
            if (
                edge.caller.principal_id in shell_principal_ids
                and edge.caller.function_id == "shell.tauri.default"
                and edge.resolved_binding.artifact.pack_id == NATIVE_UI_PREFERENCES_PACK
                and operation.contract_id == NATIVE_UI_PREFERENCES_CONTRACT
                and operation.operation_id == NATIVE_UI_PREFERENCES_OPERATION
                and operation.contract_version == "1.0.0"
                and operation.revision_digest == (
                    "sha256:"
                    "828c859e8c2712743194a9ec053fbe6e5e492baeb7ecf1c6a9ac375b08774dd3"
                )
                and operation.effect_class is EffectClass.PRIVILEGED
                and operation.idempotency == "none"
                and operation.reconcile_operation is None
                and is_exact_original_python_edge(edge, NATIVE_UI_PREFERENCES_FUNCTION)
            ):
                preferences_edges.append(edge)
        if len(preferences_edges) == 1:
            native_ui_preferences_edge = preferences_edges[0]

    native_ui_model_state_edges: dict[str, _CapturedPlanEdge] = {}
    if capture_native_ui_model_state is not None:
        model_state_routes = (
            (
                "read", NATIVE_UI_MODEL_STATE_READ_CONTRACT,
                NATIVE_UI_MODEL_STATE_READ_OPERATION,
                NATIVE_UI_MODEL_STATE_READ_FUNCTION,
            ),
            (
                "write", NATIVE_UI_MODEL_STATE_WRITE_CONTRACT,
                NATIVE_UI_MODEL_STATE_WRITE_OPERATION,
                NATIVE_UI_MODEL_STATE_WRITE_FUNCTION,
            ),
        )
        for method, contract_id, operation_id, function_id in model_state_routes:
            matching_edges = tuple(
                edge for edge in captured_edges
                if edge.caller.principal_id in shell_principal_ids
                and edge.caller.function_id == "shell.tauri.default"
                and edge.resolved_binding.artifact.pack_id == NATIVE_UI_MODEL_STATE_PACK
                and edge.resolved_binding.operation.contract_id == contract_id
                and edge.resolved_binding.operation.operation_id == operation_id
                and edge.resolved_binding.operation.effect_class is EffectClass.PRIVILEGED
                and is_exact_original_python_edge(edge, function_id)
            )
            if len(matching_edges) == 1:
                native_ui_model_state_edges[method] = matching_edges[0]

    projected_snapshot_routes: dict[
        str, tuple[
            ProjectedProviderSnapshotRole, _CapturedPlanEdge, _CapturedPlanEdge | None,
        ],
    ] = {}
    supports_projected_snapshot = (
        getattr(native_provider_snapshot_reader, "supports_projected", False) is True
    )

    if supports_projected_snapshot:
        settings_read = select_original_registry_read(desktop_shell_principal_ids)
        if settings_read is not None:
            projected_snapshot_routes[settings_read.caller.principal_id] = (
                "shell-settings", settings_read, None,
            )
    if getattr(native_provider_snapshot_reader, "supports_query", False) is True:
        query_parents: tuple[tuple[ProjectedProviderSnapshotRole, str, str, str, str], ...] = (
            (
                "model-search", "tobkiri_ui_settings_pack",
                "tobkiri.resource.ui.model-search.v1", "tobkiri_ui_settings_pack.model-search",
                "tobkiri.ui.model-search.read",
            ),
            (
                "command-datasource", "rumi_command_protocol_pack",
                "tobkiri.resource.command.datasource.v1", "command.datasource.query",
                "rumi_command_protocol_pack.command.datasource",
            ),
        )
        for role, pack_id, contract, operation, function in query_parents:
            query = select_original_chat_edge(
                desktop_shell_principal_ids, pack_id, contract, operation, function,
                EffectClass.PRIVILEGED,
            )
            if query is not None:
                read = select_original_registry_read({query.target.principal_id})
                if read is not None:
                    projected_snapshot_routes[read.caller.principal_id] = (role, read, query)

    model_access_snapshot_routes: dict[
        str, tuple[ModelAccessProviderSnapshotRole, _CapturedPlanEdge]
    ] = {}
    if getattr(native_provider_snapshot_reader, "supports_model_access", False) is True:
        model_access_operations: tuple[tuple[ModelAccessProviderSnapshotRole, str], ...] = (
            ("model-access-read", "read"), ("model-access-catalog", "catalog"),
        )
        for role, name in model_access_operations:
            operation = f"rumi_provider_registry_pack.{role}"
            edge = select_original_registry_read(
                desktop_shell_principal_ids, operation,
                f"rumi_provider_registry_pack.model-access.{name}",
            )
            if edge is not None:
                model_access_snapshot_routes[operation] = role, edge

    native_model_save_edge: _CapturedPlanEdge | None = None
    if native_model_save_writer is not None or supports_projected_snapshot:
        manage = select_original_chat_edge(
            desktop_shell_principal_ids, NATIVE_MODEL_SETTINGS_PACK, _MODEL_SAVE_CONTRACT,
            _MODEL_SAVE_OPERATION, _MODEL_SAVE_FUNCTION, EffectClass.PRIVILEGED,
        )
        if manage is not None:
            provider_read = select_original_registry_read({manage.target.principal_id})
            if provider_read is not None:
                if native_model_save_writer is not None:
                    native_model_save_edge = manage
                if supports_projected_snapshot:
                    projected_snapshot_routes[provider_read.caller.principal_id] = (
                        "model-save", provider_read, manage,
                    )

    native_conversation_title_edge = (
        select_original_chat_edge(
            desktop_shell_principal_ids, CONVERSATION_TITLE_PACK,
            CONVERSATION_TITLE_CONTRACT, CONVERSATION_TITLE_OPERATION,
            CONVERSATION_TITLE_FUNCTION, EffectClass.PRIVILEGED,
        ) if native_conversation_title_writer is not None else None
    )
    native_conversation_title_key = (
        (CONVERSATION_TITLE_CONTRACT, CONVERSATION_TITLE_OPERATION,
         native_conversation_title_edge.target.principal_id)
        if native_conversation_title_edge is not None else None
    )

    def is_native_conversation_title_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        scope = current_conversation_title_http_scope()
        edge = native_conversation_title_edge
        patch = payload.get("patch")
        if (
            scope is None or edge is None or not dispatch_holder
            or scope.session is not dispatch_holder[0]
            or context.caller_principal.value != edge.caller.principal_id
            or context.caller_session_id != authority_session_id(
                scope.panel_session_id, context.caller_principal.value,
            )
            or parent_invocation_scopes.lookup(context.caller_session_id) is not None
            or payload.get("_session_id", scope.panel_session_id)
            != scope.panel_session_id
            or payload.get("profile_id") != context.profile_id
            or payload.get("operation") != "update"
            or set(payload) - {"_session_id"} != {
                "profile_id", "operation", "conversation_id", "patch",
                "expected_conversation_revision",
            }
            or not isinstance(patch, Mapping) or set(patch) != {"title"}
            or not isinstance(payload["conversation_id"], str)
            or not payload["conversation_id"]
            or type(payload["expected_conversation_revision"]) is not int
            or payload["expected_conversation_revision"] < 1
        ):
            return False
        # Preserve numeric DATA spelling; Python equality alone aliases True/1.
        try:
            return json.dumps(
                {key: value for key, value in payload.items() if key != "_session_id"},
                ensure_ascii=True, allow_nan=False, sort_keys=True,
                separators=(",", ":"),
            ) == json.dumps(
                dict(scope.normalized_payload), ensure_ascii=True,
                allow_nan=False, sort_keys=True, separators=(",", ":"),
            )
        except (ValueError, TypeError, RecursionError):
            return False

    def update_native_conversation_title(
        invocation: _HostInvocation, payload: Mapping[str, Any],
    ) -> Mapping[str, Any] | None:
        scope = current_conversation_title_http_scope()
        edge = native_conversation_title_edge
        runtime = native_provider_runtime
        writer = native_conversation_title_writer
        if scope is None or edge is None or writer is None or runtime is None:
            return None
        envelope = invocation.envelope
        if not is_native_conversation_title_route(envelope.context, payload):
            return None
        if (
            payload is not envelope.payload
            or invocation.parent_invocation is not None
            or not matches_captured_edge(envelope, edge)
            or envelope.contract_id != CONVERSATION_TITLE_CONTRACT
            or envelope.operation_id != CONVERSATION_TITLE_OPERATION
            or scope.runtime_instance != runtime[0]
        ):
            raise AuthorityDenied("native Conversation title lineage changed")
        scope_thread = threading.get_ident()
        scope_active = True

        def guard() -> None:
            if (
                not scope_active or threading.get_ident() != scope_thread
                or current_conversation_title_http_scope() is not scope
                or native_provider_runtime is not runtime
                or not is_native_conversation_title_route(envelope.context, payload)
            ):
                raise AuthorityDenied("native Conversation title capture changed")
            invocation.assert_current()
            scope.assert_current()
            runtime[1]()
            production_admission.native_resources(envelope.resource_reservation_id)

        guard()
        resources = production_admission.native_resources(
            envelope.resource_reservation_id,
        )
        if resources.memory_bytes < MINIMUM_PREPARE_MEMORY:
            return None
        if invocation._conversation_title_attempted:
            raise AuthorityDenied("native Conversation title cannot be retried")
        invocation._conversation_title_attempted = True
        request = {
            key: payload[key] for key in (
                "conversation_id", "expected_conversation_revision", "patch",
            )
        }
        try:
            result = writer(NativeConversationTitleRequest(
                context=envelope.context, runtime_instance=runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=guard, request=request,
                mark_publication_possible=(
                    lambda: scope.mark_publication_possible(envelope)
                ),
            ))
            guard()
            if not scope.publication_possible(envelope):
                raise HostPublicationUnconfirmed(
                    "native Conversation title publication is unconfirmed",
                )
            return result
        except NativeConversationTitleReplacementReported as error:
            guard()
            scope.record_replacement_reported(envelope, error)
            raise
        except NativeConversationTitleUnsupported:
            guard()
            if scope.publication_possible(envelope):
                raise HostPublicationUnconfirmed(
                    "native Conversation title publication is unconfirmed",
                ) from None
            return None
        except NativeConversationTitleFailure as error:
            guard()
            if error.code == "conversation-title-source-value-error":
                raise ValueError("conversation update is invalid") from None
            if error.code == "conversation-title-source-not-found":
                raise KeyError("conversation is unknown") from None
            if error.code == "conversation-title-source-conflict":
                from ecosystem.rumi_conversation_store_pack.runtime.store import (
                    ConversationConflict,
                )
                raise ConversationConflict("conversation revision is stale") from None
            raise RuntimeError("conversation update failed") from None
        except NativeConversationTitleUnconfirmed:
            raise HostPublicationUnconfirmed(
                "native Conversation title publication is unconfirmed",
            ) from None
        finally:
            scope_active = False

    conversation_pack = "rumi_conversation_store_pack"
    conversation_contract = "tobkiri.resource.conversation.v1"
    conversation_operation = "rumi_conversation_store_pack.conversation-resource"
    conversation_function = "rumi_conversation_store_pack.conversation-store.resource"
    native_conversation_get_edges: dict[
        str, tuple[ConversationGetCaller, _CapturedPlanEdge]
    ] = {}
    if native_conversation_get_reader is not None:
        conversation_callers: dict[str, tuple[ConversationGetCaller, str | None]] = {
            "shell.tauri.default": ("shell", None),
            "rumi_turn_runtime_pack.turn-runtime.saved": (
                "saved-turn", "rumi_turn_runtime_pack",
            ),
            "tobkiri_conversation_orchestration_pack.saved": (
                "saved-orchestration", "tobkiri_conversation_orchestration_pack",
            ),
        }
        for function_id, (caller, pack_id) in conversation_callers.items():
            caller_principals = (
                shell_principal_ids
                if pack_id is None
                else {
                    principal_id for principal_id, pack in pack_by_principal.items()
                    if pack == pack_id
                }
            )
            matching = tuple(
                edge for edge in captured_edges
                if edge.caller.function_id == function_id
                and edge.caller.principal_id in caller_principals
                and edge.resolved_binding.artifact.pack_id == conversation_pack
                and edge.resolved_binding.operation.contract_id == conversation_contract
                and edge.resolved_binding.operation.operation_id
                == conversation_operation
                and edge.resolved_binding.operation.effect_class
                is EffectClass.PRIVILEGED
                and is_exact_original_python_edge(edge, conversation_function)
            )
            if len(matching) == 1:
                edge = matching[0]
                native_conversation_get_edges[edge.caller.principal_id] = caller, edge

    def is_native_conversation_read_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        route = native_conversation_get_edges.get(context.caller_principal.value)
        runtime = native_provider_runtime
        if (
            runtime is None or route is None
            or payload.get("profile_id") != context.profile_id
        ):
            return False
        fields = set(payload) - {"_session_id"}
        if payload.get("operation") == "list":
            http_scope = current_provider_prepare_http_scope()
            return (
                native_conversation_list_supported
                and route[0] == "shell"
                and fields == {"profile_id", "operation"}
                and http_scope is not None
                and http_scope[0] == runtime[0]
                and parent_invocation_scopes.lookup(context.caller_session_id) is None
            )
        identifier = payload.get("conversation_id")
        return (
            payload.get("operation") == "get"
            and fields == {"profile_id", "operation", "conversation_id"}
            and isinstance(identifier, str)
            and bool(identifier)
            and len(identifier) <= CONVERSATION_GET_MAX_ID_CHARS
        )

    def wrap_native_conversation_read(
        contribution: HostProviderContributionV4,
        reader: Callable[
            [NativeConversationGetRequest | NativeConversationListRequest],
            Mapping[str, Any],
        ],
    ) -> HostProviderContributionV4:
        """Read through the Launcher while the original exact Broker edge is live."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Conversation read context is unavailable")
            envelope = invocation.envelope
            context = envelope.context
            if not is_native_conversation_read_route(context, payload):
                return contribution.invoke(operation_id, payload, invocation)
            caller, edge = native_conversation_get_edges[context.caller_principal.value]
            parent = invocation.parent_invocation
            parent_envelope = parent.envelope if parent is not None else None
            pinned_runtime = native_provider_runtime
            listing = payload["operation"] == "list"
            presentation_scope = (
                current_conversation_read_http_scope("list" if listing else "get")
                if caller == "shell" else None
            )
            require_http_capture = listing or presentation_scope is not None
            http_scope = (
                current_provider_prepare_http_scope() if require_http_capture else None
            )
            if (
                pinned_runtime is None
                or operation_id != conversation_operation
                or envelope.contract_id != conversation_contract
                or envelope.target_principal != edge.resolved_binding.principal_ref
                or payload is not envelope.payload
                or (parent is None) != (caller == "shell")
                or (
                    require_http_capture
                    and (http_scope is None or http_scope[0] != pinned_runtime[0])
                )
                or (
                    parent_envelope is not None
                    and parent_envelope.target_principal != context.caller_principal
                )
            ):
                raise AuthorityDenied("native Conversation read lineage changed")

            def guard() -> None:
                invocation.assert_current()
                retained = parent_invocation_scopes.lookup(context.caller_session_id)
                retained_envelope = retained.envelope if retained is not None else None
                if (
                    native_provider_runtime is not pinned_runtime
                    or retained_envelope is not parent_envelope
                    or (
                        require_http_capture
                        and current_provider_prepare_http_scope() is not http_scope
                    )
                    or (
                        presentation_scope is not None
                        and current_conversation_read_http_scope(
                            "list" if listing else "get",
                        ) is not presentation_scope
                    )
                ):
                    raise AuthorityDenied("native Conversation read capture changed")
                pinned_runtime[1]()
                if http_scope is not None:
                    http_scope[1]()
                production_admission.native_resources(envelope.resource_reservation_id)

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < CONVERSATION_GET_MINIMUM_MEMORY:
                return legacy_read()
            receive_presentation = (
                presentation_scope.receive if presentation_scope is not None else None
            )
            try:
                if listing:
                    result = reader(NativeConversationListRequest(
                        context=context,
                        runtime_instance=pinned_runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        receive_presentation=receive_presentation,
                    ))
                else:
                    borrow = NativeConversationGetRequest(
                        context=context,
                        runtime_instance=pinned_runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        caller=caller,
                        conversation_id=payload["conversation_id"],
                        receive_presentation=receive_presentation,
                    )
                    linked_read = (
                        _LINKED_PARENT_READ.get()
                        if linked_parent_reads and caller == "saved-orchestration"
                        else None
                    )
                    result = (
                        reader(borrow) if linked_read is None
                        else linked_read.read(parent_envelope, borrow, reader)
                    )
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            except NativeConversationGetFailure as error:
                guard()
                if error.code == "not-found":
                    raise KeyError("conversation is unavailable") from None
                if error.code == "invalid":
                    raise ValueError(
                        "conversation store is invalid" if listing
                        else "conversation or message identifier is invalid",
                    ) from None
                if error.code == "denied":
                    raise PermissionError(
                        "conversation read operation is denied",
                    ) from None
                raise
            guard()
            return result

        return replace(contribution, invoke=invoke)

    def matches_captured_edge(
        envelope: RequestEnvelope, edge: _CapturedPlanEdge,
    ) -> bool:
        return (
            envelope.context.caller_principal.value == edge.caller.principal_id
            and envelope.target_principal == edge.resolved_binding.principal_ref
            and (envelope.contract_id, envelope.operation_id) == edge.binding_key[1:]
        )

    def matches_reviewer_capabilities_root(
        envelope: RequestEnvelope, parent: CapturedInvocationScopeV4 | None,
    ) -> bool:
        return (
            reviewer_capabilities_edge is not None
            and parent is None
            and matches_captured_edge(envelope, reviewer_capabilities_edge)
            and envelope.contract_version == "1.0.0"
            and envelope.idempotency_key is None
            and envelope.context.profile_id == profile_id
            and envelope.target_domain.value == reviewer_capabilities_domain
            and envelope.context.target_domain_id == reviewer_capabilities_domain
        )

    def captures_reviewer_capabilities_settings(invocation: Any) -> bool:
        return (
            (reviewer_settings_captured or reviewer_quote_result_captured)
            and type(invocation) is _HostInvocation
            and matches_reviewer_capabilities_root(
                invocation.envelope, invocation.parent_invocation,
            )
        )

    def gateway_health_lineage(
        context: RequestContext,
        parent: CapturedInvocationScopeV4 | None,
        operation_id: str,
    ) -> tuple[
        ModelResolveRole, bool, _CapturedPlanEdge, tuple[RequestEnvelope, ...],
    ] | None:
        for role, side_chat, edge, parents in gateway_health_routes.get(
            (context.caller_principal.value, operation_id), (),
        ):
            ancestors = match_captured_ancestors(parent, parents)
            if ancestors is None:
                continue
            if not matches_gateway_health_delivery(role, ancestors[0]):
                continue
            if side_chat and not is_original_side_chat_send(
                ancestors[-2], ancestors[-1], context.profile_id,
            ):
                continue
            return role, side_chat, edge, ancestors
        return None

    def matches_gateway_health_delivery(role: ModelResolveRole, gateway: RequestEnvelope) -> bool:
        return (
            role not in ("quote-generate", "quote-stream")
            or gateway_projection_role("quote-generate", gateway.payload) == role
        )

    def reviewer_health_lineage(
        context: RequestContext,
        parent: CapturedInvocationScopeV4,
        operation_id: str,
    ) -> tuple[
        ReviewerHealthRole, _CapturedPlanEdge, ReviewerDispatchIdentity,
        tuple[RequestEnvelope, RequestEnvelope],
    ] | None:
        if reviewer_dispatches is None or reviewer_saved_complete is None:
            return None
        gateway = parent.envelope
        pair = (gateway.contract_id, gateway.operation_id)
        route = reviewer_health_routes.get(pair)
        if route is None:
            return None
        role, gateway_edge, health = route
        identity = reviewer_dispatches.lookup(gateway.context.caller_session_id)
        if (
            identity is None or parent.parent is not identity.parent_scope
            or parent_invocation_scopes.lookup(identity.resolved_session_id)
            is not identity.parent_scope
            or not identity.matches_gateway(gateway)
            or not matches_captured_edge(gateway, gateway_edge)
            or context.caller_principal.value != health.caller.principal_id
            or operation_id != health.binding_key[2]
        ):
            return None
        saved = identity.parent_scope.envelope
        requirements = gateway.payload.get("requirements")
        if (
            not matches_captured_edge(saved, reviewer_saved_complete)
            or saved.context.profile_id != context.profile_id
            or gateway.context.profile_id != context.profile_id
            or not isinstance(requirements, Mapping)
            or requirements.get("request_surface") != REVIEW_SURFACE
            or requirements.get("tool_calling") is not False
            or (pair == GENERATE_TARGET and gateway.payload.get("allow_failover") is not False)
            or (pair == QUOTE_TARGET
                and gateway_projection_role("quote-generate", gateway.payload) != "quote-generate")
        ):
            return None
        return role, health, identity, (gateway, saved)

    def conversation_health_lineage(
        context: RequestContext,
        parent: CapturedInvocationScopeV4 | None,
        operation_id: str,
    ) -> tuple[_CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        edge = conversation_health_edge
        if (
            edge is None or conversation_complete_route is None
            or context.caller_principal.value != edge.caller.principal_id
            or operation_id != edge.binding_key[2]
        ):
            return None
        complete, gateway = conversation_complete_route
        ancestors = match_captured_ancestors(parent, (gateway, complete))
        if ancestors is None or any(item.context.profile_id != context.profile_id for item in ancestors):
            return None
        return edge, ancestors

    def workflow_snapshot_lineage(
        context: RequestContext,
        parent: CapturedInvocationScopeV4 | None,
        operation_id: str,
    ) -> tuple[
        WorkflowProviderSnapshotRole | WorkflowProviderHealthRole, _CapturedPlanEdge,
        WorkflowSnapshotEntry, tuple[RequestEnvelope, ...],
    ] | None:
        for role, edge, parents in workflow_snapshot_routes.get(
            context.caller_principal.value, (),
        ):
            if operation_id != edge.binding_key[2]:
                continue
            for entry, root in workflow_snapshot_entries.items():
                ancestors = match_captured_ancestors(parent, (*parents, root))
                if ancestors is not None:
                    return role, edge, entry, ancestors
        return None

    def native_provider_snapshot_source(
        context: RequestContext,
        payload: Mapping[str, Any],
        operation_id: str,
    ) -> tuple[
        ProviderSnapshotRole, _CapturedPlanEdge, CapturedInvocationScopeV4 | None,
        WorkflowSnapshotEntry | None,
    ] | None:
        if native_provider_runtime is None or (
            set(payload) - {"profile_id", "_session_id"}
            or payload.get("profile_id", context.profile_id) != context.profile_id
        ):
            return None
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if operation_id == _MODEL_PROVIDER_OPERATION:
            projected = projected_snapshot_routes.get(context.caller_principal.value)
            if projected is None:
                return None
            projected_role, projected_edge, parent_edge = projected
            if parent_edge is None:
                return (projected_role, projected_edge, None, None) if parent is None else None
            if (
                parent is not None and parent.parent is None
                and parent.envelope.context.profile_id == context.profile_id
                and parent.envelope.target_principal == context.caller_principal
                and matches_captured_edge(parent.envelope, parent_edge)
            ):
                return projected_role, projected_edge, parent, None
            return None

        if parent is None:
            return None
        caller = parent.envelope
        if (
            caller.target_principal != context.caller_principal
            or caller.context.profile_id != context.profile_id
        ):
            return None
        if not payload:
            health = gateway_health_lineage(context, parent, operation_id)
            if health is not None:
                health_role, side_chat, health_edge, _ = health
                return GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, health_role], health_edge, parent, None
            conversation_health = conversation_health_lineage(context, parent, operation_id)
            if conversation_health is not None:
                return CONVERSATION_COMPLETE_HEALTH_ROLE, conversation_health[0], parent, None
            reviewer_health = reviewer_health_lineage(context, parent, operation_id)
            if reviewer_health is not None:
                reviewer_role, reviewer_edge, _, _ = reviewer_health
                return reviewer_role, reviewer_edge, parent, None

        for role, side_chat, edge, parents in gateway_snapshot_routes.get(
            (context.caller_principal.value, operation_id), (),
        ):
            ancestors = match_captured_ancestors(parent, parents)
            if ancestors is None:
                continue
            if role in ("quote-generate", "quote-stream") and (
                gateway_projection_role("quote-generate", caller.payload) != role
            ):
                continue
            if side_chat and not is_original_side_chat_send(
                ancestors[-2], ancestors[-1], context.profile_id,
            ):
                continue
            return GATEWAY_PROVIDER_SNAPSHOT_ROLES[side_chat, role], edge, parent, None

        workflow = workflow_snapshot_lineage(context, parent, operation_id)
        if workflow is not None:
            workflow_role, workflow_edge, entry, _ = workflow
            if not payload or workflow_role not in WORKFLOW_PROVIDER_HEALTH_ROLES.values():
                return workflow_role, workflow_edge, parent, entry

        route = saved_local_chat_lineage(caller.context, caller.payload, parent.parent)
        if (
            route is not None and operation_id == route.registry.binding_key[2]
            and matches_captured_edge(caller, route.adapter)
        ):
            return route.role, route.registry, parent, None
        return None

    def native_model_access_snapshot_source(
        context: RequestContext,
        payload: Mapping[str, Any],
        operation_id: str,
    ) -> tuple[ModelAccessProviderSnapshotRole, _CapturedPlanEdge] | None:
        source = model_access_snapshot_routes.get(operation_id)
        if source is None or native_provider_runtime is None:
            return None
        role, edge = source
        required = {"profile_id", "provider_instance_id"}
        allowed = required | ({"discovery_filters"} if role == "model-access-catalog" else set())
        connection_id = payload.get("provider_instance_id")
        if (
            context.caller_principal.value != edge.caller.principal_id
            or parent_invocation_scopes.lookup(context.caller_session_id) is not None
            or payload.get("profile_id") != context.profile_id
            or not required <= payload.keys() <= allowed
            or not isinstance(connection_id, str) or not connection_id.strip()
        ):
            return None
        return source

    def borrow_native_provider_snapshot(
        invocation: _HostInvocation,
        role: ProviderSnapshotRole,
        edge: _CapturedPlanEdge,
        parent: CapturedInvocationScopeV4 | None,
        workflow_entry: WorkflowSnapshotEntry | None = None,
        *,
        model_access_projection: Mapping[str, Any] | None = None,
    ) -> tuple[Mapping[str, Any] | None, Callable[[], None]]:
        envelope = invocation.envelope
        context = envelope.context
        pinned = native_provider_runtime
        if (
            native_provider_snapshot_reader is None or pinned is None
            or not matches_captured_edge(envelope, edge)
            or invocation.parent_invocation is not parent
            or (parent is not None and (
                envelope.lease.token == parent.envelope.lease.token
                or envelope.resource_reservation_id == parent.envelope.resource_reservation_id
                or envelope.deadline_monotonic > parent.envelope.deadline_monotonic
            ))
        ):
            raise AuthorityDenied("native Provider snapshot lineage changed")

        ancestors = None
        health_role = None
        reviewer_identity = None
        if role in GATEWAY_PROVIDER_HEALTH_ROLES.values():
            health = gateway_health_lineage(context, parent, envelope.operation_id)
            if health is None or envelope.payload:
                raise AuthorityDenied("native Provider health lineage changed")
            health_role, side_chat, health_edge, ancestors = health
            if role != GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, health_role] or edge is not health_edge:
                raise AuthorityDenied("native Provider health lineage changed")
        elif role in WORKFLOW_PROVIDER_HEALTH_ROLES.values():
            workflow = workflow_snapshot_lineage(context, parent, envelope.operation_id)
            if workflow is None or envelope.payload:
                raise AuthorityDenied("native Workflow health lineage changed")
            workflow_role, workflow_edge, entry, ancestors = workflow
            if (
                role != workflow_role or edge is not workflow_edge or workflow_entry != entry
                or any(item.context.profile_id != context.profile_id for item in ancestors)
            ):
                raise AuthorityDenied("native Workflow health lineage changed")
        elif role == CONVERSATION_COMPLETE_HEALTH_ROLE:
            conversation_health = conversation_health_lineage(
                context, parent, envelope.operation_id,
            )
            if (
                conversation_health is None or conversation_health[0] is not edge
                or envelope.payload or workflow_entry is not None
            ):
                raise AuthorityDenied("native Conversation health lineage changed")
            _, ancestors = conversation_health
        elif role in REVIEWER_HEALTH_ROLES:
            reviewer_health = (
                reviewer_health_lineage(context, parent, envelope.operation_id)
                if parent is not None else None
            )
            if reviewer_health is None or envelope.payload or workflow_entry is not None:
                raise AuthorityDenied("native reviewer health lineage changed")
            reviewer_role, reviewer_edge, reviewer_identity, ancestors = reviewer_health
            if reviewer_role != role or reviewer_edge is not edge:
                raise AuthorityDenied("native reviewer health lineage changed")

        if ancestors is not None:
            chain = (envelope, *ancestors)
            if (
                len({item.lease.token for item in chain}) != len(chain)
                or any(
                    envelope.resource_reservation_id == ancestor.resource_reservation_id
                    for ancestor in ancestors
                )
                or any(
                    child.deadline_monotonic > ancestor.deadline_monotonic
                    for child, ancestor in zip(chain, ancestors)
                )
            ):
                raise AuthorityDenied("native Provider health lineage changed")

        def guard() -> None:
            invocation.assert_current()
            if reviewer_identity is not None:
                session_id = reviewer_identity.resolved_session_id
                if (
                    reviewer_dispatches is None
                    or reviewer_dispatches.lookup(session_id) is not reviewer_identity
                    or parent_invocation_scopes.lookup(session_id)
                    is not reviewer_identity.parent_scope
                ):
                    raise AuthorityDenied("native reviewer health dispatch changed")
                reviewer_identity.parent_scope.assert_current()
            elif ancestors is not None:
                require_retained_ancestors(envelope, ancestors)
                if health_role is not None and not matches_gateway_health_delivery(
                    health_role, ancestors[0],
                ):
                    raise AuthorityDenied("native Provider health delivery changed")
                if role == CONVERSATION_COMPLETE_HEALTH_ROLE and (
                    conversation_complete_route is None
                    or resolve_bridge_outer(ancestors[-1]) is not conversation_complete_route[0]
                ):
                    raise AuthorityDenied("native Conversation health parent changed")
            if (
                native_provider_runtime is not pinned
                or parent_invocation_scopes.lookup(context.caller_session_id) is not parent
            ):
                raise AuthorityDenied("native Provider snapshot capture changed")
            pinned[1]()
            production_admission.native_resources(envelope.resource_reservation_id)

        guard()
        resources = production_admission.native_resources(envelope.resource_reservation_id)
        if resources.memory_bytes < PROVIDER_SNAPSHOT_MINIMUM_MEMORY:
            return None, guard
        try:
            result = native_provider_snapshot_reader(NativeProviderSnapshotRequest(
                context=context,
                runtime_instance=pinned[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=guard,
                role=role,
                workflow_entry=workflow_entry,
                model_access_projection=model_access_projection,
            ))
        except (NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead):
            result = None
        guard()
        return result, guard

    def wrap_native_provider_snapshot(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        """Use Wasm for independently admitted Registry reads."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Provider snapshot context is unavailable")
            envelope = invocation.envelope
            context = envelope.context
            source = native_provider_snapshot_source(context, payload, operation_id)
            if source is None:
                return contribution.invoke(operation_id, payload, invocation)
            role, edge, parent, workflow_entry = source
            if envelope.operation_id != operation_id or payload is not envelope.payload:
                raise AuthorityDenied("native Provider snapshot lineage changed")
            result, guard = borrow_native_provider_snapshot(
                invocation, role, edge, parent, workflow_entry,
            )
            if result is not None:
                return result
            result = contribution.invoke(operation_id, payload, invocation)
            guard()
            return result

        return replace(contribution, invoke=invoke)

    signed_saved_parents = tuple(
        edge for edge in captured_edges
        if ordinary_turn_edge is not None
        and edge.target == ordinary_turn_edge.target
        and edge.binding_key[1:] == ordinary_turn_edge.binding_key[1:]
    )

    def native_saved_parent(context: RequestContext) -> CapturedInvocationScopeV4:
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if parent is None or not any(
            matches_captured_edge(parent.envelope, edge) for edge in signed_saved_parents
        ):
            raise AuthorityDenied("native Saved Orchestration parent is unavailable")
        return parent

    def assert_original_saved_provider_current(provider_id: str | None) -> None:
        if provider_id is None or authority_store.is_revoked("provider_authority", provider_id):
            raise AuthorityDenied("original Saved Orchestration Provider was revoked")

    def assert_original_conversation_provider_current() -> None:
        if native_conversation_original_provider is None or authority_store.is_revoked(
            "provider_authority", native_conversation_original_provider,
        ):
            raise AuthorityDenied("original Conversation Provider was revoked")

    def assert_original_workflow_messages_provider_current() -> None:
        if native_workflow_messages_original_provider is None or authority_store.is_revoked(
            "provider_authority", native_workflow_messages_original_provider,
        ):
            raise AuthorityDenied("original Workflow messages Provider was revoked")

    def capture_current_native_workflow_messages(
        envelope: RequestEnvelope,
    ) -> Callable[[], None]:
        launcher_runtime = native_provider_runtime
        edge, native = native_workflow_messages_edge, native_workflow_messages
        scope = capture_invocation_scope(envelope)
        parent = scope.parent
        if (
            launcher_runtime is None or edge is None or native is None or parent is None
            or workflow_assembly is None
            or not matches_captured_edge(envelope, edge)
            or not native.matches(envelope.context, edge.resolved_binding)
            or workflow_assembly.binding.principal_ref != native.caller_principal
            or (
                parent.envelope.contract_id,
                parent.envelope.operation_id,
                parent.envelope.target_principal.value,
            ) not in workflow_assembly.admitted_invocations
            or envelope.lease.token == parent.envelope.lease.token
            or envelope.resource_reservation_id == parent.envelope.resource_reservation_id
            or envelope.deadline_monotonic > parent.envelope.deadline_monotonic
        ):
            raise AuthorityDenied("native Workflow messages captured scope changed")

        def guard() -> None:
            if (
                native_provider_runtime is not launcher_runtime
                or parent_invocation_scopes.lookup(envelope.context.caller_session_id) is not parent
            ):
                raise AuthorityDenied("native Workflow messages Launcher capture changed")
            scope.assert_current()
            assert_original_workflow_messages_provider_current()
            launcher_runtime[1]()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            if resources.memory_bytes < NativeWorkflowMessagesBackend.memory_reservation_bytes:
                raise AuthorityDenied("native Workflow messages capacity is unavailable")

        return guard

    def execute_native_workflow_messages(
        envelope: RequestEnvelope, guard: Callable[[], None],
    ) -> dict[str, Any]:
        launcher_runtime = native_provider_runtime
        if native_workflow_messages_port is None or launcher_runtime is None:
            raise AuthorityDenied("native Workflow messages Launcher is unavailable")
        _, invoke = native_workflow_messages_port
        return invoke(NativeWorkflowMessagesRequest(
            context=envelope.context,
            runtime_instance=launcher_runtime[0],
            deadline_monotonic=envelope.deadline_monotonic,
            assert_current=guard,
            input=envelope.payload,
        ))

    def require_native_conversation_gateway() -> None:
        gateway = native_conversation_gateway
        if gateway is None or gateway.binding_key not in approved_host_binding_keys:
            raise AuthorityDenied("native Conversation Gateway is unavailable")
        provider, grant = profile_edge_authority_records[gateway.binding_key]
        if (
            grant is None
            or authority_store.is_revoked("provider_authority", provider.record_id)
            or authority_store.is_revoked("grant", grant.grant_id)
        ):
            raise AuthorityDenied("native Conversation Gateway authority was revoked")
        authority_target_domain(gateway.resolved_binding)
        backend_registry.select(gateway.resolved_binding)

    def capture_current_native_conversation(
        envelope: RequestEnvelope,
    ) -> Callable[[], None]:
        scope = capture_invocation_scope(envelope)
        if (
            scope.parent is not None
            or resolve_bridge_outer(envelope) is not native_conversation_edge
        ):
            raise AuthorityDenied("native Conversation captured scope changed")

        def guard() -> None:
            scope.assert_current()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < CONVERSATION_COMPLETE_MINIMUM_MEMORY:
                raise AuthorityDenied("native Conversation capacity is unavailable")

        guard()
        require_native_conversation_gateway()
        return guard

    def execute_native_conversation(
        envelope: RequestEnvelope, guard: Callable[[], None],
    ) -> dict[str, Any]:
        launcher_runtime = native_provider_runtime
        if native_conversation_port is None or launcher_runtime is None:
            raise AuthorityDenied("native Conversation Launcher is unavailable")
        _, invoke = native_conversation_port

        def execute(
            phase: ConversationCompletePhase,
            payload: Mapping[str, Any],
            assert_current: Callable[[], None],
        ) -> dict[str, Any]:
            return invoke(NativeConversationCompleteRequest(
                context=envelope.context,
                runtime_instance=launcher_runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=assert_current,
                phase=phase,
                input=payload,
            ))

        owner_principal, owner_session = presentation_owner_for(envelope)
        cancellation = cancellation_handles.bind(
            group=("defaultspack", "conversation.complete"),
            role="execute",
            envelope=envelope,
            owner_principal=owner_principal,
            owner_session=owner_session,
            guard=guard,
        )
        with cancellation.track(envelope.context.request_id):
            proof = nested_cancellation_proof_for(envelope, owner_principal, owner_session)
            if proof is None:
                raise AuthorityDenied("native Conversation cancellation proof is unavailable")
            return run_conversation_complete(
                envelope,
                capture_invocation_scope(envelope).public_payload(),
                execute,
                capability_bridge,
                proof,
                guard,
            )

    def assert_native_nested_wasm_authority_current(native: NativeWasmBinding) -> None:
        authority = native_nested_wasm_authorities.get(native.domain_id)
        if authority is None:
            raise AuthorityDenied("native nested Wasm original authority is unavailable")
        provider_id, grant_id = authority
        if (
            authority_store.is_revoked("provider_authority", provider_id)
            or authority_store.is_revoked("grant", grant_id)
        ):
            raise AuthorityDenied("native nested Wasm original authority was revoked")

    def capture_current_native_nested_wasm(
        envelope: RequestEnvelope, edge: _CapturedPlanEdge, call: _CapturedPlanEdge,
    ) -> Callable[[], None]:
        native = native_nested_wasm_bindings.get(edge.key)
        launcher_runtime = native_provider_runtime
        scope = capture_invocation_scope(envelope)
        if (
            native is None
            or launcher_runtime is None
            or resolve_bridge_outer(envelope) is not edge
            or call not in bridge_targets[edge.key]
            or not native.matches(envelope.context, edge.resolved_binding)
            or call.binding_key not in approved_host_binding_keys
        ):
            raise AuthorityDenied("native nested Wasm captured scope changed")

        def guard() -> None:
            if native_provider_runtime is not launcher_runtime:
                raise AuthorityDenied("native nested Wasm Launcher capture changed")
            scope.assert_current()
            assert_native_nested_wasm_authority_current(native)
            provider, grant = profile_edge_authority_records[call.binding_key]
            if (
                grant is None
                or authority_store.is_revoked("provider_authority", provider.record_id)
                or authority_store.is_revoked("grant", grant.grant_id)
            ):
                raise AuthorityDenied("native nested Wasm child authority was revoked")
            launcher_runtime[1]()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            if resources.memory_bytes < native.backend.memory_reservation_bytes:
                raise AuthorityDenied("native nested Wasm capacity is unavailable")

        return guard

    def execute_native_mcp_gateway(
        envelope: RequestEnvelope, edge: _CapturedPlanEdge, call: _CapturedPlanEdge,
        guard: Callable[[], None],
    ) -> dict[str, Any]:
        from ..native_provider_prepare_ipc import McpGatewayPhase, NativeMcpGatewayRequest

        launcher_runtime = native_provider_runtime
        if native_mcp_gateway_port is None or launcher_runtime is None:
            raise AuthorityDenied("native MCP Gateway Launcher is unavailable")
        _, invoke = native_mcp_gateway_port

        def execute(phase: McpGatewayPhase, payload: Mapping[str, Any]) -> dict[str, Any]:
            return invoke(NativeMcpGatewayRequest(
                context=envelope.context,
                runtime_instance=launcher_runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=guard,
                phase=phase,
                input=payload,
            ))

        owner = presentation_owner_for(envelope)
        cancellation = cancellation_handles.bind(
            group=(MCP_GATEWAY_PACK, MCP_GATEWAY_OPERATION[1]),
            role="execute",
            envelope=envelope,
            owner_principal=owner[0],
            owner_session=owner[1],
            guard=guard,
        )
        with cancellation.track(envelope.context.request_id):
            proof = nested_cancellation_proof_for(envelope, *owner)
            if proof is None:
                raise AuthorityDenied("native MCP Gateway cancellation proof is unavailable")

            def call_host(request: Mapping[str, Any]) -> dict[str, Any]:
                runtime.composition.catalog.validate_input(call.resolved_binding, request)
                outcome = invoke_bridge_provider(
                    envelope, edge, call, request, parent_cancellation_proof=proof,
                )
                if len(canonical_json(outcome)) > MCP_HOST_OUTCOME_LIMIT:
                    return _provider_unavailable_bridge_result()
                return outcome

            return run_mcp_gateway(
                capture_invocation_scope(envelope).public_payload(), execute, call_host, guard,
            )

    def execute_native_media_inspect(
        envelope: RequestEnvelope, edge: _CapturedPlanEdge, read: _CapturedPlanEdge,
        guard: Callable[[], None],
    ) -> dict[str, Any]:
        from ecosystem.rumi_workspace_mount_pack.runtime.mounts import (
            capture_selected_workspace_binding,
        )
        from ..native_provider_prepare_ipc import MediaInspectPhase, NativeMediaInspectRequest

        launcher_runtime = native_provider_runtime
        if native_media_inspect_port is None or launcher_runtime is None:
            raise AuthorityDenied("native Media Inspect Launcher is unavailable")
        _, invoke = native_media_inspect_port
        payload = capture_invocation_scope(envelope).public_payload()

        def selected_workspace() -> Mapping[str, Any]:
            return capture_selected_workspace_binding(
                envelope.context.profile_id, user_data_root=authority_user_data,
            )

        workspace = selected_workspace()

        def assert_workspace_current() -> None:
            # Wasm IPC and the File broker check their own invocation leases.
            # Compare the independent Workspace selection here.
            if selected_workspace() != workspace:
                raise AuthorityDenied("native Media Inspect selected Workspace changed")

        def execute(phase: MediaInspectPhase, document: bytes) -> str:
            return invoke(NativeMediaInspectRequest(
                context=envelope.context,
                runtime_instance=launcher_runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=guard,
                phase=phase,
                input=document,
                workspace=workspace,
            ))

        owner = presentation_owner_for(envelope)
        cancellation = cancellation_handles.bind(
            group=(MEDIA_PACK, MEDIA_OPERATION[1]),
            role="execute",
            envelope=envelope,
            owner_principal=owner[0],
            owner_session=owner[1],
            guard=guard,
        )
        with cancellation.track(envelope.context.request_id):
            proof = nested_cancellation_proof_for(envelope, *owner)
            if proof is None:
                raise AuthorityDenied("native Media Inspect cancellation proof is unavailable")

            def read_file(
                request: Mapping[str, Any],
                encode_projection: Callable[[Mapping[str, Any]], bytes],
            ) -> bytes:
                runtime.composition.catalog.validate_input(read.resolved_binding, request)
                outcome = invoke_bridge_provider(
                    envelope, edge, read, request,
                    parent_cancellation_proof=proof,
                    result_document_encoder=encode_projection,
                    timeout_ms=max(
                        1, int((envelope.deadline_monotonic - time.monotonic()) * 1000),
                    ),
                )
                document = outcome.get("value")
                if outcome.get("status") != "ok" or not isinstance(document, bytes):
                    raise PermissionError("native Media Inspect File request was unavailable")
                return document

            return run_media_inspect(
                payload, workspace, envelope.context.profile_id, execute, read_file,
                assert_workspace_current,
            )

    def selected_native_saved_authority(
        context: RequestContext, target: OpaqueAuthorityRef,
    ) -> NativeWasmBinding | None:
        edge = calendar_orchestration_edge
        if (
            native_calendar_saved_executions
            and edge is not None
            and context.caller_principal.value == edge.caller.principal_id
            and target == edge.resolved_binding.principal_ref
        ):
            calendar = selected_calendar_orchestration(context.caller_session_id)
            if calendar is not None:
                caller = calendar.start.route.caller
                calendar_native = native_calendar_saved_executions[caller]
                if not calendar_native.matches(context, edge.resolved_binding):
                    raise AuthorityDenied(
                        "native Calendar orchestration authority changed",
                    )
                assert_original_saved_provider_current(
                    native_calendar_saved_original_provider,
                )
                return calendar_native
        if any(
            context.target_domain_id == native.domain_id
            or context.target_backend_digest == native.backend_digest
            for native in native_calendar_saved_executions.values()
        ):
            raise AuthorityDenied("native Calendar orchestration authority changed")
        native = native_saved_execution
        if native is None:
            return None
        exact_edge = (
            context.caller_principal == native.caller_principal
            and target == native.binding.principal_ref
        )
        if exact_edge:
            assert_original_saved_provider_current(native_saved_original_provider)
            native_saved_parent(context).assert_current()
            return native
        if (
            context.target_domain_id == native.domain_id
            or context.target_backend_digest == native.backend_digest
        ):
            raise AuthorityDenied("native Saved Orchestration authority identity changed")
        return None

    def selected_native_wasm_binding(
        context: RequestContext, binding: ResolvedOperationBinding,
    ) -> NativeWasmBinding | None:
        native = selected_native_authority(context, binding.principal_ref)
        if native is not None and binding != native.binding:
            raise AuthorityDenied("native Wasm signed binding changed")
        return native

    def selected_native_authority(
        context: RequestContext, target: OpaqueAuthorityRef,
    ) -> NativeWasmBinding | None:
        saved = selected_native_saved_authority(context, target)
        if saved is not None:
            return saved
        for nested in native_nested_wasm_bindings.values():
            if context.caller_principal == nested.caller_principal and target == (
                nested.binding.principal_ref
            ):
                if not nested.matches(context, nested.binding):
                    raise AuthorityDenied("native nested Wasm authority identity changed")
                assert_native_nested_wasm_authority_current(nested)
                return nested
            if (
                context.target_domain_id == nested.domain_id
                or context.target_backend_digest == nested.backend_digest
            ):
                raise AuthorityDenied("native nested Wasm authority identity changed")
        native = native_conversation
        if native is not None:
            if context.caller_principal == native.caller_principal and target == (
                native.binding.principal_ref
            ):
                assert_original_conversation_provider_current()
                return native
            if (
                context.target_domain_id == native.domain_id
                or context.target_backend_digest == native.backend_digest
            ):
                raise AuthorityDenied("native Conversation authority identity changed")
        messages = native_workflow_messages
        if messages is not None:
            if (
                context.caller_principal == messages.caller_principal
                and target == messages.binding.principal_ref
            ):
                if not messages.matches(context, messages.binding):
                    raise AuthorityDenied("native Workflow messages authority identity changed")
                assert_original_workflow_messages_provider_current()
                return messages
            if (
                context.target_domain_id == messages.domain_id
                or context.target_backend_digest == messages.backend_digest
            ):
                raise AuthorityDenied("native Workflow messages authority identity changed")
        for edge_key, shell_policy in native_shell_policy_bindings.items():
            if (
                context.caller_principal == shell_policy.caller_principal
                and target == shell_policy.binding.principal_ref
            ):
                if not shell_policy.matches(context, shell_policy.binding):
                    raise AuthorityDenied("native Shell policy authority identity changed")
                assert_original_shell_policy_authority_current(shell_policy.domain_id)
                edge = native_shell_policy_edges.get(edge_key)
                if edge is None:
                    raise AuthorityDenied("native Shell policy signed edge is unavailable")
                native_shell_policy_parent(context, edge).assert_current()
                return shell_policy
        if any(
            context.target_domain_id == shell_policy.domain_id
            or context.target_backend_digest == shell_policy.backend_digest
            for shell_policy in native_shell_policy_bindings.values()
        ):
            raise AuthorityDenied("native Shell policy authority identity changed")
        for presentation in native_presentation_bindings.values():
            if (
                context.caller_principal == presentation.caller_principal
                and target == presentation.binding.principal_ref
            ):
                assert_original_presentation_provider_current(presentation.domain_id)
                native_presentation_parent(context, presentation.caller_principal).assert_current()
                return presentation
        if any(
            context.target_domain_id == native.domain_id
            or context.target_backend_digest == native.backend_digest
            for native in native_presentation_bindings.values()
        ):
            raise AuthorityDenied("native Application presentation authority changed")
        return None

    def selected_calendar_orchestration(
        session_id: str,
    ) -> _CalendarOrchestration | None:
        """Match a native claim to its exact live Calendar Adapter before dispatch."""
        start = calendar_turn_start.get()
        parent = parent_invocation_scopes.lookup(session_id)
        if (
            start is None
            or start.route is not calendar_orchestration_routes.get(start.route.caller)
            or start.route.caller not in native_calendar_saved_executions
            or parent is None or parent.envelope is not start.parent
        ):
            return None
        accepted_digest = start.claimed_input()
        if accepted_digest is None:
            return None
        ancestors = match_captured_ancestors(parent, start.route.edges[1:])
        if ancestors is None:
            raise AuthorityDenied("native Calendar orchestration ancestry changed")
        owner = presentation_owner_for(start.parent)
        proof = nested_cancellation_proof_for(start.parent, *owner)
        if proof is None or proof._envelope is not start.parent:
            raise AuthorityDenied("native Calendar orchestration tracking changed")
        assert_calendar_orchestration_tracking(start, proof, ancestors)
        if start.source_key is None:
            start.recheck_source()
        else:
            start.guard_liveness()
        return _CalendarOrchestration(start, ancestors, accepted_digest, proof)

    def assert_calendar_orchestration_tracking(
        start: _CalendarTurnStart,
        proof: NestedCancellationProof,
        ancestors: tuple[RequestEnvelope, ...],
    ) -> None:
        if proof._envelope is not start.parent:
            raise AuthorityDenied("native Calendar orchestration tracking changed")
        if start.route.caller == "calendar-status":
            # Status and its retained occurrence share the upstream cancellation Event.
            if (
                proof._calendar_execution_parent is not None
                or proof._calendar_execution_witness is not None
                or len(ancestors) < 2
                or start.parent.cancellation_requested
                is not ancestors[1].cancellation_requested
            ):
                raise AuthorityDenied("native Calendar status cancellation changed")
        elif proof._calendar_execution_parent is None:
            raise AuthorityDenied("native Calendar orchestration tracking changed")

    def recheck_calendar_orchestration_source(
        envelope: RequestEnvelope, caller: SavedOrchestrationCaller,
    ) -> None:
        if caller == "saved-turn":
            return
        selection = selected_calendar_orchestration(envelope.context.caller_session_id)
        if selection is None or selection.start.route.caller != caller:
            raise AuthorityDenied("native Calendar orchestration scope changed")
        if selection.start.source_key is not None:
            # These callbacks run between Launcher steps, before a Host effect.
            selection.start.recheck_source()

    def capture_current_native_saved(
        envelope: RequestEnvelope, *, caller: SavedOrchestrationCaller,
    ) -> Callable[[], None]:
        captured_runtime = native_provider_runtime
        scope = capture_invocation_scope(envelope)
        session_id = envelope.context.caller_session_id
        if caller != "saved-turn":
            selection = selected_calendar_orchestration(session_id)
            edge = calendar_orchestration_edge
            if (
                selection is None or selection.start.route.caller != caller
                or edge is None or scope.parent is None
            ):
                raise AuthorityDenied("native Calendar orchestration scope missing")
            start = selection.start
            parent = scope.parent
            owner = presentation_owner_for(envelope)
            proof = nested_cancellation_proof_for(envelope, *owner)
            if (
                canonical_digest(scope.public_payload()) != selection.accepted_digest
                or envelope.cancellation_requested
                is not start.parent.cancellation_requested
                or owner != presentation_owner_for(parent.envelope)
                or proof is not selection.proof
                or not start.claim_orchestration()
            ):
                raise AuthorityDenied("native Calendar orchestration input changed")
            assert_calendar_saved_job_chain(
                (envelope, *selection.ancestors), (edge, *start.route.edges[1:]),
            )
        else:
            selection = None
            edge = ordinary_orchestration_edge
            parent = native_saved_parent(envelope.context)
        if (
            captured_runtime is None
            or scope.parent is None
            or scope.parent.envelope is not parent.envelope
            or resolve_bridge_outer(envelope) is not edge
            or envelope.lease.token == parent.envelope.lease.token
            or envelope.resource_reservation_id == parent.envelope.resource_reservation_id
            or envelope.deadline_monotonic > parent.envelope.deadline_monotonic
        ):
            raise AuthorityDenied("native Saved Orchestration captured scope changed")

        def guard() -> None:
            if native_provider_runtime is not captured_runtime:
                raise AuthorityDenied("native Saved Orchestration capture changed")
            if selection is not None:
                current = selected_calendar_orchestration(session_id)
                if (
                    current is None or current.start is not selection.start
                    or current.proof is not selection.proof
                ):
                    raise AuthorityDenied("native Calendar orchestration scope changed")
                require_retained_ancestors(envelope, selection.ancestors)
            elif native_saved_parent(envelope.context).envelope is not parent.envelope:
                raise AuthorityDenied("native Saved Orchestration parent changed")
            scope.assert_current()
            captured_runtime[1]()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            if resources.memory_bytes < SAVED_ORCHESTRATION_MINIMUM_MEMORY:
                raise AuthorityDenied("native Saved Orchestration capacity is unavailable")

        return guard

    def execute_native_saved_step(
        envelope: RequestEnvelope,
        step_input: Mapping[str, Any],
        guard: Callable[[], None],
        step: Callable[[NativeSavedOrchestrationRequest], Mapping[str, Any]],
        *, caller: SavedOrchestrationCaller,
    ) -> Mapping[str, Any]:
        launcher_runtime = native_provider_runtime
        guard()
        if launcher_runtime is None:
            raise AuthorityDenied("native Saved Orchestration Launcher is unavailable")
        source = None
        if caller != "saved-turn":
            start = calendar_turn_start.get()
            if start is None or start.route.caller != caller:
                raise AuthorityDenied("native Calendar step scope changed")
            if start.source_key is not None:
                source = NativeCalendarSourceBinding(
                    key=start.source_key,
                    turn_id=start.turn_id,
                    source_digest=start.guard_liveness(),
                )
        return step(NativeSavedOrchestrationRequest(
            context=envelope.context,
            runtime_instance=launcher_runtime[0],
            deadline_monotonic=envelope.deadline_monotonic,
            assert_current=guard,
            input=step_input,
            caller=caller,
            calendar_source=source,
        ))

    @dataclass(frozen=True)
    class _SavedTurnRoute:
        caller: SavedTurnOrigin
        edge: _CapturedPlanEdge
        side_chat: _CapturedPlanEdge | None = None

        def is_reconcile(self) -> bool:
            return self.caller in {"saved-reconcile", "side-chat-reconcile"}

    @dataclass(frozen=True)
    class _SavedCompletionRoute:
        """The signed Turn, completion and nested Resource edges."""

        turn: _SavedTurnRoute
        completion: _CapturedPlanEdge
        resource: _CapturedPlanEdge

    saved_receipt_routes: dict[
        str, list[tuple[_SavedTurnRoute, _CapturedPlanEdge]]
    ] = {}
    saved_turn_routes: dict[str, list[_SavedTurnRoute]] = {}
    confirmation_routes: dict[str, list[_SavedCompletionRoute]] = {}
    completion_function = "rumi_conversation_store_pack.conversation-store.completion"
    completion_operation = (
        "tobkiri.action.conversation.completion.v1",
        "rumi_conversation_store_pack.conversation-completion",
    )

    def capture_saved_turn_route(route: _SavedTurnRoute) -> None:
        turn_principal = route.edge.target.principal_id
        if native_saved_turn_settlement_writer is not None:
            saved_turn_routes.setdefault(turn_principal, []).append(route)
        if native_saved_receipt_reader is not None:
            receipt = select_original_chat_edge(
                {turn_principal}, conversation_pack,
                conversation_contract, conversation_operation, conversation_function,
                EffectClass.PRIVILEGED,
            )
            if receipt is not None:
                saved_receipt_routes.setdefault(turn_principal, []).append((route, receipt))
        if native_confirmation_writer is not None or native_saved_turn_reader is not None:
            completion = select_original_chat_edge(
                {turn_principal}, conversation_pack, *completion_operation,
                completion_function, EffectClass.PRIVILEGED,
            )
            if completion is not None:
                resource = select_original_chat_edge(
                    {completion.target.principal_id}, turn_pack,
                    "tobkiri.resource.turn.v1", f"{turn_pack}.turn-resource",
                    f"{turn_pack}.turn-runtime.resource", EffectClass.PRIVILEGED,
                )
                if resource is not None:
                    confirmation_routes.setdefault(turn_principal, []).append(
                        _SavedCompletionRoute(route, completion, resource),
                    )

    if (
        native_saved_receipt_reader is not None
        or native_saved_turn_settlement_writer is not None
        or native_confirmation_writer is not None
        or native_saved_turn_reader is not None
    ):
        turn_pack = "rumi_turn_runtime_pack"
        receipt_callers: tuple[tuple[SavedReceiptCaller, str], ...] = (
            ("saved-turn", "saved"), ("saved-reconcile", "reconcile"),
        )
        for caller, kind in receipt_callers:
            turn_function = f"{turn_pack}.turn-runtime.{kind}"
            parents = tuple(
                edge for edge in captured_edges
                if edge.caller.principal_id in shell_principal_ids
                and edge.caller.function_id == "shell.tauri.default"
                and edge.resolved_binding.artifact.pack_id == turn_pack
                and edge.binding_key[1:] == (
                    f"tobkiri.action.turn.{kind}.v1", f"{turn_pack}.turn-{kind}",
                )
                and edge.resolved_binding.operation.effect_class
                is EffectClass.PRIVILEGED
                and is_exact_original_python_edge(edge, turn_function)
            )
            if len(parents) != 1:
                continue
            parent_edge, = parents
            capture_saved_turn_route(_SavedTurnRoute(caller, parent_edge))
    if side_chat_edge is not None and (
        native_saved_turn_settlement_writer is not None
        or native_saved_receipt_reader is not None
        or native_confirmation_writer is not None
        or native_saved_turn_reader is not None
    ):
        side_reconcile = select_original_chat_edge(
            {side_chat_edge.target.principal_id},
            turn_pack, "tobkiri.action.turn.reconcile.v1", f"{turn_pack}.turn-reconcile",
            f"{turn_pack}.turn-runtime.reconcile", EffectClass.PRIVILEGED,
        )
        side_routes: tuple[tuple[SavedTurnOrigin, _CapturedPlanEdge | None], ...] = (
            ("side-chat-turn", side_chat_turn_edge),
            ("side-chat-reconcile", side_reconcile),
        )
        for caller, side_edge in side_routes:
            if side_edge is not None:
                capture_saved_turn_route(_SavedTurnRoute(caller, side_edge, side_chat_edge))

    saved_owner_publications: WeakValueDictionary[int, RequestEnvelope] = WeakValueDictionary()
    saved_owner_publication_lock = threading.Lock()

    def saved_owner_publication_possible(envelope: RequestEnvelope) -> bool:
        with saved_owner_publication_lock:
            return saved_owner_publications.get(id(envelope)) is envelope

    def record_saved_owner_publication(envelope: RequestEnvelope) -> None:
        with saved_owner_publication_lock:
            saved_owner_publications[id(envelope)] = envelope

    def native_stop_id(context: RequestContext, payload: Mapping[str, Any]) -> str | None:
        runtime = native_provider_runtime
        http_scope = current_provider_prepare_http_scope()
        turn_id = payload.get("turn_id")
        if (
            native_stop_edge is None or runtime is None or http_scope is None
            or http_scope[0] != runtime[0]
            or context.profile_id != profile_id
            or context.caller_principal.value != native_stop_edge.caller.principal_id
            or parent_invocation_scopes.lookup(context.caller_session_id) is not None
            or set(payload) - {"_session_id"} != {"turn_id"}
            or not is_native_saved_turn_start_identifier(turn_id)
        ):
            return None
        return turn_id

    def borrow_native_stop(
        invocation: HostProviderInvocationContextV4,
    ) -> SavedTurnCancellationPort | None:
        """Borrow the original Stop lease for the exact root turn in this HTTP request."""
        if type(invocation) is not _HostInvocation:
            raise AuthorityDenied("native Turn stop context is unavailable")
        envelope = invocation.envelope
        turn_id = native_stop_id(envelope.context, envelope.payload)
        runtime = native_provider_runtime
        http_scope = current_provider_prepare_http_scope()
        writer = native_saved_turn_cancellation_writer
        if turn_id is None or runtime is None or http_scope is None or writer is None:
            return None
        edge = native_stop_edge
        if edge is None or invocation.parent_invocation is not None:
            raise AuthorityDenied("native Turn stop lineage changed")
        check_lifecycle = saved_owner_lifecycle_guard(
            invocation, envelope.operation_id, envelope.payload, edge, (), runtime,
        )
        reservation_id = envelope.resource_reservation_id
        if (
            production_admission.native_resources(reservation_id).memory_bytes
            < SAVED_TURN_CANCELLATION_MINIMUM_MEMORY
        ):
            return None

        def invoke_owner(
            send: Callable[[Callable[[], None], Callable[[], None]], Mapping[str, Any] | None],
            target_id: str,
            observation: CancellationObservation | None = None,
            *,
            preparing_child: bool = False,
        ) -> tuple[bool, Mapping[str, Any] | None]:
            offered = False
            cancellation = invocation.cancellation

            def guard() -> None:
                check_lifecycle()
                if current_provider_prepare_http_scope() is not http_scope:
                    raise AuthorityDenied("native Turn stop HTTP capture changed")
                http_scope[1]()
                if observation is not None:
                    cancellation.require_verified_drain(target_id, observation)
                elif (
                    (preparing_child and not offered) or cancellation.active_for(target_id)
                ) and not cancellation.can_request(target_id):
                    raise AuthorityDenied("native Turn stop execution owner changed")

            def mark_publication() -> None:
                nonlocal offered
                guard()
                offered = True
                record_saved_owner_publication(envelope)

            guard()
            try:
                result = send(guard, mark_publication)
                guard()
                return True, result
            except Exception as error:
                if offered or isinstance(error, NativeSavedTurnCancellationPublicationUnconfirmed):
                    record_saved_owner_publication(envelope)
                    raise HostPublicationUnconfirmed("saved Turn stop is unconfirmed") from None
                guard()
                if isinstance(error, (
                    NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                )):
                    return False, None
                if isinstance(error, NativeSavedTurnCancellationFailure):
                    if error.code == "conflict":
                        from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict

                        raise TurnConflict("saved Turn stop state changed") from None
                    if error.code == "not-found":
                        raise KeyError("turn is unknown") from None
                    if error.code == "invalid":
                        raise ValueError("persisted Turn stop record is invalid") from None
                    if error.code == "cancelled":
                        raise AuthorityDenied("native Turn stop is denied") from None
                raise

        def write(
            target_id: str, observation: CancellationObservation | None,
        ) -> Mapping[str, Any] | None:
            return invoke_owner(
                lambda guard, mark: writer(NativeSavedTurnCancellationRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    turn_id=target_id,
                    action="request" if observation is None else "confirm",
                    mark_publication_possible=mark,
                )),
                target_id,
                observation,
            )[1]

        def prepare_guidance(child_id: str | None) -> SavedGuidanceStopPreparation | None:
            guidance_writer = native_guidance_stop_writer
            if guidance_writer is None or (
                child_id is not None and not is_native_saved_turn_start_identifier(child_id)
            ):
                return None
            try:
                used, receipt = invoke_owner(
                    lambda guard, mark: guidance_writer(NativeGuidanceStopRequest(
                        context=envelope.context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        turn_id=turn_id,
                        expected_active_turn_id=child_id,
                        mark_publication_possible=mark,
                    )),
                    child_id or turn_id,
                    preparing_child=child_id is not None,
                )
            except NativeSavedTurnCancellationFailure as error:
                if error.code == "limit-exceeded":
                    # The bounded Wasm snapshot could not represent this
                    # historical tree. A post-permit error never reaches here.
                    return None
                raise
            if not used:
                return None
            if receipt is None:
                return SavedGuidanceStopPreparation(prepared=False)
            return SavedGuidanceStopPreparation(
                prepared=True,
                confirm_child=partial(write, child_id) if child_id is not None else None,
            )

        return SavedTurnCancellationPort(partial(write, turn_id), prepare_guidance)

    def assert_saved_input_projection(
        source: Mapping[str, Any], accepted: Mapping[str, Any] | None,
    ) -> None:
        original = dict(source["request"])
        if "resolved_chat_references" in original:
            raise AuthorityDenied("native saved input source cannot claim resolved references")
        if accepted is None:
            return
        # Only the owner-projected context and references may differ.
        projected = dict(accepted["request"])
        original.pop("task_context", None)
        projected.pop("task_context", None)
        projected.pop("resolved_chat_references", None)
        if canonical_digest(original) != canonical_digest(projected):
            raise AuthorityDenied("native saved Turn user input changed")

    def saved_owner_lifecycle_guard(
        invocation: _HostInvocation,
        operation_id: str,
        payload: Mapping[str, Any],
        edge: _CapturedPlanEdge,
        ancestors: tuple[RequestEnvelope, ...],
        runtime: tuple[str, Callable[[], None]],
        *,
        minimum_memory: int = 0,
    ) -> Callable[[], None]:
        envelope = invocation.envelope
        chain = (envelope, *ancestors)
        reservation_id = envelope.resource_reservation_id
        if (
            operation_id != envelope.operation_id
            or payload is not envelope.payload
            or not matches_captured_edge(envelope, edge)
            or reservation_id is None
            or any(item.resource_reservation_id == reservation_id for item in ancestors)
            or len({item.lease.token for item in chain}) != len(chain)
            or any(child.deadline_monotonic > ancestor.deadline_monotonic
                   for child, ancestor in zip(chain[:-1], ancestors, strict=True))
        ):
            raise AuthorityDenied("native saved Turn lifecycle lineage changed")

        def guard() -> None:
            invocation.assert_current()
            if native_provider_runtime is not runtime:
                raise AuthorityDenied("native saved Turn lifecycle capture changed")
            require_retained_ancestors(envelope, ancestors)
            runtime[1]()
            resources = production_admission.native_resources(reservation_id)
            if resources.memory_bytes < minimum_memory:
                raise AuthorityDenied("native saved input capacity is unavailable")

        return guard

    def calendar_saved_job_origin_matches(
        caller: CalendarSavedCaller,
        occurrence: Mapping[str, Any],
        ancestors: tuple[RequestEnvelope, ...],
    ) -> bool:
        broker, scheduler = ancestors[:2]
        scheduler_payload = {
            key: value for key, value in scheduler.payload.items() if key != "_session_id"
        }
        if caller == "calendar":
            return scheduler_payload == {"operation": "tick", "limit": 20}

        schedule_id = occurrence.get("schedule_id")
        lease_id = occurrence.get("lease_id")
        key = occurrence.get("idempotency_key")
        if (
            not isinstance(schedule_id, str) or not isinstance(lease_id, str)
            or key != f"{schedule_id}:{lease_id}"
        ):
            return False
        broker_payload = {
            field: value for field, value in broker.payload.items() if field != "_session_id"
        }
        if caller == "calendar-status":
            return (
                scheduler_payload == {"operation": "tick", "limit": 20}
                and broker_payload == {
                    "operation": "status", "profile_id": profile_id, "idempotency_key": key,
                }
            )
        manage = ancestors[2]
        trigger = {"operation": "trigger", "profile_id": profile_id, "schedule_id": schedule_id}
        return (
            scheduler_payload == trigger
            and {key: value for key, value in manage.payload.items() if key != "_session_id"}
            == trigger
            and broker_payload == {
                field: value for field, value in occurrence.items() if field != "_session_id"
            }
        )

    def capture_calendar_status_borrow(
        source: CapturedInvocationScopeV4, contract_id: str, operation_id: str,
        payload: Mapping[str, Any],
    ) -> _CalendarStatusBorrow | None:
        route = calendar_status_route
        if route is None or payload.get("operation") != "status":
            return None
        if (contract_id, operation_id) != route.edges[1].binding_key[1:]:
            return None
        ancestors = match_captured_ancestors(source, route.edges[2:])
        if ancestors is None or not calendar_saved_job_origin_matches(route.caller, payload, ancestors):
            return None
        # The pinned original Broker and its retained-envelope module check the
        # stored occurrence and current provider before emitting this call.
        # Its Host-bound session can enroll that exact child only once.
        if (
            calendar_status_borrow.get() is not None
            or set(payload) != {"operation", "profile_id", "action_id", "payload",
                                "schedule_id", "lease_id", "idempotency_key"}
            or payload["profile_id"] != profile_id
            or payload["action_id"] != "chat.saved"
            or not isinstance(payload["payload"], Mapping)
        ):
            raise AuthorityDenied("retained Calendar status invocation changed")
        source.assert_current()
        claim = threading.Lock()
        return _CalendarStatusBorrow(
            source, route, canonical_digest(payload),
            lambda: claim.acquire(blocking=False), threading.Event(),
        )

    def assert_calendar_saved_job_chain(
        chain: tuple[RequestEnvelope, ...], edges: tuple[_CapturedPlanEdge, ...],
    ) -> None:
        reservations = {item.resource_reservation_id for item in chain}
        if (
            None in reservations
            or len(reservations) != len(chain)
            or len({item.lease.token for item in chain}) != len(chain)
            or any(
                not matches_captured_edge(item, edge)
                or item.contract_version != edge.resolved_binding.operation.contract_version
                or item.context.profile_id != profile_id
                or item.context.plan_digest != plan["plan_digest"]
                or item.context.activation_id != active.activation["activation_id"]
                or item.context.security_epoch != active.activation["security_epoch"]
                for item, edge in zip(chain, edges, strict=True)
            )
            or any(
                child.deadline_monotonic > parent.deadline_monotonic
                for child, parent in zip(chain[:-1], chain[1:], strict=True)
            )
        ):
            raise AuthorityDenied("native Calendar lineage changed")

    def calendar_saved_input_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
        exchange: _CalendarSavedInputExchange,
    ) -> tuple[RequestEnvelope, ...] | None:
        lifecycle = exchange.route.edges[0]
        accepted = exchange.accepted
        expected: dict[str, Any] = {
            "operation": (
                "recover_saved_input" if accepted is None else "bind_saved_input"
            ),
            "profile_id": exchange.parent.context.profile_id,
        }
        if accepted is not None:
            expected["request"] = accepted["request"]
        if (
            parent is None
            or parent.envelope is not exchange.parent
            or context.caller_principal.value != lifecycle.caller.principal_id
            or context.profile_id != expected["profile_id"]
            or canonical_digest({k: v for k, v in payload.items() if k != "_session_id"})
            != canonical_digest(expected)
        ):
            return None
        return match_captured_ancestors(parent, exchange.route.edges[1:])

    def saved_input_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[RequestEnvelope, ...] | None:
        if saved_input_route is None or parent is None:
            return None
        lifecycle, turn = saved_input_route
        operation = payload.get("operation")
        fields = {"operation", "profile_id"}
        if operation == "bind_saved_input":
            fields.add("request")
        elif operation != "recover_saved_input":
            return None
        if (
            set(payload) - {"_session_id"} != fields
            or payload["profile_id"] != context.profile_id
            or parent.envelope.context.profile_id != context.profile_id
            or context.caller_principal.value != lifecycle.caller.principal_id
        ):
            return None
        return match_captured_ancestors(parent, (turn,))

    def is_native_saved_input_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        if native_provider_runtime is None:
            return False
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        exchange = calendar_saved_input_exchange.get()
        if exchange is not None:
            return calendar_saved_input_lineage(
                context, payload, parent, exchange,
            ) is not None
        return saved_input_lineage(context, payload, parent) is not None

    def wrap_native_ordinary_saved_turn(
        contribution: HostProviderContributionV4,
        capture: HostProviderCaptureContextV4,
        lifecycle: _CapturedPlanEdge,
        turn: _CapturedPlanEdge,
    ) -> HostProviderContributionV4:
        """Supply the native input port for Profiles pinned to the original Turn Pack."""
        from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
        from ecosystem.rumi_turn_runtime_pack.runtime.input_context import (
            execute_with_input_context,
        )
        from ecosystem.rumi_turn_runtime_pack.runtime.saved import (
            SAVED_CONTRACTS,
            execute_saved_turn,
            validate_saved_turn_start,
        )

        if capture.user_data_root is None:
            raise AuthorityDenied("native saved input owner is unavailable")
        store = DurableTurnRuntime(capture.profile_id, user_data_root=capture.user_data_root)
        borrow_context = capture.borrow_saved_context
        borrow_settlement = capture.borrow_saved_turn_settlement

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native saved input context is unavailable")
            envelope = invocation.envelope
            if invocation.parent_invocation is not None or not matches_captured_edge(
                envelope, turn,
            ):
                return contribution.invoke(operation_id, payload, invocation)
            runtime = native_provider_runtime
            if (
                runtime is None or operation_id != envelope.operation_id
                or payload is not envelope.payload
            ):
                raise AuthorityDenied("native saved input capture is unavailable")
            client = invocation.contract_client(
                allowed_contract_ids=SAVED_CONTRACTS,
                consumer_pack_id=turn_pack,
                include_credentials=False,
            )
            values = {key: value for key, value in payload.items() if key != "_session_id"}

            def exchange(accepted: Mapping[str, Any] | None) -> Mapping[str, Any]:
                invocation.assert_current()
                if native_provider_runtime is not runtime:
                    raise AuthorityDenied("native saved input capture changed")
                arguments: dict[str, Any] = {"profile_id": envelope.context.profile_id}
                if accepted is None:
                    arguments["operation"] = "recover_saved_input"
                else:
                    arguments["operation"] = "bind_saved_input"
                    arguments["request"] = accepted["request"]
                return client.invoke(*lifecycle.binding_key[1:], arguments)

            def recover_input(source: Mapping[str, Any]) -> Mapping[str, Any] | None:
                result = exchange(None)
                if result == {"legacy": True}:
                    return store.saved_input(source)
                return result["accepted"]

            def bind_input(
                source: Mapping[str, Any], accepted: Mapping[str, Any],
            ) -> Mapping[str, Any]:
                result = exchange(accepted)
                if result == {"legacy": True}:
                    return store.bind_saved_input(source, accepted)
                return result["accepted"]

            with (
                borrow_context(invocation) if borrow_context is not None else nullcontext(None)
            ) as resolver:
                validate_saved_turn_start(
                    store, values, client=client, guard=invocation.assert_current,
                    context_resolver=resolver, context_owner=invocation,
                )
                return execute_with_input_context(
                    values, client=client, guard=invocation.assert_current,
                    recover_input=recover_input, bind_input=bind_input,
                    execute=lambda initial: execute_saved_turn(
                        store, initial, client=client, guard=invocation.assert_current,
                        track_execution=invocation.cancellation.track,
                        context_resolver=resolver, context_owner=invocation,
                        borrow_settlement=lambda: (
                            borrow_settlement(invocation) if borrow_settlement else None
                        ),
                    ),
                )

        return replace(contribution, invoke=invoke)

    def is_native_calendar_broker_status_route(
        context: RequestContext,
        payload: Mapping[str, Any],
    ) -> bool:
        if broker_route is None or native_provider_runtime is None:
            return False
        edge = broker_route.edges[2]
        if (
            context.caller_principal.value != edge.caller.principal_id
            or context.profile_id != profile_id
            or payload.get("operation") != "status"
        ):
            return False
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        return (
            parent is not None
            and match_captured_ancestors(parent, broker_route.edges[3:]) is not None
            and parent.public_payload() == {"operation": "tick", "limit": 20}
        )

    def wrap_native_calendar_broker_status(
        contribution: HostProviderContributionV4,
        capture: HostProviderCaptureContextV4,
        route: _CalendarSavedJobRoute,
        owner: type,
        port: Callable[
            [NativeJobDispatchStatusRequest], bytes | NativeJobDispatchStatusFinal | None
        ],
    ) -> HostProviderContributionV4:
        """Borrow the original signed Broker and its expired scheduler occurrence."""
        from ..native_job_dispatch_status_v4 import (
            is_job_dispatch_status_key, run_native_job_dispatch_status,
        )

        root = capture.user_data_root
        if root is None:
            raise AuthorityDenied("native Calendar Broker owner is unavailable")
        edge = route.edges[2]
        tick_payload = {"operation": "tick", "limit": 20}

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Calendar Broker context is unavailable")
            envelope = invocation.envelope
            scheduler_scope = invocation.parent_invocation
            if payload.get("operation") != "status" or not matches_captured_edge(
                envelope, edge,
            ):
                return contribution.invoke(operation_id, payload, invocation)
            ancestors = match_captured_ancestors(scheduler_scope, route.edges[3:])
            if ancestors is None:
                return contribution.invoke(operation_id, payload, invocation)
            assert scheduler_scope is not None
            values = invocation._scope.public_payload()
            key = values.get("idempotency_key")
            if (
                values != {
                    "operation": "status", "profile_id": capture.profile_id,
                    "idempotency_key": key,
                }
                or not is_job_dispatch_status_key(key)
                or scheduler_scope.public_payload() != tick_payload
                or presentation_owner_for(ancestors[0]) != presentation_owner_for(envelope)
                or envelope.cancellation_requested is not ancestors[0].cancellation_requested
            ):
                raise AuthorityDenied("native Calendar Broker occurrence changed")
            assert_calendar_saved_job_chain((envelope, *ancestors), route.edges[2:])
            runtime = native_provider_runtime
            if runtime is None:
                raise AuthorityDenied("native Calendar Broker runtime is unavailable")
            retained_guard = saved_owner_lifecycle_guard(
                invocation, operation_id, payload, edge, ancestors, runtime,
            )

            def guard() -> None:
                retained_guard()
                if (
                    invocation.parent_invocation is not scheduler_scope
                    or invocation._scope.public_payload() != values
                    or scheduler_scope.public_payload() != tick_payload
                ):
                    raise AuthorityDenied("native Calendar Broker occurrence changed")

            def mark_publication() -> None:
                guard()
                record_saved_owner_publication(envelope)

            def exchange(
                operation: Literal["read", "settle"], arguments: Mapping[str, Any],
            ) -> bytes | NativeJobDispatchStatusFinal | None:
                guard()
                return port(NativeJobDispatchStatusRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    operation=operation,
                    input=arguments,
                    mark_publication_possible=(
                        mark_publication if operation == "settle" else None
                    ),
                ))

            def legacy() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            if production_admission.native_resources(
                envelope.resource_reservation_id,
            ).memory_bytes < MINIMUM_PREPARE_MEMORY:
                return legacy()
            try:
                return run_native_job_dispatch_status(
                    broker_type=owner,
                    client=lambda: invocation.contract_client(
                        allowed_contract_ids=frozenset({"tobkiri.action.job.adapter.v2"}),
                        consumer_pack_id=edge.resolved_binding.artifact.pack_id,
                        include_credentials=False,
                    ),
                    root=root,
                    profile_id=capture.profile_id,
                    key=key,
                    payload=values,
                    guard=guard,
                    exchange=exchange,
                    invoke_original=legacy,
                    mark_publication=mark_publication,
                )
            except Exception as error:
                if saved_owner_publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native Calendar Broker status publication is unconfirmed"
                    ) from error
                raise

        return replace(contribution, invoke=invoke)

    def wrap_native_calendar_saved_job(
        contribution: HostProviderContributionV4,
        capture: HostProviderCaptureContextV4,
    ) -> HostProviderContributionV4:
        """Connect the verified scheduled job to its retained input and Turn owner."""
        from core_runtime.captured_provider_modules_v4 import CapturedProviderModules
        from core_runtime.native_scheduled_source_ledger_v4 import NativeScheduledSourceLedger

        # Use the already verified contribution's materialized Pack helpers.
        implementation = getattr(contribution.invoke, "__globals__", {})
        loader = implementation.get("__loader__")
        module_name = implementation.get("__name__")
        if (
            type(loader) is not CapturedProviderModules
            or module_name != f"{loader.namespace}.runtime.scheduled_job"
        ):
            raise AuthorityDenied("verified Calendar job implementation is unavailable")
        root = capture.user_data_root
        if root is None:
            raise AuthorityDenied("native Calendar input owner is unavailable")
        turn_store = implementation["DurableTurnRuntime"]
        source_ledger = implementation["ScheduledSourceLedger"]
        prepare_destination = implementation["prepare_calendar_destination"]
        derive_turn_id = implementation["_calendar_turn_id"]
        saved_execution_client = implementation["_saved_execution_client"]
        execute_task = implementation["execute_scheduled_task"]
        occurrence_id = implementation["_ID"]
        action_id = implementation["ACTION_ID"]
        consumed_contracts = implementation["CONSUMED_CONTRACTS"]
        if (
            source_ledger.__module__ != module_name
            or turn_store.__module__ != f"{loader.namespace}.runtime.durable"
            or any(
                getattr(helper, "__globals__", None) is not implementation
                for helper in (
                    prepare_destination, derive_turn_id, saved_execution_client, execute_task,
                )
            )
        ):
            raise AuthorityDenied("verified Calendar job helper identity changed")

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Calendar input context is unavailable")
            for route in calendar_saved_job_routes:
                guard = invocation._calendar_saved_job_guard(route)
                if guard is not None:
                    break
            else:
                return contribution.invoke(operation_id, payload, invocation)
            envelope = invocation.envelope
            values = invocation._scope.public_payload()
            if (
                operation_id != envelope.operation_id
                or payload is not envelope.payload
                or set(values) != {
                    "profile_id", "operation", "action_id", "payload",
                    "idempotency_key", "schedule_id", "lease_id",
                }
                or values["profile_id"] != capture.profile_id
                or values["action_id"] != action_id
                or not isinstance(values["payload"], Mapping)
                or any(
                    not isinstance(values[field], str)
                    or occurrence_id.fullmatch(values[field]) is None
                    for field in ("idempotency_key", "schedule_id", "lease_id")
                )
            ):
                raise AuthorityDenied("native Calendar occurrence changed")

            key, schedule_id = values["idempotency_key"], values["schedule_id"]
            turn_id = derive_turn_id(capture.profile_id, schedule_id, key)
            intent = dict(values["payload"])
            guard()
            ledger_port = calendar_ledger_ports[route.caller]
            if ledger_port is None:
                ledger = source_ledger(Path(root), capture.profile_id)
            else:
                runtime = native_provider_runtime
                if runtime is None:
                    raise AuthorityDenied("native Calendar source ledger is unavailable")

                def ledger_guard() -> None:
                    guard()
                    if native_provider_runtime is not runtime:
                        raise AuthorityDenied("native Calendar source ledger capture changed")
                    runtime[1]()

                def exchange_ledger(
                    operation: ScheduledSourceLedgerOperation, arguments: Mapping[str, Any],
                ) -> dict[str, Any]:
                    ledger_guard()
                    if arguments["key"] != key:
                        raise AuthorityDenied("native Calendar source ledger occurrence changed")
                    return ledger_port(NativeScheduledSourceLedgerRequest(
                        context=envelope.context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=ledger_guard,
                        caller=route.caller,
                        operation=operation,
                        input=arguments,
                    ))

                ledger = NativeScheduledSourceLedger(exchange_ledger)
            known = ledger.admit(
                key, {field: value for field, value in values.items() if field != "operation"},
            )
            if known is not None and known.get("status") in {
                "completed", "failed", "cancelled",
            }:
                return known
            if route.caller == "calendar-status" and ledger.recover_source(key, turn_id) is None:
                return {"status": "reconciliation_required", "idempotency_key": key}
            client = invocation.contract_client(
                allowed_contract_ids=consumed_contracts,
                consumer_pack_id=turn_pack,
                include_credentials=False,
            )
            saved_client = saved_execution_client(client, capture.profile_id)
            start_enabled = route.caller in turn_start_routes
            input_enabled = calendar_saved_input_writers[route.caller] is not None
            accepted_input: tuple[str, str] | None = None
            native_claim_digest: str | None = None
            next_start: str | None = "begin"
            start_lock = threading.Lock()

            def assert_pinned_source(source_digest: str) -> None:
                try:
                    pinned = ledger.recover_source(key, turn_id)
                except (
                    NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                ):
                    # Only the TurnStart response can authorize a legacy TurnStart retry.
                    raise AuthorityDenied(
                        "native Calendar occurrence source is unavailable",
                    ) from None
                if pinned is None or canonical_digest(pinned) != source_digest:
                    raise AuthorityDenied("native Calendar occurrence source changed")

            def retain_start_input(
                source: Mapping[str, Any], accepted: dict[str, Any],
            ) -> dict[str, Any]:
                nonlocal accepted_input
                source_digest = canonical_digest(source)
                assert_pinned_source(source_digest)
                if start_enabled:
                    assert_saved_input_projection(source, accepted)
                    digests = (source_digest, canonical_digest(accepted))
                    with start_lock:
                        if accepted_input is not None and accepted_input != digests:
                            raise AuthorityDenied("native Calendar retained input changed")
                        accepted_input = digests
                return accepted

            def borrow_start(action: str) -> tuple[str, str]:
                nonlocal next_start
                with start_lock:
                    if accepted_input is None or action != next_start:
                        raise AuthorityDenied("native Calendar Turn start sequence changed")
                    next_start = "claim" if action == "begin" else None
                    return accepted_input

            def guard_start_liveness() -> str:
                guard()
                with start_lock:
                    if accepted_input is None:
                        raise AuthorityDenied("native Calendar retained input is unavailable")
                    return accepted_input[0]

            def recheck_start_source() -> None:
                assert_pinned_source(guard_start_liveness())

            def confirm_native_claim(digest: str) -> None:
                nonlocal native_claim_digest
                with start_lock:
                    if (
                        accepted_input is None or accepted_input[1] != digest
                        or next_start is not None or native_claim_digest is not None
                    ):
                        raise AuthorityDenied("native Calendar claim input changed")
                    native_claim_digest = digest

            def claimed_input() -> str | None:
                with start_lock:
                    return native_claim_digest

            class CalendarInputOwner(turn_store):
                def saved_input(
                    self, source: Mapping[str, Any],
                ) -> dict[str, Any] | None:
                    if source["request"]["turn_id"] != turn_id:
                        return super().saved_input(source)
                    response = (
                        invocation._exchange_calendar_saved_input(
                            saved_client, source, None, guard, route,
                        ) if input_enabled else {"legacy": True}
                    )
                    restored = (
                        super().saved_input(source) if response == {"legacy": True}
                        else response["accepted"]
                    )
                    return None if restored is None else retain_start_input(source, restored)

                def bind_saved_input(
                    self, source: Mapping[str, Any], accepted: Mapping[str, Any],
                ) -> dict[str, Any]:
                    if source["request"]["turn_id"] != turn_id:
                        return super().bind_saved_input(source, accepted)
                    assert_pinned_source(canonical_digest(source))
                    response = (
                        invocation._exchange_calendar_saved_input(
                            saved_client, source, accepted, guard, route,
                        ) if input_enabled else {"legacy": True}
                    )
                    bound = (
                        super().bind_saved_input(source, accepted)
                        if response == {"legacy": True} else response["accepted"]
                    )
                    return retain_start_input(source, bound)

            store = CalendarInputOwner(capture.profile_id, user_data_root=root)
            orchestration_claim = threading.Lock()
            scope = (
                _CalendarTurnStart(
                    parent=envelope, route=route, turn_id=turn_id,
                    source_key=key if ledger_port is not None else None,
                    borrow=borrow_start,
                    guard_liveness=guard_start_liveness, recheck_source=recheck_start_source,
                    publication_pending=threading.Event(),
                    confirm_native_claim=confirm_native_claim,
                    claimed_input=claimed_input,
                    claim_orchestration=lambda: orchestration_claim.acquire(blocking=False),
                )
                if start_enabled else None
            )
            token = calendar_turn_start.set(scope)
            try:
                task = prepare_destination(
                    intent, key, ledger, client, capture.profile_id, guard, store,
                    schedule_id,
                )
                result = execute_task(
                    task, schedule_id, key,
                    client=saved_client,
                    store=store,
                    guard=guard,
                    recover_source=lambda turn: ledger.recover_source(key, turn),
                    bind_source=lambda source: ledger.bind_source(
                        key, store.bind_calendar_preparation(
                            occurrence_key=key, source=intent, payload=source,
                        ),
                    ),
                    track_execution=invocation.cancellation.track,
                )
            except HostPublicationUnconfirmed:
                # Keep the already bound occurrence for reconciliation.
                raise
            except BaseException:
                if scope is not None and scope.publication_pending.is_set():
                    raise HostPublicationUnconfirmed("Calendar Turn start is unconfirmed") from None
                store.release_calendar_preparation(
                    turn_id=turn_id, occurrence_key=key, source=intent,
                )
                raise
            finally:
                calendar_turn_start.reset(token)
            guard()
            if not isinstance(result, Mapping):
                raise RuntimeError("scheduled saved result is unavailable")
            return ledger.finish(key, result)

        return replace(contribution, invoke=invoke)

    def wrap_native_saved_input(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        """Capture and restore input through the original nested Lifecycle edge."""
        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if payload.get("operation") not in ("recover_saved_input", "bind_saved_input"):
                return contribution.invoke(operation_id, payload, invocation)
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native saved input context is unavailable")
            envelope = invocation.envelope
            parent = invocation.parent_invocation
            runtime = native_provider_runtime
            exchange = calendar_saved_input_exchange.get()
            if exchange is not None:
                edge = exchange.route.edges[0]
                writer = calendar_saved_input_writers[exchange.route.caller]
                ancestors = calendar_saved_input_lineage(
                    envelope.context, payload, parent, exchange,
                )
                if ancestors is None or not exchange.claim():
                    raise AuthorityDenied("native Calendar input exchange changed")
                assert_calendar_saved_job_chain(
                    (envelope, *ancestors), exchange.route.edges,
                )
            elif saved_input_route is not None:
                edge = saved_input_route[0]
                writer = native_saved_input_writer
                ancestors = saved_input_lineage(envelope.context, payload, parent)
            else:
                raise AuthorityDenied("native saved input lineage is unavailable")
            if ancestors is None or parent is None or runtime is None or writer is None:
                raise AuthorityDenied("native saved input lineage is unavailable")
            lifecycle_guard = saved_owner_lifecycle_guard(
                invocation, operation_id, payload, edge, ancestors, runtime,
                minimum_memory=SAVED_INPUT_MINIMUM_MEMORY,
            )

            def guard() -> None:
                lifecycle_guard()
                if exchange is not None:
                    exchange.guard()

            if saved_owner_publication_possible(envelope):
                raise HostPublicationUnconfirmed("saved input capture is unconfirmed")
            guard()
            source = validate_saved_conversation_input(
                exchange.source if exchange is not None else parent.public_payload(),
            )
            accepted = (
                validate_saved_conversation_input({"request": payload["request"]})
                if payload["operation"] == "bind_saved_input" else None
            )
            assert_saved_input_projection(source, accepted)

            def mark_publication() -> None:
                guard()
                record_saved_owner_publication(envelope)
                if exchange is not None:
                    record_saved_owner_publication(exchange.parent)
                    exchange.publication_possible.set()

            try:
                result = writer(NativeSavedInputRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    source=source,
                    accepted=accepted,
                    mark_publication_possible=(
                        mark_publication if accepted is not None else None
                    ),
                    caller=exchange.route.caller if exchange is not None else "saved-turn",
                ))
                guard()
                if set(result) != {"accepted"}:
                    raise ValueError("native saved input result is invalid")
                restored = result["accepted"]
                if restored is None:
                    if accepted is not None:
                        raise ValueError("native saved input capture returned no input")
                else:
                    restored = validate_saved_conversation_input(restored)
                    assert_saved_input_projection(source, restored)
                    if (
                        exchange is not None and exchange.publication_possible.is_set()
                        and canonical_digest(restored) != canonical_digest(accepted)
                    ):
                        raise ValueError("native Calendar input publication changed")
                return {"accepted": restored}
            except Exception as error:
                if saved_owner_publication_possible(envelope):
                    raise HostPublicationUnconfirmed("saved input capture is unconfirmed") from None
                guard()
                if isinstance(error, NativeProviderRegistryRequiresLegacyRead):
                    # The authenticated response proves there was no write permit.
                    return {"legacy": True}
                if isinstance(error, NativeSavedInputFailure):
                    from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict

                    if error.code in {"conflict", "not-found"}:
                        raise TurnConflict("saved input no longer matches its owner") from None
                    if error.code == "invalid":
                        raise ValueError("native saved input is invalid") from None
                    if error.code == "denied":
                        raise AuthorityDenied("native saved input is denied") from None
                raise

        return replace(contribution, invoke=invoke)

    def selected_calendar_turn_start(
        payload: Mapping[str, Any], parent: CapturedInvocationScopeV4 | None,
    ) -> _CalendarTurnStart | None:
        start = calendar_turn_start.get()
        request = payload.get("request")
        if (
            start is not None and parent is not None and parent.envelope is start.parent
            and payload.get("operation") in ("begin_saved", "claim_saved")
            and isinstance(request, Mapping) and request.get("turn_id") == start.turn_id
        ):
            return start
        return None

    def saved_turn_start_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[
        SavedTurnStartCaller, SavedTurnStartAction, _CapturedPlanEdge,
        tuple[RequestEnvelope, ...],
    ] | None:
        if (
            parent is None or parent.envelope.context.profile_id != context.profile_id
            or set(payload) - {"_session_id"} != {"operation", "profile_id", "request"}
            or payload["profile_id"] != context.profile_id
        ):
            return None
        action = payload["operation"]
        if action not in ("begin_saved", "claim_saved"):
            return None
        accepted = payload["request"]
        if not isinstance(accepted, Mapping):
            return None
        turn_id = accepted.get("turn_id")
        conversation_id = accepted.get("conversation_id")
        revision = accepted.get("conversation_revision")
        if (
            not is_native_saved_turn_start_identifier(turn_id)
            or not is_native_saved_turn_start_identifier(conversation_id)
            or type(revision) is not int
            or not 1 <= revision <= MAX_SAFE_INTEGER
        ):
            return None
        start_action: SavedTurnStartAction = "begin" if action == "begin_saved" else "claim"
        calendar = selected_calendar_turn_start(payload, parent)
        if calendar is not None:
            lifecycle, *parents = calendar.route.edges
            ancestors = match_captured_ancestors(parent, parents)
            if (
                ancestors is not None
                and context.caller_principal.value == lifecycle.caller.principal_id
            ):
                return calendar.route.caller, start_action, lifecycle, ancestors
            return None

        source = parent.envelope.payload.get("request")
        if (
            not isinstance(source, Mapping)
            or turn_id != source.get("turn_id")
            or conversation_id != source.get("conversation_id")
            or revision != source.get("conversation_revision")
        ):
            return None
        for caller, (lifecycle, *parents) in turn_start_routes.items():
            if caller in calendar_saved_input_writers or (
                context.caller_principal.value != lifecycle.caller.principal_id
            ):
                continue
            ancestors = match_captured_ancestors(parent, parents)
            if ancestors is None:
                continue
            if caller == "side-chat":
                side = ancestors[1].payload
                if (
                    side.get("operation") != "send"
                    or side.get("turn_id") != turn_id
                    or side.get("conversation_id") != conversation_id
                    or side.get("expected_child_revision") != revision
                    or side.get("content") != source.get("content")
                ):
                    return None
            return caller, start_action, lifecycle, ancestors
        return None

    def is_native_saved_turn_start_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and saved_turn_start_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    def wrap_native_saved_turn_start(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        """Borrow the matching signed lifecycle lease for one owner transaction."""
        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native saved Turn start context is unavailable")
            envelope = invocation.envelope
            parent = invocation.parent_invocation
            runtime = native_provider_runtime
            lineage = saved_turn_start_lineage(envelope.context, payload, parent)
            calendar = selected_calendar_turn_start(payload, parent)
            if lineage is None or parent is None or runtime is None:
                if calendar is not None:
                    raise AuthorityDenied("native Calendar Turn start lineage changed")
                return contribution.invoke(operation_id, payload, invocation)
            caller, action, edge, ancestors = lineage
            writer = native_turn_start_writers[caller]
            if writer is None:
                raise AuthorityDenied("native saved Turn start writer is unavailable")
            lifecycle_guard = saved_owner_lifecycle_guard(
                invocation, operation_id, payload, edge, ancestors, runtime,
            )
            reservation_id = envelope.resource_reservation_id

            def guard() -> None:
                lifecycle_guard()
                if calendar is not None:
                    if calendar.source_key is None:
                        calendar.recheck_source()
                    else:
                        # Rust checks the source inside this exchange, including publication.
                        calendar.guard_liveness()

            def guard_idle() -> None:
                lifecycle_guard()
                if calendar is not None:
                    calendar.recheck_source()

            def legacy() -> Mapping[str, Any]:
                guard_idle()
                return contribution.invoke(operation_id, payload, invocation)

            def mark_publication() -> None:
                guard()
                record_saved_owner_publication(envelope)
                if calendar is not None:
                    record_saved_owner_publication(calendar.parent)
                    calendar.publication_pending.set()

            if saved_owner_publication_possible(envelope):
                raise HostPublicationUnconfirmed("saved Turn start is unconfirmed")
            guard_idle()
            if calendar is not None:
                assert_calendar_saved_job_chain((envelope, *ancestors), calendar.route.edges)
                source_digest, accepted_digest = calendar.borrow(action)
                if canonical_digest({"request": payload["request"]}) != accepted_digest:
                    raise AuthorityDenied("native Calendar Turn input changed")
            resources = production_admission.native_resources(reservation_id)
            if resources.memory_bytes < SAVED_TURN_START_MINIMUM_MEMORY:
                return legacy()

            from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict

            accepted = validate_saved_conversation_input({"request": payload["request"]})
            request = accepted["request"]
            if calendar is None:
                source = validate_saved_conversation_input(parent.public_payload())
                assert_saved_input_projection(source, accepted)
                source_digest, accepted_digest = canonical_digest(source), canonical_digest(accepted)
            try:
                result = writer(NativeSavedTurnStartRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    action=action,
                    turn_id=request["turn_id"],
                    conversation_id=request["conversation_id"],
                    conversation_revision=request["conversation_revision"],
                    input_digest=accepted_digest,
                    source_digest=source_digest,
                    mark_publication_possible=mark_publication,
                    caller=caller,
                    calendar_source_key=calendar.source_key if calendar is not None else None,
                ))
                guard_idle()
                if (
                    set(result) != {"claimed", "turn"}
                    or type(result["claimed"]) is not bool
                    or not isinstance(result["turn"], Mapping)
                    or result["claimed"] != (
                        action == "claim" and saved_owner_publication_possible(envelope)
                    )
                ):
                    raise ValueError("native saved Turn start result is invalid")
                if (
                    result["claimed"] and calendar is not None
                    and calendar.route.caller in native_calendar_saved_executions
                ):
                    calendar.confirm_native_claim(accepted_digest)
                return result["turn"] if action == "begin" else result
            except Exception as error:
                if saved_owner_publication_possible(envelope):
                    raise HostPublicationUnconfirmed("saved Turn start is unconfirmed") from None
                guard_idle()
                if isinstance(error, (
                    NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                )):
                    return legacy()
                if isinstance(error, NativeSavedTurnStartFailure):
                    if error.code in {"conflict", "not-found"}:
                        raise TurnConflict("saved turn no longer matches its owner") from None
                    if error.code == "invalid":
                        raise ValueError("native saved Turn start input is invalid") from None
                    if error.code == "denied":
                        raise AuthorityDenied("native saved Turn start is denied") from None
                raise

        return replace(contribution, invoke=invoke)

    def requested_saved_turn_id(
        caller: SavedReceiptCaller, payload: Mapping[str, Any],
    ) -> str | None:
        fields = set(payload) - {"_session_id"}
        if caller == "saved-reconcile":
            candidate = payload.get("turn_id") if fields == {"turn_id"} else None
        else:
            request = payload.get("request") if fields == {"request"} else None
            candidate = request.get("turn_id") if isinstance(request, Mapping) else None
        return candidate if isinstance(candidate, str) and 0 < len(candidate) <= 256 else None

    def matches_side_turn_request(
        turn: Mapping[str, Any], turn_id: str, side: RequestEnvelope, profile_id: str,
        *, reconcile: bool,
    ) -> bool:
        if (
            side.context.profile_id != profile_id
            or side.payload.get("operation") != ("reconcile" if reconcile else "send")
            or side.payload.get("turn_id") != turn_id
            or requested_saved_turn_id("saved-reconcile" if reconcile else "saved-turn", turn)
            != turn_id
        ):
            return False
        if reconcile:
            return True
        source = turn["request"]
        return (
            side.payload.get("conversation_id") == source.get("conversation_id")
            and side.payload.get("expected_child_revision") == source.get("conversation_revision")
        )

    def is_original_side_chat_send(
        turn: RequestEnvelope, side: RequestEnvelope, profile_id: str,
    ) -> bool:
        turn_id = requested_saved_turn_id("saved-turn", turn.payload)
        return (
            turn.context.profile_id == profile_id
            and turn_id is not None
            and matches_side_turn_request(
                turn.payload, turn_id, side, profile_id, reconcile=False,
            )
        )

    def saved_turn_ancestors(
        route: _SavedTurnRoute, parent: CapturedInvocationScopeV4 | None,
        turn_id: str, profile_id: str,
    ) -> tuple[RequestEnvelope, ...] | None:
        edges = (route.edge,) if route.side_chat is None else (route.edge, route.side_chat)
        ancestors = match_captured_ancestors(parent, edges)
        if ancestors is None:
            return None
        turn = ancestors[0]
        if turn.context.profile_id != profile_id or (
            route.side_chat is not None and not matches_side_turn_request(
                turn.payload, turn_id, ancestors[1], profile_id,
                reconcile=route.is_reconcile(),
            )
        ):
            return None
        return ancestors

    def saved_turn_settlement_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
        routes: Sequence[_SavedTurnRoute],
    ) -> tuple[_SavedTurnRoute, str, tuple[RequestEnvelope, ...]] | None:
        for route in routes:
            if context.caller_principal.value != route.edge.caller.principal_id:
                continue
            turn_id = requested_saved_turn_id(
                "saved-reconcile" if route.is_reconcile() else "saved-turn", payload,
            )
            if turn_id is None:
                continue
            expected = (route.side_chat,) if route.side_chat is not None else ()
            ancestors = match_captured_ancestors(parent, expected)
            if ancestors is None:
                continue
            if ancestors and not matches_side_turn_request(
                payload, turn_id, ancestors[0], context.profile_id,
                reconcile=route.is_reconcile(),
            ):
                return None
            return route, turn_id, ancestors
        return None

    def is_native_saved_turn_settlement_route(
        context: RequestContext,
        payload: Mapping[str, Any],
        *,
        routes: Sequence[_SavedTurnRoute],
    ) -> bool:
        return native_provider_runtime is not None and saved_turn_settlement_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id), routes,
        ) is not None

    def capture_turn_settlement_port(
        routes: Sequence[_SavedTurnRoute],
        writer: Callable[[NativeSavedTurnSettlementRequest], Mapping[str, Any]],
    ) -> Callable[[HostProviderInvocationContextV4], SavedTurnSettlementPort | None]:
        def borrow(invocation: HostProviderInvocationContextV4) -> SavedTurnSettlementPort | None:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Turn settlement context is unavailable")
            envelope = invocation.envelope
            runtime = native_provider_runtime
            lineage = saved_turn_settlement_lineage(
                envelope.context, envelope.payload, invocation.parent_invocation, routes,
            )
            if lineage is None or runtime is None:
                return None
            route, root_turn_id, ancestors = lineage
            caller = route.caller
            reservation_id = envelope.resource_reservation_id
            if not matches_captured_edge(envelope, route.edge) or (
                ancestors and (
                    reservation_id is None
                    or reservation_id == ancestors[0].resource_reservation_id
                    or envelope.lease.token == ancestors[0].lease.token
                    or envelope.deadline_monotonic > ancestors[0].deadline_monotonic
                )
            ):
                raise AuthorityDenied("native Turn settlement lineage changed")
            invocation.assert_current()

            def guard() -> None:
                invocation.assert_current()
                if native_provider_runtime is not runtime:
                    raise AuthorityDenied("native Turn settlement capture changed")
                require_retained_ancestors(envelope, ancestors)
                runtime[1]()
                production_admission.native_resources(reservation_id)

            def mark_publication() -> None:
                guard()
                record_saved_owner_publication(envelope)

            def settle(
                turn_id: str, input_digest: str,
                result_reference: Mapping[str, Any], expected_revision: int | None,
            ) -> dict[str, Any] | None:
                if (
                    turn_id != root_turn_id
                    or (route.is_reconcile() and expected_revision is None)
                    or (ancestors and result_reference.get("conversation_id")
                        != ancestors[0].payload.get("conversation_id"))
                ):
                    raise AuthorityDenied("native Turn settlement identity changed")
                if saved_owner_publication_possible(envelope):
                    raise HostSavedTurnSettlementUnconfirmed("saved Turn write is unconfirmed")
                guard()
                resources = production_admission.native_resources(reservation_id)
                if (
                    resources.memory_bytes < SAVED_TURN_SETTLEMENT_MINIMUM_MEMORY
                    or (type(expected_revision) is int and expected_revision >= 1 << 64)
                ):
                    return None
                try:
                    result = writer(NativeSavedTurnSettlementRequest(
                        context=envelope.context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        caller=caller,
                        turn_id=turn_id,
                        input_digest=input_digest,
                        expected_revision=expected_revision,
                        result_reference=result_reference,
                        mark_publication_possible=mark_publication,
                    ))
                    guard()
                    return dict(result)
                except Exception as error:
                    if (
                        saved_owner_publication_possible(envelope)
                        or isinstance(error, NativeSavedTurnSettlementPublicationUnconfirmed)
                    ):
                        raise HostSavedTurnSettlementUnconfirmed(
                            "saved Turn write is unconfirmed",
                        ) from None
                    guard()
                    if isinstance(error, (
                        NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                    )):
                        return None
                    if isinstance(error, NativeSavedTurnSettlementFailure):
                        if error.code == "conflict":
                            raise HostSavedTurnSettlementConflict(
                                "saved receipt cannot settle current turn",
                            ) from None
                        if error.code == "not-found":
                            raise KeyError("turn is unknown") from None
                        if error.code == "invalid":
                            raise ValueError("saved Turn settlement is invalid") from None
                        if error.code == "denied":
                            raise PermissionError("saved Turn settlement is denied") from None
                    raise

            return settle

        return borrow

    def confirmation_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[_SavedCompletionRoute, tuple[RequestEnvelope, ...]] | None:
        turn_id = payload.get("turn_id")
        if (
            not isinstance(turn_id, str)
            or set(payload) - {"_session_id"} != {"profile_id", "operation", "turn_id"}
            or payload.get("operation") != "confirm"
            or payload.get("profile_id") != context.profile_id
        ):
            return None
        for route in confirmation_routes.get(context.caller_principal.value, ()):
            ancestors = saved_turn_ancestors(route.turn, parent, turn_id, context.profile_id)
            if ancestors is None:
                continue
            if turn_id != requested_saved_turn_id(
                "saved-reconcile" if route.turn.is_reconcile() else "saved-turn",
                ancestors[0].payload,
            ):
                return None
            return route, ancestors
        return None

    def is_native_conversation_confirmation_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and confirmation_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    def saved_turn_read_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[SavedTurnOrigin, _CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        turn_id = payload.get("turn_id")
        if (
            parent is None
            or set(payload) - {"_session_id"} != {"profile_id", "operation", "turn_id"}
            or payload.get("operation") != "get"
            or payload.get("profile_id") != context.profile_id
            or not is_native_saved_turn_read_identifier(turn_id)
        ):
            return None
        completion = parent.envelope
        lineage = confirmation_lineage(completion.context, completion.payload, parent.parent)
        if lineage is None:
            return None
        route, ancestors = lineage
        if (
            not matches_captured_edge(completion, route.completion)
            or context.caller_principal.value != route.resource.caller.principal_id
            or completion.context.profile_id != context.profile_id
            or completion.payload.get("turn_id") != turn_id
        ):
            return None
        return route.turn.caller, route.resource, (completion, *ancestors)

    def is_native_saved_turn_read_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and saved_turn_read_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    def wrap_native_saved_turn_read(
        contribution: HostProviderContributionV4,
        reader: Callable[[NativeSavedTurnReadRequest], Mapping[str, Any] | None],
    ) -> HostProviderContributionV4:
        """Read the indexed Turn under the signed completion's own Resource lease."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native saved Turn read context is unavailable")
            envelope = invocation.envelope
            context = envelope.context
            parent = invocation.parent_invocation
            lineage = saved_turn_read_lineage(context, payload, parent)
            runtime = native_provider_runtime
            if lineage is None or runtime is None:
                return contribution.invoke(operation_id, payload, invocation)
            caller, edge, ancestors = lineage
            chain = (envelope, *ancestors)
            if (
                operation_id != envelope.operation_id
                or payload is not envelope.payload
                or not matches_captured_edge(envelope, edge)
                or len({item.lease.token for item in chain}) != len(chain)
                or envelope.resource_reservation_id is None
                or any(
                    envelope.resource_reservation_id == item.resource_reservation_id
                    for item in ancestors
                )
                or any(child.deadline_monotonic > ancestor.deadline_monotonic
                       for child, ancestor in zip(chain[:-1], ancestors, strict=True))
            ):
                raise AuthorityDenied("native saved Turn read lineage changed")

            def guard() -> None:
                invocation.assert_current()
                if native_provider_runtime is not runtime:
                    raise AuthorityDenied("native saved Turn read capture changed")
                require_retained_ancestors(envelope, ancestors)
                runtime[1]()
                production_admission.native_resources(envelope.resource_reservation_id)

            def checked_turn(result: Mapping[str, Any]) -> Mapping[str, Any]:
                if len(ancestors) > 2 and result.get("conversation_id") != (
                    ancestors[-1].payload.get("conversation_id")
                ):
                    raise AuthorityDenied("native saved Turn belongs to another conversation")
                return result

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return checked_turn(result)

            guard()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < SAVED_TURN_READ_MINIMUM_MEMORY:
                return legacy_read()
            try:
                result = reader(NativeSavedTurnReadRequest(
                    context=context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    caller=caller,
                    turn_id=payload["turn_id"],
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            except NativeSavedTurnReadFailure as error:
                guard()
                if error.code == "invalid":
                    raise ValueError("persisted turn record is invalid") from None
                if error.code == "denied":
                    raise PermissionError("turn read operation is not permitted") from None
                raise
            guard()
            if result is None:
                raise KeyError("turn is unavailable")
            return checked_turn(result)

        return replace(contribution, invoke=invoke)

    def capture_conversation_confirmation_port(
        writer: Callable[[NativeConversationConfirmationRequest], Mapping[str, Any]],
    ) -> Callable[
        [HostProviderInvocationContextV4], SavedConversationConfirmationPort | None
    ]:
        terminal_fields = (
            "id", "profile_id", "conversation_id", "request_id", "status", "revision",
            "conversation_revision", "input_digest", "result_reference",
        )

        def borrow(
            invocation: HostProviderInvocationContextV4,
        ) -> SavedConversationConfirmationPort | None:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Conversation confirmation context is unavailable")
            envelope = invocation.envelope
            context = envelope.context
            lineage = confirmation_lineage(context, envelope.payload, invocation.parent_invocation)
            runtime = native_provider_runtime
            if lineage is None or runtime is None:
                return None
            route, ancestors = lineage
            chain = (envelope, *ancestors)
            if (
                not matches_captured_edge(envelope, route.completion)
                or len({item.lease.token for item in chain}) != len(chain)
                or any(child.deadline_monotonic > ancestor.deadline_monotonic
                       for child, ancestor in zip(chain[:-1], ancestors, strict=True))
                or any(item.resource_reservation_id == envelope.resource_reservation_id
                       for item in ancestors)
            ):
                raise AuthorityDenied("native Conversation confirmation lineage changed")

            def guard() -> None:
                invocation.assert_current()
                if native_provider_runtime is not runtime:
                    raise AuthorityDenied("native Conversation confirmation capture changed")
                require_retained_ancestors(envelope, ancestors)
                runtime[1]()
                production_admission.native_resources(envelope.resource_reservation_id)

            def mark_publication() -> None:
                guard()
                record_saved_owner_publication(envelope)

            def confirm(terminal: Mapping[str, Any]) -> Mapping[str, Any] | None:
                if terminal.get("id") != envelope.payload["turn_id"] or (
                    route.turn.side_chat is not None
                    and terminal.get("conversation_id") != ancestors[-1].payload.get("conversation_id")
                ):
                    raise AuthorityDenied("native Conversation confirmation Turn changed")
                if saved_owner_publication_possible(envelope):
                    raise HostPublicationUnconfirmed("Conversation confirmation is unconfirmed")
                guard()
                resources = production_admission.native_resources(envelope.resource_reservation_id)
                if (
                    resources.memory_bytes < CONVERSATION_CONFIRMATION_MINIMUM_MEMORY
                    or terminal.get("profile_id") != context.profile_id
                    or terminal.get("status") != "completed"
                    or any(key not in terminal for key in terminal_fields)
                    or any(type(terminal[key]) is not int or not 0 <= terminal[key] < 1 << 63
                           for key in ("revision", "conversation_revision"))
                ):
                    return None
                # Use the credential-free Turn resource's exact fields required
                # by the owner. The completion call supplies only the Turn ID.
                proof = {key: terminal[key] for key in terminal_fields}
                try:
                    result = writer(NativeConversationConfirmationRequest(
                        context=context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        caller=route.turn.caller,
                        terminal=proof,
                        mark_publication_possible=mark_publication,
                    ))
                    guard()
                    return result
                except Exception as error:
                    if (
                        saved_owner_publication_possible(envelope)
                        or isinstance(error, NativeConversationConfirmationPublicationUnconfirmed)
                    ):
                        raise HostPublicationUnconfirmed(
                            "Conversation confirmation is unconfirmed",
                        ) from None
                    guard()
                    if isinstance(error, (
                        NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                    )):
                        return None
                    if isinstance(error, NativeConversationConfirmationFailure):
                        if error.code == "invalid":
                            raise ValueError("Conversation confirmation input is invalid") from None
                        if error.code == "denied":
                            raise PermissionError("Conversation confirmation is denied") from None
                    raise

            return confirm

        return borrow

    def saved_receipt_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[SavedTurnOrigin, _CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        turn_id = payload.get("turn_id")
        if (
            payload.get("operation") != "saved_receipt"
            or payload.get("profile_id") != context.profile_id
            or set(payload) - {"_session_id"} != {"profile_id", "operation", "turn_id"}
            or not isinstance(turn_id, str)
            or len(turn_id) > SAVED_RECEIPT_MAX_ID_CHARS
        ):
            return None
        try:
            turn_id.encode("utf-8", errors="strict")
        except UnicodeEncodeError:
            return None
        for route, receipt in saved_receipt_routes.get(context.caller_principal.value, ()):
            ancestors = saved_turn_ancestors(route, parent, turn_id, context.profile_id)
            if ancestors is None:
                continue
            return route.caller, receipt, ancestors
        return None

    def is_native_saved_receipt_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and saved_receipt_lineage(
            context, payload,
            parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    def wrap_native_saved_receipt(
        contribution: HostProviderContributionV4,
        reader: Callable[[NativeSavedReceiptRequest], Mapping[str, Any]],
    ) -> HostProviderContributionV4:
        """Borrow the exact saved receipt edge under its live signed Turn parent."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native saved receipt context is unavailable")
            envelope = invocation.envelope
            context = envelope.context
            lineage = saved_receipt_lineage(
                context, payload, invocation.parent_invocation,
            )
            pinned_runtime = native_provider_runtime
            if lineage is None or pinned_runtime is None:
                return contribution.invoke(operation_id, payload, invocation)
            caller, edge, ancestors = lineage
            chain = (envelope, *ancestors)
            if (
                operation_id != envelope.operation_id
                or payload is not envelope.payload
                or not matches_captured_edge(envelope, edge)
                or len({item.lease.token for item in chain}) != len(chain)
                or any(child.deadline_monotonic > ancestor.deadline_monotonic
                       for child, ancestor in zip(chain[:-1], ancestors, strict=True))
                or any(item.resource_reservation_id == envelope.resource_reservation_id
                       for item in ancestors)
            ):
                raise AuthorityDenied("native saved receipt lineage changed")

            def guard() -> None:
                invocation.assert_current()
                if native_provider_runtime is not pinned_runtime:
                    raise AuthorityDenied("native saved receipt capture changed")
                require_retained_ancestors(envelope, ancestors)
                pinned_runtime[1]()
                production_admission.native_resources(envelope.resource_reservation_id)

            def checked_reply(result: Mapping[str, Any]) -> Mapping[str, Any]:
                if len(ancestors) > 1:
                    receipt = result.get("receipt")
                    if receipt is not None and (
                        not isinstance(receipt, Mapping)
                        or receipt.get("conversation_id") != ancestors[1].payload.get("conversation_id")
                    ):
                        raise AuthorityDenied("native saved receipt belongs to another conversation")
                return result

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return checked_reply(result)

            guard()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < SAVED_RECEIPT_MINIMUM_MEMORY:
                return legacy_read()
            try:
                result = reader(NativeSavedReceiptRequest(
                    context=context,
                    runtime_instance=pinned_runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    caller=caller,
                    turn_id=payload["turn_id"],
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            except NativeSavedReceiptFailure as error:
                guard()
                if error.code == "invalid":
                    raise ValueError(
                        "conversation or message identifier is invalid",
                    ) from None
                if error.code == "denied":
                    raise PermissionError(
                        "conversation read operation is denied",
                    ) from None
                raise
            guard()
            return checked_reply(result)

        return replace(contribution, invoke=invoke)

    model_resolve_routes: dict[
        tuple[str, str], tuple[ModelResolveRole, tuple[_CapturedPlanEdge, ...]]
    ] = {}
    ai_routing_routes: dict[
        tuple[str, str], tuple[ModelResolveRole, tuple[_CapturedPlanEdge, ...]]
    ] = {}
    gateway_result_routes: dict[
        tuple[str, str, str], tuple[ModelResolveRole, tuple[_CapturedPlanEdge, ...]]
    ] = {}
    gateway_policy_routes: dict[
        tuple[str, str, str], tuple[ModelResolveRole, tuple[_CapturedPlanEdge, ...]]
    ] = {}
    reviewer_quote_projection_keys: set[tuple[str, str, str]] = set()
    if reviewer_quote_result_captured and reviewer_quote_edge is not None:
        reviewer_quote_projection_keys.add((
            *reviewer_quote_edge.binding_key[1:],
            reviewer_quote_edge.target.principal_id,
        ))
    reviewer_generate_projection_keys: set[tuple[str, str, str]] = set()
    if reviewer_generate_result_captured and reviewer_generate_edge is not None:
        reviewer_generate_projection_keys.add((
            *reviewer_generate_edge.binding_key[1:],
            reviewer_generate_edge.target.principal_id,
        ))
    stream_operation = "rumi_ai_stream_pack.ai-stream-normalize"
    usage_pack = "rumi_ai_usage_pack"
    usage_operations = {
        role: f"{usage_pack}.ai-usage-cost.{role}" for role in ("generate", "stream")
    }
    tool_bridge_pack = "rumi_ai_tool_bridge_pack"
    tool_intent_operations = {
        role: f"{tool_bridge_pack}.ai-tool-intent-normalize.{role}"
        for role in ("generate", "stream")
    }
    pipeline_pack = "rumi_ai_pipeline_pack"
    prepare_operations = {
        role: f"{pipeline_pack}.ai-request-prepare.{role}"
        for role in ("generate", "stream")
    }
    failover_operation = f"{pipeline_pack}.ai-failover-decide.generate"
    pipeline_operations: dict[str, AiPipelineStep] = {
        **dict.fromkeys(prepare_operations.values(), "prepare"),
        failover_operation: "failover",
    }

    def ai_gateway_child_kind(operation_id: str) -> str:
        if operation_id == stream_operation:
            return "AI stream normalization"
        if operation_id in usage_operations.values():
            return "AI Usage Cost"
        if operation_id in tool_intent_operations.values():
            return "AI tool intent normalization"
        if operation_id in pipeline_operations:
            return "AI pipeline"
        return "AI routing"

    append_function = "rumi_conversation_store_pack.conversation-store.message-manage"
    append_operation = (
        "tobkiri.action.message.manage.v1",
        "rumi_conversation_store_pack.message-manage",
    )
    append_routes: dict[ConversationAppendCaller, tuple[_CapturedPlanEdge, ...]] = {}

    def capture_append_route(
        caller: ConversationAppendCaller, parents: tuple[_CapturedPlanEdge, ...],
    ) -> None:
        message_edge = select_original_chat_edge(
            {parents[0].target.principal_id}, "rumi_conversation_store_pack",
            *append_operation, append_function, EffectClass.PRIVILEGED,
        )
        if message_edge is not None:
            append_routes[caller] = (message_edge, *parents)

    if (
        native_append_writers["saved-turn"] is not None
        and ordinary_turn_edge is not None and ordinary_orchestration_edge is not None
    ):
        capture_append_route("saved-turn", (ordinary_orchestration_edge, ordinary_turn_edge))

    if (
        native_append_writers["side-chat"] is not None
        and side_chat_edge is not None and side_chat_turn_edge is not None
    ):
        saved = select_original_orchestration(side_chat_turn_edge)
        if saved is not None:
            capture_append_route("side-chat", (saved, side_chat_turn_edge, side_chat_edge))

    turn_edge, orchestration_edge = ordinary_turn_edge, ordinary_orchestration_edge
    if (
        turn_edge is not None and orchestration_edge is not None
        and (
            native_model_resolve_reader is not None
            or native_ai_routing_evaluator is not None
            or native_ai_stream_result_normalizer is not None
            or native_ai_usage_cost_calculator is not None
            or native_ai_tool_intents_normalizer is not None
            or native_ai_pipeline_evaluator is not None
            or native_ai_gateway_result_projector is not None
            or native_ai_gateway_quote_result_projector is not None
            or native_ai_gateway_policy_projector is not None
        )
    ):
        for role, gateway_contract, gateway_kind, call_kind in gateway_roles:
            gateway_id = f"{gateway_pack}.ai-gateway.{gateway_kind}"
            gateway_edge = select_original_chat_edge(
                {orchestration_edge.target.principal_id}, gateway_pack,
                gateway_contract, gateway_id, gateway_id, EffectClass.PRIVILEGED,
            )
            if gateway_edge is None:
                continue
            gateway_principal = gateway_edge.target.principal_id
            parents = (gateway_edge, orchestration_edge, turn_edge)
            gateway_key = (*gateway_edge.binding_key[1:], gateway_principal)
            if native_ai_gateway_result_projector is not None and role in (
                "generate", "stream",
            ):
                gateway_result_routes[gateway_key] = role, parents
            if (
                native_ai_gateway_quote_result_projector is not None
                and role == "quote-generate"
                and gateway_edge.target.function_implementation_digest
                == original_quote_implementation
                and gateway_edge.resolved_binding.operation.revision_digest
                == original_quote_revision
            ):
                gateway_result_routes[gateway_key] = role, parents
            if (
                native_ai_gateway_policy_projector is not None
                and role != "quote-stream"
            ):
                # Both quote roles use one signed edge. The live quote envelope
                # selects the role at admission and when borrowing projection.
                gateway_policy_routes[gateway_key] = role, parents
            if native_model_resolve_reader is not None:
                model_operation = f"{NATIVE_MODEL_SETTINGS_OPERATION}.{call_kind}"
                model_edge = select_original_chat_edge(
                    {gateway_principal}, NATIVE_MODEL_SETTINGS_PACK,
                    NATIVE_MODEL_SETTINGS_CONTRACT, model_operation,
                    NATIVE_MODEL_SETTINGS_FUNCTION, EffectClass.READ,
                )
                if model_edge is not None:
                    model_resolve_routes[gateway_principal, model_operation] = (
                        role, (model_edge, *parents),
                    )
            if native_ai_routing_evaluator is not None:
                router_pack = "rumi_ai_routing_pack"
                router_operation = f"{router_pack}.ai-route.{call_kind}"
                router_edge = select_original_chat_edge(
                    {gateway_principal}, router_pack, "tobkiri.service.ai.route.v1",
                    router_operation, f"{router_pack}.ai-routing.default",
                    EffectClass.PRIVILEGED,
                )
                if router_edge is not None:
                    ai_routing_routes[gateway_principal, router_operation] = (
                        role, (router_edge, *parents),
                    )
            if role == "stream" and native_ai_stream_result_normalizer is not None:
                stream_edge = select_original_chat_edge(
                    {gateway_principal}, "rumi_ai_stream_pack",
                    "tobkiri.service.ai.stream.normalize.v1", stream_operation,
                    "rumi_ai_stream_pack.ai-stream.normalize", EffectClass.PRIVILEGED,
                )
                if stream_edge is not None:
                    ai_routing_routes[gateway_principal, stream_operation] = (
                        role, (stream_edge, *parents),
                    )
            usage_operation = usage_operations.get(role)
            if native_ai_usage_cost_calculator is not None and usage_operation:
                usage_edge = select_original_chat_edge(
                    {gateway_principal}, usage_pack, "tobkiri.service.ai.usage.cost.v1",
                    usage_operation, f"{usage_pack}.ai-usage.cost",
                    EffectClass.PRIVILEGED,
                )
                if usage_edge is not None:
                    ai_routing_routes[gateway_principal, usage_operation] = (
                        role, (usage_edge, *parents),
                    )
            tool_intent_operation = tool_intent_operations.get(role)
            if native_ai_tool_intents_normalizer is not None and tool_intent_operation:
                tool_intent_edge = select_original_chat_edge(
                    {gateway_principal}, tool_bridge_pack,
                    "tobkiri.service.ai.tool_intent.normalize.v1",
                    tool_intent_operation, f"{tool_bridge_pack}.ai-tool-bridge.normalize",
                    EffectClass.PRIVILEGED,
                )
                if tool_intent_edge is not None:
                    ai_routing_routes[gateway_principal, tool_intent_operation] = (
                        role, (tool_intent_edge, *parents),
                    )
            if native_ai_pipeline_evaluator is not None:
                prepare_operation = prepare_operations[call_kind]
                prepare_edge = select_original_chat_edge(
                    {gateway_principal}, pipeline_pack,
                    "tobkiri.service.ai.request.prepare.v1", prepare_operation,
                    f"{pipeline_pack}.ai-pipeline.prepare", EffectClass.PRIVILEGED,
                )
                if prepare_edge is not None:
                    ai_routing_routes[gateway_principal, prepare_operation] = (
                        role, (prepare_edge, *parents),
                    )
                if role == "generate":
                    failover_edge = select_original_chat_edge(
                        {gateway_principal}, pipeline_pack,
                        "tobkiri.service.ai.failover.decide.v1", failover_operation,
                        f"{pipeline_pack}.ai-pipeline.failover",
                        EffectClass.PRIVILEGED,
                    )
                    if failover_edge is not None:
                        ai_routing_routes[gateway_principal, failover_operation] = (
                            role, (failover_edge, *parents),
                        )

    gateway_projection_keys = (
        gateway_result_routes.keys()
        | gateway_policy_routes.keys()
        | reviewer_quote_projection_keys
        | reviewer_generate_projection_keys
    )

    def saved_append_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
    ) -> tuple[ConversationAppendCaller, _CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        if (
            set(payload) - {"_session_id"} != {
                "profile_id", "operation", "conversation_id",
                "expected_conversation_revision", "message", "saved_input",
            }
            or payload["operation"] != "append_saved"
            or payload["profile_id"] != context.profile_id
        ):
            return None
        initial = payload["saved_input"]
        request = initial.get("request") if isinstance(initial, Mapping) else None
        if (
            not isinstance(request, Mapping)
            or request.get("conversation_id") != payload["conversation_id"]
        ):
            return None
        for caller, (message_edge, *parent_edges) in append_routes.items():
            if context.caller_principal.value != message_edge.caller.principal_id:
                continue
            ancestors = match_captured_ancestors(parent, parent_edges)
            if ancestors is None:
                continue
            turn_id = requested_saved_turn_id("saved-turn", ancestors[1].payload)
            if turn_id is None or request.get("turn_id") != turn_id:
                return None
            if caller == "side-chat":
                side = ancestors[2].payload
                if (
                    side.get("operation") != "send"
                    or side.get("turn_id") != turn_id
                    or side.get("conversation_id") != payload["conversation_id"]
                ):
                    return None
            return caller, message_edge, ancestors
        return None

    def is_native_saved_append_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        return native_provider_runtime is not None and saved_append_lineage(
            context, payload, parent_invocation_scopes.lookup(context.caller_session_id),
        ) is not None

    def borrow_saved_append_port(
        invocation: HostProviderInvocationContextV4,
    ) -> SavedMessageAppendPort | None:
        if type(invocation) is not _HostInvocation:
            raise AuthorityDenied("native saved append context is unavailable")
        envelope = invocation.envelope
        payload = envelope.payload
        parent = invocation.parent_invocation
        lineage = saved_append_lineage(envelope.context, payload, parent)
        runtime = native_provider_runtime
        if lineage is None or runtime is None:
            return None
        caller, edge, ancestors = lineage
        writer = native_append_writers[caller]
        chain = (envelope, *ancestors)
        if (
            writer is None or parent is None or not matches_captured_edge(envelope, edge)
            or len({item.lease.token for item in chain}) != len(chain)
            or any(
                child.deadline_monotonic > ancestor.deadline_monotonic
                for child, ancestor in zip(chain[:-1], ancestors, strict=True)
            )
            or any(envelope.resource_reservation_id == item.resource_reservation_id
                   for item in ancestors)
        ):
            raise AuthorityDenied("native saved append lineage changed")

        def guard() -> None:
            invocation.assert_current()
            if native_provider_runtime is not runtime:
                raise AuthorityDenied("native saved append capture changed")
            require_retained_ancestors(envelope, ancestors)
            runtime[1]()
            production_admission.native_resources(envelope.resource_reservation_id)

        def mark_publication() -> None:
            guard()
            record_saved_owner_publication(envelope)

        def append() -> Mapping[str, Any] | None:
            if saved_owner_publication_possible(envelope):
                raise HostPublicationUnconfirmed("Conversation append is unconfirmed")
            guard()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            revision = payload["expected_conversation_revision"]
            if (
                resources.memory_bytes < CONVERSATION_APPEND_MINIMUM_MEMORY
                or type(revision) is not int or not 1 <= revision < 1 << 63
            ):
                return None
            initial = payload["saved_input"]
            if canonical_digest(initial) != canonical_digest(parent.public_payload()):
                raise AuthorityDenied("native saved append input changed")
            message = dict(payload["message"])
            # The original owner chooses a missing message timestamp before
            # taking the physical lock. The guest chooses lifecycle and
            # conversation write times inside that lock.
            if not message.get("created_at") and not message.get("timestamp"):
                message["created_at"] = int(time.time() * 1000)
            request = {
                "conversation_id": payload["conversation_id"],
                "expected_conversation_revision": revision,
                "message": message,
                "saved_input": initial,
            }
            try:
                result = writer(NativeConversationAppendRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    request=request,
                    mark_publication_possible=mark_publication,
                    caller=caller,
                ))
                guard()
                return result
            except Exception as error:
                if (
                    saved_owner_publication_possible(envelope)
                    or isinstance(error, NativeConversationAppendPublicationUnconfirmed)
                ):
                    raise HostPublicationUnconfirmed(
                        "Conversation append is unconfirmed",
                    ) from None
                guard()
                if isinstance(error, (
                    NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
                )):
                    return None
                if isinstance(error, NativeConversationAppendFailure):
                    if error.code == "invalid":
                        raise ValueError("Conversation append input is invalid") from None
                    if error.code == "denied":
                        raise PermissionError("Conversation append is denied") from None
                    if error.code == "not-found":
                        raise KeyError("Conversation append owner is unavailable") from None
                raise

        return append

    def match_captured_ancestors(
        parent: CapturedInvocationScopeV4 | None,
        parent_edges: Sequence[_CapturedPlanEdge],
    ) -> tuple[RequestEnvelope, ...] | None:
        ancestors: list[RequestEnvelope] = []
        for edge in parent_edges:
            if parent is None or not matches_captured_edge(parent.envelope, edge):
                return None
            ancestors.append(parent.envelope)
            parent = parent.parent
        return tuple(ancestors) if parent is None else None

    def require_retained_ancestors(
        child: RequestEnvelope, ancestors: Sequence[RequestEnvelope],
    ) -> None:
        for ancestor in ancestors:
            retained = parent_invocation_scopes.lookup(child.context.caller_session_id)
            if retained is None or retained.envelope is not ancestor:
                raise AuthorityDenied("native saved operation parent changed")
            child = ancestor
        if parent_invocation_scopes.lookup(child.context.caller_session_id) is not None:
            raise AuthorityDenied("native saved operation root changed")

    def gateway_projection_role(
        role: ModelResolveRole, payload: Mapping[str, Any],
    ) -> ModelResolveRole | None:
        if role != "quote-generate":
            return role
        mode = payload.get("delivery_mode", "buffered")
        if mode == "buffered":
            return "quote-generate"
        if mode == "incremental":
            return "quote-stream"
        return None

    def reviewer_quote_parent_scope_matches(
        parent: CapturedInvocationScopeV4 | None,
    ) -> bool:
        if parent is None:
            return False
        envelope = parent.envelope
        saved_parent = (
            reviewer_saved_complete is not None
            and envelope.context.profile_id == profile_id
            and matches_captured_edge(envelope, reviewer_saved_complete)
        )
        capabilities_parent = matches_reviewer_capabilities_root(
            envelope, parent.parent,
        )
        return saved_parent or capabilities_parent

    def reviewer_generate_parent_scope_matches(
        parent: CapturedInvocationScopeV4 | None,
    ) -> bool:
        return (
            parent is not None
            and reviewer_saved_complete is not None
            and parent.envelope.context.profile_id == profile_id
            and matches_captured_edge(parent.envelope, reviewer_saved_complete)
        )

    def reviewer_quote_dispatch_identity(
        context: RequestContext,
        payload: Mapping[str, Any],
        *,
        envelope: RequestEnvelope | None = None,
    ) -> ReviewerDispatchIdentity | None:
        edge = reviewer_quote_edge
        registry = reviewer_dispatches
        if (
            native_provider_runtime is None
            or native_ai_gateway_reviewer_quote_result_projector is None
            or edge is None
            or registry is None
            or context.profile_id != profile_id
            or context.caller_principal.value != edge.caller.principal_id
            or payload.get("delivery_mode") != "buffered"
            or gateway_projection_role("quote-generate", payload) != "quote-generate"
        ):
            return None
        requirements = payload.get("requirements")
        if (
            not isinstance(requirements, Mapping)
            or requirements.get("request_surface") != REVIEW_SURFACE
            or requirements.get("tool_calling") is not False
        ):
            return None
        identity = registry.lookup(context.caller_session_id)
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if (
            identity is None
            or identity.target_pair != QUOTE_TARGET
            or not registry.accepts(QUOTE_TARGET)
            or not identity.matches_admission(context, payload)
            or parent is None
            or parent is not identity.parent_scope
            or parent_invocation_scopes.lookup(identity.resolved_session_id)
            is not parent
            or not reviewer_quote_parent_scope_matches(parent)
            or (envelope is not None and (
                not matches_captured_edge(envelope, edge)
                or not identity.matches(envelope)
            ))
        ):
            return None
        return identity

    def is_native_reviewer_gateway_quote_projection_route(
        context: RequestContext,
        payload: Mapping[str, Any],
    ) -> bool:
        return reviewer_quote_dispatch_identity(context, payload) is not None

    def reviewer_generate_dispatch_identity(
        context: RequestContext,
        payload: Mapping[str, Any],
        *,
        envelope: RequestEnvelope | None = None,
    ) -> ReviewerDispatchIdentity | None:
        edge = reviewer_generate_edge
        registry = reviewer_dispatches
        requirements = payload.get("requirements")
        route = payload.get("route_binding")
        if (
            native_provider_runtime is None
            or native_ai_gateway_reviewer_generate_result_projector is None
            or edge is None
            or registry is None
            or context.profile_id != profile_id
            or context.caller_principal.value != edge.caller.principal_id
            or payload.get("allow_failover") is not False
            or payload.get("tools") != []
            or not isinstance(payload.get("request_id"), str)
            or not payload.get("request_id")
            or payload.get("model_profile_id") != payload.get("model_reference")
            or not isinstance(requirements, Mapping)
            or requirements.get("request_surface") != REVIEW_SURFACE
            or requirements.get("tool_calling") is not False
            or not isinstance(route, Mapping)
            or requirements.get("preferred_model_id") != route.get("model_id")
            or requirements.get("preferred_provider_instance_id")
            != route.get("provider_instance_id")
        ):
            return None
        identity = registry.lookup(context.caller_session_id)
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if (
            identity is None
            or identity.target_pair != GENERATE_TARGET
            or not registry.accepts_generate_result(GENERATE_TARGET)
            or not identity.matches_admission(context, payload)
            or parent is None
            or parent is not identity.parent_scope
            or parent_invocation_scopes.lookup(identity.resolved_session_id)
            is not parent
            or not reviewer_generate_parent_scope_matches(parent)
            or (envelope is not None and (
                not matches_captured_edge(envelope, edge)
                or not identity.matches(envelope)
            ))
        ):
            return None
        return identity

    def is_native_reviewer_gateway_generate_projection_route(
        context: RequestContext,
        payload: Mapping[str, Any],
    ) -> bool:
        return reviewer_generate_dispatch_identity(context, payload) is not None

    def is_native_gateway_projection_route(
        context: RequestContext,
        payload: Mapping[str, Any],
        *,
        role: ModelResolveRole,
        edges: tuple[_CapturedPlanEdge, ...],
    ) -> bool:
        return (
            native_provider_runtime is not None
            and context.caller_principal.value == edges[0].caller.principal_id
            and gateway_projection_role(role, payload) is not None
            and match_captured_ancestors(
                parent_invocation_scopes.lookup(context.caller_session_id), edges[1:],
            ) is not None
        )

    def borrow_gateway_projection(
        invocation: _HostInvocation,
        *,
        policy: bool = False,
    ) -> Callable[[Mapping[str, Any]], Mapping[str, Any] | None] | None:
        runtime = native_provider_runtime
        if runtime is None:
            return None
        envelope = invocation.envelope
        routes = gateway_policy_routes if policy else gateway_result_routes
        route = routes.get((
            envelope.contract_id,
            envelope.operation_id,
            envelope.target_principal.value,
        ))
        if route is None:
            return None
        captured_role, (gateway_edge, *parent_edges) = route
        role = gateway_projection_role(captured_role, envelope.payload)
        if policy:
            projector = native_ai_gateway_policy_projector
        elif captured_role == "quote-generate":
            projector = native_ai_gateway_quote_result_projector
        else:
            projector = native_ai_gateway_result_projector
        if role is None or projector is None:
            return None
        ancestors = match_captured_ancestors(
            invocation.parent_invocation, parent_edges,
        )
        if ancestors is None or not matches_captured_edge(envelope, gateway_edge):
            return None

        chain = (envelope, *ancestors)
        reservation = envelope.resource_reservation_id
        if (
            len({item.lease.token for item in chain}) != len(chain)
            or any(reservation == item.resource_reservation_id for item in ancestors)
            or any(
                child.deadline_monotonic > parent.deadline_monotonic
                for child, parent in zip(chain, ancestors)
            )
        ):
            raise AuthorityDenied("native AI Gateway projection lineage changed")

        def guard() -> None:
            invocation.assert_current()
            for child, parent in zip(chain, ancestors):
                retained = parent_invocation_scopes.lookup(
                    child.context.caller_session_id,
                )
                if retained is None or retained.envelope is not parent:
                    raise AuthorityDenied("native AI Gateway projection parent changed")
            if (
                native_provider_runtime is not runtime
                or parent_invocation_scopes.lookup(
                    ancestors[-1].context.caller_session_id,
                ) is not None
            ):
                raise AuthorityDenied("native AI Gateway projection capture changed")
            runtime[1]()
            production_admission.native_resources(reservation)

        def project(request: Mapping[str, Any]) -> Mapping[str, Any] | None:
            guard()
            if not isinstance(request, Mapping) or (
                not policy and request.get("role") != role
            ):
                raise NativeAiRoutingFailure("invalid")
            if production_admission.native_resources(reservation).memory_bytes < (
                AI_ROUTING_MINIMUM_MEMORY
            ):
                return None
            try:
                result = projector(NativeAiRoutingRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    role=role,
                    input=request,
                    gateway_result=not policy,
                    gateway_policy=policy,
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return None
            finally:
                guard()
            return result

        return project

    def borrow_reviewer_gateway_quote_projection(
        invocation: _HostInvocation,
    ) -> Callable[[Mapping[str, Any]], Mapping[str, Any] | None] | None:
        runtime = native_provider_runtime
        envelope = invocation.envelope
        edge = reviewer_quote_edge
        identity = reviewer_quote_dispatch_identity(
            envelope.context, envelope.payload, envelope=envelope,
        )
        if runtime is None or edge is None or identity is None:
            return None
        reservation = envelope.resource_reservation_id
        parent = identity.parent_scope
        parent_envelope = parent.envelope
        invocation.assert_current()
        if (
            envelope.lease.token == parent_envelope.lease.token
            or envelope.resource_reservation_id is None
            or (
                parent_envelope.resource_reservation_id is not None
                and envelope.resource_reservation_id
                == parent_envelope.resource_reservation_id
            )
            or envelope.deadline_monotonic > parent_envelope.deadline_monotonic
            or envelope.cancellation_requested
            is not parent_envelope.cancellation_requested
        ):
            raise AuthorityDenied("native reviewer Quote parent lease changed")
        parent.assert_current()
        production_admission.native_resources(envelope.resource_reservation_id)

        def guard() -> None:
            invocation.assert_current()
            if (
                native_provider_runtime is not runtime
                or reviewer_dispatches is None
                or reviewer_dispatches.lookup(identity.resolved_session_id)
                is not identity
                or identity.parent_scope is not parent
                or parent_invocation_scopes.lookup(identity.resolved_session_id)
                is not parent
                or invocation.parent_invocation is not parent
                or not reviewer_quote_parent_scope_matches(parent)
                or not identity.matches(envelope)
                or not matches_captured_edge(envelope, edge)
            ):
                raise AuthorityDenied("native reviewer Quote dispatch changed")
            parent.assert_current()
            runtime[1]()
            production_admission.native_resources(reservation)

        def project(request: Mapping[str, Any]) -> Mapping[str, Any] | None:
            guard()
            if (
                not isinstance(request, Mapping)
                or request.keys() != {"role", "value"}
                or request.get("role") != "quote-generate"
            ):
                raise NativeAiRoutingFailure("invalid")
            if production_admission.native_resources(reservation).memory_bytes < (
                AI_ROUTING_MINIMUM_MEMORY
            ):
                return None
            try:
                result = native_ai_gateway_reviewer_quote_result_projector(
                    NativeAiRoutingRequest(
                        context=envelope.context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        role="quote-generate",
                        input=request,
                        gateway_result=False,
                        reviewer_quote_result=True,
                    )
                )
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return None
            finally:
                guard()
            return result

        return project

    def borrow_reviewer_gateway_generate_projection(
        invocation: _HostInvocation,
    ) -> Callable[[Mapping[str, Any]], Mapping[str, Any] | None] | None:
        runtime = native_provider_runtime
        envelope = invocation.envelope
        edge = reviewer_generate_edge
        identity = reviewer_generate_dispatch_identity(
            envelope.context, envelope.payload, envelope=envelope,
        )
        if runtime is None or edge is None or identity is None:
            return None
        reservation = envelope.resource_reservation_id
        parent = identity.parent_scope
        parent_envelope = parent.envelope
        invocation.assert_current()
        if (
            envelope.lease.token == parent_envelope.lease.token
            or reservation is None
            or (
                parent_envelope.resource_reservation_id is not None
                and reservation == parent_envelope.resource_reservation_id
            )
            or envelope.deadline_monotonic > parent_envelope.deadline_monotonic
            or envelope.cancellation_requested
            is not parent_envelope.cancellation_requested
        ):
            raise AuthorityDenied("native reviewer Generate parent lease changed")
        parent.assert_current()
        production_admission.native_resources(reservation)

        def guard() -> None:
            invocation.assert_current()
            if (
                native_provider_runtime is not runtime
                or reviewer_dispatches is None
                or reviewer_dispatches.lookup(identity.resolved_session_id)
                is not identity
                or identity.parent_scope is not parent
                or parent_invocation_scopes.lookup(identity.resolved_session_id)
                is not parent
                or invocation.parent_invocation is not parent
                or not reviewer_generate_parent_scope_matches(parent)
                or not identity.matches(envelope)
                or not matches_captured_edge(envelope, edge)
            ):
                raise AuthorityDenied("native reviewer Generate dispatch changed")
            parent.assert_current()
            runtime[1]()
            production_admission.native_resources(reservation)

        def project(request: Mapping[str, Any]) -> Mapping[str, Any] | None:
            guard()
            route = envelope.payload.get("route_binding")
            candidate = (
                request.get("candidate") if isinstance(request, Mapping) else None
            )
            expected_candidate = (
                {
                    key: route[key]
                    for key in (
                        "model_id",
                        "provider_instance_id",
                        "catalog_provider_instance_id",
                        "catalog_revision",
                    )
                }
                if isinstance(route, Mapping)
                and all(key in route for key in (
                    "model_id",
                    "provider_instance_id",
                    "catalog_provider_instance_id",
                    "catalog_revision",
                ))
                else None
            )
            if (
                not isinstance(request, Mapping)
                or request.keys() != {"role", "value", "request_id", "candidate"}
                or request.get("role") != "generate"
                or request.get("request_id") != envelope.payload.get("request_id")
                or not isinstance(candidate, Mapping)
                or candidate.keys() != {
                    "model_id",
                    "provider_instance_id",
                    "catalog_provider_instance_id",
                    "catalog_revision",
                }
                or any(type(value) is not str for value in candidate.values())
                or expected_candidate is None
                or dict(candidate) != expected_candidate
            ):
                raise NativeAiRoutingFailure("invalid")
            if production_admission.native_resources(reservation).memory_bytes < (
                AI_ROUTING_MINIMUM_MEMORY
            ):
                return None
            try:
                result = native_ai_gateway_reviewer_generate_result_projector(
                    NativeAiRoutingRequest(
                        context=envelope.context,
                        runtime_instance=runtime[0],
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        role="generate",
                        input=request,
                        gateway_result=False,
                        reviewer_generate_result=True,
                    )
                )
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return None
            finally:
                guard()
            return result

        return project

    def wrap_native_gateway_quote(contribution: Any) -> Any:
        from core_runtime.bootstrap.native_gateway_quote_v4 import project_gateway_quote
        from ecosystem.rumi_ai_gateway_pack.runtime import route_quote

        original = contribution.invoke

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: Any,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                return original(operation_id, payload, invocation)
            if operation_id != route_quote.FUNCTION_ID:
                raise PermissionError("AI Gateway operation identity is invalid")
            client = invocation.contract_client(
                allowed_contract_ids=route_quote._CONTRACTS,
                consumer_pack_id=gateway_pack,
            )
            project = client.host_gateway_result
            if project is None:
                project = borrow_reviewer_gateway_quote_projection(invocation)
            if project is None:
                return original(operation_id, payload, invocation)
            return project_gateway_quote(client, payload, project)

        return replace(contribution, invoke=invoke)

    def model_resolve_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
        operation_id: str,
    ) -> tuple[ModelResolveRole, _CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        route = model_resolve_routes.get((context.caller_principal.value, operation_id))
        if (
            route is None
            or set(payload) != {"identifier"}
            or not is_canonical_model_resolve_identifier(payload["identifier"])
        ):
            return None
        role, (model_edge, *parent_edges) = route
        ancestors = match_captured_ancestors(parent, parent_edges)
        return (role, model_edge, ancestors) if ancestors is not None else None

    def is_native_model_resolve_route(
        context: RequestContext, payload: Mapping[str, Any], *, operation_id: str,
    ) -> bool:
        return native_provider_runtime is not None and model_resolve_lineage(
            context, payload,
            parent_invocation_scopes.lookup(context.caller_session_id),
            operation_id,
        ) is not None

    def wrap_native_model_resolve(
        contribution: HostProviderContributionV4,
        reader: Callable[[NativeModelResolveRequest], Mapping[str, Any]],
    ) -> HostProviderContributionV4:
        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Model Resolve context is unavailable")
            envelope = invocation.envelope
            lineage = model_resolve_lineage(
                envelope.context, payload, invocation.parent_invocation, operation_id,
            )
            pinned_runtime = native_provider_runtime
            if lineage is None or pinned_runtime is None:
                return contribution.invoke(operation_id, payload, invocation)
            role, model_edge, ancestors = lineage
            if (
                payload is not envelope.payload
                or not matches_captured_edge(envelope, model_edge)
                or any(
                    envelope.lease.token == ancestor.lease.token
                    for ancestor in ancestors
                )
                or envelope.deadline_monotonic > ancestors[0].deadline_monotonic
                or any(
                    envelope.resource_reservation_id == ancestor.resource_reservation_id
                    for ancestor in ancestors
                )
            ):
                raise AuthorityDenied("native Model Resolve lineage changed")

            def guard() -> None:
                invocation.assert_current()
                child = envelope
                for ancestor in ancestors:
                    retained = parent_invocation_scopes.lookup(
                        child.context.caller_session_id,
                    )
                    if retained is None or retained.envelope is not ancestor:
                        raise AuthorityDenied("native Model Resolve parent changed")
                    child = ancestor
                if (
                    native_provider_runtime is not pinned_runtime
                    or parent_invocation_scopes.lookup(child.context.caller_session_id)
                    is not None
                ):
                    raise AuthorityDenied("native Model Resolve capture changed")
                pinned_runtime[1]()
                production_admission.native_resources(envelope.resource_reservation_id)

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            resources = production_admission.native_resources(
                envelope.resource_reservation_id,
            )
            if resources.memory_bytes < MODEL_RESOLVE_MINIMUM_MEMORY:
                return legacy_read()
            try:
                result = reader(NativeModelResolveRequest(
                    context=envelope.context,
                    runtime_instance=pinned_runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    role=role,
                    identifier=payload["identifier"],
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            except NativeModelResolveFailure as error:
                guard()
                if error.code == "not-found":
                    raise KeyError("model profile or alias is unknown") from None
                if error.code == "invalid":
                    raise ValueError("model registry identifier is invalid") from None
                if error.code == "denied":
                    raise PermissionError("model registry resolve is denied") from None
                raise
            guard()
            return result

        return replace(contribution, invoke=invoke)

    def ai_routing_lineage(
        context: RequestContext,
        payload: Mapping[str, Any],
        parent: CapturedInvocationScopeV4 | None,
        operation_id: str,
    ) -> tuple[ModelResolveRole, _CapturedPlanEdge, tuple[RequestEnvelope, ...]] | None:
        route = ai_routing_routes.get((context.caller_principal.value, operation_id))
        if route is None:
            return None
        if operation_id == stream_operation:
            matches_input = payload.keys() == {"request_id", "provider_attempt", "value"}
        elif operation_id in usage_operations.values():
            matches_input = payload.keys() == AI_USAGE_COST_INPUT_FIELDS
        elif operation_id in tool_intent_operations.values():
            matches_input = payload.keys() == AI_TOOL_INTENTS_INPUT_FIELDS
        elif operation_id in prepare_operations.values():
            # The Gateway spreads its input into the signed Prepare child.
            matches_input = AI_PIPELINE_PREPARE_REQUIRED_FIELDS <= payload.keys()
        elif operation_id == failover_operation:
            matches_input = payload.keys() == AI_PIPELINE_FAILOVER_INPUT_FIELDS
        else:
            matches_input = payload.keys() == {
                "models", "execution_providers", "health", "requirements",
                "decision_time",
            }
        if not matches_input:
            return None
        role, (router_edge, *parent_edges) = route
        ancestors = match_captured_ancestors(parent, parent_edges)
        if ancestors is None:
            return None
        if role in ("quote-generate", "quote-stream"):
            mode = ancestors[0].payload.get("delivery_mode", "buffered")
            if mode != ("incremental" if role == "quote-stream" else "buffered"):
                return None
        return role, router_edge, ancestors

    def is_native_ai_routing_route(
        context: RequestContext, payload: Mapping[str, Any], *, operation_id: str,
    ) -> bool:
        return native_provider_runtime is not None and ai_routing_lineage(
            context, payload,
            parent_invocation_scopes.lookup(context.caller_session_id),
            operation_id,
        ) is not None

    def wrap_native_ai_routing(
        contribution: HostProviderContributionV4,
        evaluator: Callable[[NativeAiRoutingRequest], Mapping[str, Any]],
    ) -> HostProviderContributionV4:
        stream_result = contribution.operation_id == stream_operation
        usage_cost = contribution.operation_id in usage_operations.values()
        tool_intents = contribution.operation_id in tool_intent_operations.values()
        pipeline = pipeline_operations.get(contribution.operation_id)
        kind = ai_gateway_child_kind(contribution.operation_id)

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied(f"native {kind} context is unavailable")
            envelope = invocation.envelope
            lineage = ai_routing_lineage(
                envelope.context, payload, invocation.parent_invocation, operation_id,
            )
            runtime = native_provider_runtime
            if lineage is None or runtime is None:
                return contribution.invoke(operation_id, payload, invocation)
            role, edge, ancestors = lineage
            reservation = envelope.resource_reservation_id
            chain = (envelope, *ancestors)
            if (
                operation_id != envelope.operation_id
                or payload is not envelope.payload
                or not matches_captured_edge(envelope, edge)
                or len({item.lease.token for item in chain}) != len(chain)
                or any(
                    child.deadline_monotonic > parent.deadline_monotonic
                    for child, parent in zip(chain, ancestors)
                )
                or any(reservation == item.resource_reservation_id for item in ancestors)
            ):
                raise AuthorityDenied(f"native {kind} lineage changed")

            def guard() -> None:
                invocation.assert_current()
                for child, parent in zip(chain, ancestors):
                    retained = parent_invocation_scopes.lookup(
                        child.context.caller_session_id,
                    )
                    if retained is None or retained.envelope is not parent:
                        raise AuthorityDenied(f"native {kind} parent changed")
                if (
                    native_provider_runtime is not runtime
                    or parent_invocation_scopes.lookup(
                        ancestors[-1].context.caller_session_id,
                    ) is not None
                ):
                    raise AuthorityDenied(f"native {kind} capture changed")
                runtime[1]()
                production_admission.native_resources(reservation)

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            if production_admission.native_resources(reservation).memory_bytes < (
                AI_ROUTING_MINIMUM_MEMORY
            ):
                return legacy_read()
            try:
                result = evaluator(NativeAiRoutingRequest(
                    context=envelope.context,
                    runtime_instance=runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    role=role,
                    input=payload,
                    stream_result=stream_result,
                    usage_cost=usage_cost,
                    tool_intents=tool_intents,
                    pipeline=pipeline,
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            except NativeAiRoutingFailure as error:
                guard()
                if error.code == "invalid":
                    raise ValueError(f"{kind} input is invalid") from None
                if error.code == "denied":
                    raise PermissionError(f"{kind} is denied") from None
                raise
            guard()
            return result

        return replace(contribution, invoke=invoke)

    def is_native_model_save_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        scope = current_model_save_http_scope()
        return (
            native_model_save_edge is not None
            and scope is not None
            and bool(dispatch_holder)
            and scope.session is dispatch_holder[0]
            and payload == scope.normalized_payload
            and context.caller_principal.value == native_model_save_edge.caller.principal_id
            and context.caller_session_id == authority_session_id(
                scope.panel_session_id, context.caller_principal.value,
            )
            and parent_invocation_scopes.lookup(context.caller_session_id) is None
        )

    def model_save_provider(
        invocation: _HostInvocation, request: Mapping[str, Any],
    ) -> dict[str, Any]:
        snapshot = invocation.contract_client(
            allowed_contract_ids=frozenset({_MODEL_PROVIDER_CONTRACT}),
            consumer_pack_id=NATIVE_MODEL_SETTINGS_PACK,
            include_credentials=False,
        ).invoke(_MODEL_PROVIDER_CONTRACT, _MODEL_PROVIDER_OPERATION, {})
        expected = request["provider_registry_revision"]
        if not isinstance(snapshot, Mapping) or snapshot.get("revision") != expected:
            raise PermissionError("model route provider connection changed")
        rows = snapshot.get("providers")
        if not isinstance(rows, list):
            raise PermissionError("model route provider registry is invalid")
        selected = request["provider_instance_id"]
        matches = []
        for row in rows:
            if (
                isinstance(row, Mapping)
                and row.get("provider_instance_id") == selected
                and row.get("enabled") is True
            ):
                matches.append({"provider_instance_id": selected, "enabled": True})
                if len(matches) == 2:
                    break
        return {"revision": expected, "providers": matches}

    def wrap_native_model_save(
        contribution: HostProviderContributionV4,
        edge: _CapturedPlanEdge,
        writer: Callable[[NativeModelSaveRequest], Mapping[str, Any]],
    ) -> HostProviderContributionV4:
        """Borrow the signed direct save after its ordinary Broker admission."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Model Save context is unavailable")
            scope = current_model_save_http_scope()
            if scope is None:
                return contribution.invoke(operation_id, payload, invocation)
            envelope = invocation.envelope
            if (
                not is_native_model_save_route(envelope.context, payload)
                or invocation.parent_invocation is not None
                or operation_id != _MODEL_SAVE_OPERATION
                or envelope.contract_id != _MODEL_SAVE_CONTRACT
                or payload is not envelope.payload
                or envelope.target_principal != edge.resolved_binding.principal_ref
            ):
                raise AuthorityDenied("native Model Save lineage changed")
            reservation_id = envelope.resource_reservation_id

            def guard() -> None:
                invocation.assert_current()
                scope.assert_current()
                production_admission.native_resources(reservation_id)

            def legacy_save() -> Mapping[str, Any]:
                if scope.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native Model Save publication is unconfirmed",
                    )
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            resources = production_admission.native_resources(reservation_id)
            revisions = (
                scope.request["expected_revision"],
                scope.request["provider_registry_revision"],
            )
            if resources.memory_bytes < NATIVE_MODEL_SETTINGS_MEMORY or any(
                type(revision) is int and revision > MAX_SAFE_INTEGER
                for revision in revisions
            ):
                return legacy_save()
            provider = model_save_provider(invocation, scope.request)
            guard()
            try:
                return writer(NativeModelSaveRequest(
                    context=envelope.context,
                    runtime_instance=scope.runtime_instance,
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    request=scope.request,
                    provider=provider,
                    mark_publication_possible=lambda: scope.mark_publication_possible(envelope),
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_save()
            except NativeModelSavePublicationUnconfirmed as error:
                raise HostPublicationUnconfirmed(
                    "native Model Save publication is unconfirmed",
                ) from error
            except NativeModelSaveFailure as error:
                if error.code == "invalid":
                    raise ValueError("model Registry rejected the save") from None
                if error.code == "denied":
                    raise PermissionError("model Registry rejected the save") from None
                raise RuntimeError("model Registry rejected the save") from None

        return replace(contribution, invoke=invoke)

    def is_native_model_settings_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        http_scope = current_model_settings_http_scope()
        return (
            native_model_settings_edge is not None
            and http_scope is not None
            and bool(dispatch_holder)
            and http_scope.session is dispatch_holder[0]
            and payload == {"profile_id": context.profile_id, "operation": "list"}
            and context.caller_principal.value
            == native_model_settings_edge.caller.principal_id
            and context.caller_session_id == authority_session_id(
                http_scope.panel_session_id, context.caller_principal.value,
            )
            and parent_invocation_scopes.lookup(context.caller_session_id) is None
        )

    def wrap_native_model_settings(
        contribution: HostProviderContributionV4,
        edge: _CapturedPlanEdge,
        reader: Callable[[NativeModelSettingsRequest], Mapping[str, Any]],
    ) -> HostProviderContributionV4:
        """Borrow only the direct Shell model-selector read with live admission."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Model Settings context is unavailable")
            envelope = invocation.envelope
            http_scope = current_model_settings_http_scope()
            if http_scope is None:
                return contribution.invoke(operation_id, payload, invocation)
            if (
                not is_native_model_settings_route(envelope.context, payload)
                or invocation.parent_invocation is not None
                or operation_id != NATIVE_MODEL_SETTINGS_OPERATION
                or envelope.contract_id != NATIVE_MODEL_SETTINGS_CONTRACT
                or payload is not envelope.payload
                or envelope.target_principal != edge.resolved_binding.principal_ref
                or http_scope.runtime_instance is None
            ):
                raise AuthorityDenied("native Model Settings lineage changed")

            reservation_id = envelope.resource_reservation_id

            def guard() -> None:
                invocation.assert_current()
                http_scope.assert_current()
                production_admission.native_resources(reservation_id)

            def legacy_read() -> Mapping[str, Any]:
                guard()
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            guard()
            resources = production_admission.native_resources(reservation_id)
            if resources.memory_bytes < NATIVE_MODEL_SETTINGS_MEMORY:
                return legacy_read()

            try:
                projected = reader(NativeModelSettingsRequest(
                    context=envelope.context,
                    runtime_instance=http_scope.runtime_instance,
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                ))
            except (
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_read()
            result = model_settings_presenter_input(projected)
            guard()
            return result

        return replace(contribution, invoke=invoke)

    def reviewer_settings_identity(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> ReviewerDispatchIdentity | None:
        route = native_ui_settings_view_edges.get("reviewer-settings")
        if route is None or reviewer_dispatches is None:
            return None
        outer = route[0]
        identity = reviewer_dispatches.lookup(context.caller_session_id)
        if (
            identity is None or identity.target_pair != SETTINGS_TARGET
            or context.caller_principal.value != outer.caller.principal_id
            or context.profile_id != profile_id
            or payload != {"profile_id": profile_id}
            or not identity.matches_admission(context, payload)
            or parent_invocation_scopes.lookup(identity.resolved_session_id)
            is not identity.parent_scope
        ):
            return None
        parent = identity.parent_scope
        if (
            parent.envelope.context.profile_id != context.profile_id
            or not (
                (
                    reviewer_saved_complete is not None
                    and matches_captured_edge(parent.envelope, reviewer_saved_complete)
                )
                or matches_reviewer_capabilities_root(parent.envelope, parent.parent)
            )
        ):
            return None
        return identity

    def is_native_ui_settings_view_route(
        context: RequestContext,
        payload: Mapping[str, Any],
        role: NativeUiSettingsViewRole,
    ) -> bool:
        if role == "reviewer-settings":
            return reviewer_settings_identity(context, payload) is not None
        scope = current_ui_settings_view_http_scope()
        edge = native_ui_settings_view_edges[role][0]
        return (
            scope is not None
            and scope.role == role
            and bool(dispatch_holder)
            and scope.session is dispatch_holder[0]
            and payload == {"profile_id": profile_id}
            and context.profile_id == profile_id
            and context.caller_principal.value == edge.caller.principal_id
            and context.caller_session_id == authority_session_id(
                scope.panel_session_id, edge.caller.principal_id,
            )
            and parent_invocation_scopes.lookup(context.caller_session_id) is None
        )

    def wrap_native_ui_settings_view(
        contribution: HostProviderContributionV4,
        role: NativeUiSettingsViewRole,
        edges: tuple[_CapturedPlanEdge, _CapturedPlanEdge, _CapturedPlanEdge],
        transport: NativeUiSettingsViewTransport,
        factory: HostProviderFactoryV4,
        capture: HostProviderCaptureContextV4,
    ) -> HostProviderContributionV4:
        """Keep the signed Settings read and borrow native terminal projection."""
        outer, model, presentation_edge = edges
        reviewer = role == "reviewer-settings"
        owner = accepted_host_provider_entry(
            pack_roots[_UI_SETTINGS_VIEW_PACK], outer.resolved_binding, factory,
        )

        def assert_child_authority(child: _CapturedPlanEdge) -> None:
            provider, grant = profile_edge_authority_records[child.binding_key]
            if (
                grant is None
                or authority_store.is_revoked("grant", grant.grant_id)
                or authority_store.is_revoked("provider_authority", provider.record_id)
                or (reviewer and (
                    authority_store.get_grant(grant.grant_id) != grant
                    or authority_store.get_provider_authority(provider.record_id) != provider
                ))
            ):
                raise AuthorityDenied("native UI settings child authority changed")
            native = native_presentation_bindings.get(child.key)
            if native is not None:
                assert_original_presentation_provider_current(native.domain_id)

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            scope = current_ui_settings_view_http_scope()
            if not reviewer and scope is None:
                return contribution.invoke(operation_id, payload, invocation)
            if reviewer and (
                reviewer_dispatches is None
                or (retained := reviewer_dispatches.lookup(
                    invocation.envelope.context.caller_session_id,
                )) is None
                or retained.target_pair != SETTINGS_TARGET
            ):
                return contribution.invoke(operation_id, payload, invocation)
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native UI settings invocation is unavailable")
            envelope = invocation.envelope
            launcher_runtime = native_provider_runtime
            if (
                not matches_captured_edge(envelope, outer)
                or operation_id != envelope.operation_id
                or envelope.idempotency_key is not None
                or payload is not envelope.payload
                or launcher_runtime is None
            ):
                raise AuthorityDenied("native UI settings lineage changed")
            presentation_owner = (
                invocation.presentation_owner_principal_id,
                invocation.presentation_owner_session_id,
            )
            if reviewer:
                identity = reviewer_settings_identity(envelope.context, payload)
                if scope is not None or identity is None or identity is not retained:
                    raise AuthorityDenied("native Reviewer settings dispatch changed")
                parent = identity.parent_scope
                original = parent.envelope
                if (
                    not identity.matches(envelope)
                    or invocation.parent_invocation is not parent
                    or presentation_owner != presentation_owner_for(original)
                    or envelope.lease.token == original.lease.token
                    or envelope.resource_reservation_id == original.resource_reservation_id
                    or envelope.deadline_monotonic > original.deadline_monotonic
                ):
                    raise AuthorityDenied("native Reviewer settings lineage changed")

                def assert_source_current() -> None:
                    if reviewer_settings_identity(envelope.context, payload) is not identity:
                        raise AuthorityDenied("native Reviewer settings dispatch changed")
                    parent.assert_current()
            else:
                if (
                    scope is None
                    or not is_native_ui_settings_view_route(envelope.context, payload, role)
                    or invocation.parent_invocation is not None
                    or presentation_owner != (
                        envelope.context.caller_principal.value,
                        envelope.context.caller_session_id,
                    )
                    or launcher_runtime[0] != scope.runtime_instance
                ):
                    raise AuthorityDenied("native UI settings lineage changed")
                assert_source_current = scope.assert_current

            def guard() -> None:
                invocation.assert_current()
                assert_source_current()
                if native_provider_runtime is not launcher_runtime:
                    raise AuthorityDenied("native UI settings Launcher capture changed")
                launcher_runtime[1]()
                production_admission.native_resources(envelope.resource_reservation_id)
                assert_child_authority(model)
                assert_child_authority(presentation_edge)

            guard()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            if resources.memory_bytes < NATIVE_UI_SETTINGS_VIEW_MEMORY:
                result = contribution.invoke(operation_id, payload, invocation)
                guard()
                return result

            model_contract, model_operation = model.binding_key[1:]
            presentation_contract, presentation_operation = presentation_edge.binding_key[1:]
            client = invocation.contract_client(
                allowed_contract_ids=frozenset({model_contract, presentation_contract}),
                consumer_pack_id=_UI_SETTINGS_VIEW_PACK,
            )
            profiles = client.invoke(
                model_contract, model_operation,
                {"profile_id": profile_id, "operation": "list"},
            )
            guard()
            presentation = client.invoke(
                presentation_contract, presentation_operation,
                {
                    "profile_id": profile_id, "kind": "ui",
                    "model_options": owner._model_options(profiles),
                },
            )
            guard()
            if not isinstance(presentation, Mapping) or set(presentation) != {"sections", "definitions"}:
                raise ValueError("application presentation is unavailable")
            sections = presentation["sections"]
            definitions = presentation["definitions"]
            if not isinstance(sections, list) or not isinstance(definitions, dict):
                raise ValueError("application presentation is invalid")

            try:
                result = transport(NativeUiSettingsViewRequest(
                    context=envelope.context,
                    runtime_instance=launcher_runtime[0],
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    role=role,
                    input=presentation,
                ))
            except NativeUiSettingsViewUnsupported:
                # Both signed child operations have already completed. Reuse
                # their result and the verified owner's snapshot and policy.
                guard()
                if capture.user_data_root is None:
                    raise AuthorityDenied("captured UI settings owner root is unavailable")
                store = owner.FrontendSettingsStore(
                    capture.user_data_root / "defaultspack" / "shared" / "frontend_settings.json"
                )
                snapshot = store.read_snapshot()
                revision = snapshot.get("_settings_revision", 0)
                if type(revision) is not int or revision < 0:
                    raise ValueError("saved settings document revision is invalid")
                settings = {
                    "sections": sections,
                    "values": owner._values(sections, snapshot),
                    "document_revision": revision,
                }
                result = settings if role != "full-catalog" else {
                    "app": {"id": "defaultspack", "name": "Tobkiri"},
                    "shell": definitions["shell"],
                    "parts": definitions["parts"],
                    "component_bindings": definitions["component_bindings"],
                    "sidebar": {
                        "filters": definitions["sidebar_filters"],
                        "items": [
                            *definitions["sidebar_primary_items"],
                            *definitions["sidebar_system_items"],
                        ],
                    },
                    "settings": settings,
                    "chat_rendering": {"renderers": definitions["chat_renderers"]},
                    "extension_points": definitions["extension_points"],
                }
            except NativeUiSettingsViewFailure as error:
                guard()
                if error.code == "invalid":
                    raise ValueError("UI settings projection input is invalid") from None
                if error.code == "denied":
                    raise PermissionError("UI settings read is denied") from None
                raise
            guard()
            return result

        return replace(contribution, invoke=invoke)

    def is_native_ui_preferences_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        edge = native_ui_preferences_edge
        scope = current_ui_preferences_http_scope()
        return (
            edge is not None
            and scope is not None
            and bool(dispatch_holder)
            and scope.session is dispatch_holder[0]
            and payload == scope.normalized_payload == {
                **scope.request, "profile_id": profile_id,
            }
            and context.profile_id == profile_id
            and context.caller_principal.value == edge.caller.principal_id
            and context.caller_session_id == authority_session_id(
                scope.panel_session_id, context.caller_principal.value,
            )
            and parent_invocation_scopes.lookup(context.caller_session_id) is None
        )

    def wrap_native_ui_preferences(
        contribution: HostProviderContributionV4,
        edge: _CapturedPlanEdge,
        transport: NativeUiPreferencesTransport,
    ) -> HostProviderContributionV4:
        """Offer the admitted Shell write to the native settings owner."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native UI preferences context is unavailable")
            scope = current_ui_preferences_http_scope()
            if scope is None:
                return contribution.invoke(operation_id, payload, invocation)
            envelope = invocation.envelope
            if (
                not is_native_ui_preferences_route(envelope.context, payload)
                or invocation.parent_invocation is not None
                or operation_id != NATIVE_UI_PREFERENCES_OPERATION
                or envelope.contract_id != NATIVE_UI_PREFERENCES_CONTRACT
                or envelope.idempotency_key is not None
                or payload is not envelope.payload
                or envelope.target_principal != edge.resolved_binding.principal_ref
                or not scope.runtime_instance
            ):
                raise AuthorityDenied("native UI preferences lineage changed")
            reservation_id = envelope.resource_reservation_id

            def guard() -> None:
                invocation.assert_current()
                scope.assert_current()
                production_admission.native_resources(reservation_id)

            def legacy_write() -> Mapping[str, Any]:
                guard()
                if scope.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native UI preferences publication is unconfirmed",
                    )
                return contribution.invoke(operation_id, payload, invocation)

            guard()
            resources = production_admission.native_resources(reservation_id)
            request = scope.request
            revision = request["expected_revision"]
            if type(revision) is not int or revision < 0:
                raise ValueError("settings document revision is invalid")
            if (
                resources.memory_bytes < NATIVE_UI_PREFERENCES_MEMORY
                or revision >= MAX_SAFE_INTEGER
            ):
                return legacy_write()
            changes_digest = canonical_digest(request["changes"])
            offer_lock = threading.Lock()
            offer_open = True

            def confirm_publication() -> None:
                with offer_lock:
                    if not offer_open:
                        raise PermissionError("native UI preferences offer has ended")
                    guard()
                    scope.confirm_publication(envelope)

            try:
                try:
                    result = transport(NativeUiPreferencesRequest(
                        context=envelope.context,
                        runtime_instance=scope.runtime_instance,
                        deadline_monotonic=envelope.deadline_monotonic,
                        assert_current=guard,
                        request=request,
                        confirm_publication=confirm_publication,
                    ))
                finally:
                    with offer_lock:
                        offer_open = False
            except NativeUiPreferencesUnsupported:
                return legacy_write()
            except NativeUiPreferencesPublicationUnconfirmed as error:
                scope.record_uncertain_publication(envelope)
                raise HostPublicationUnconfirmed(
                    "native UI preferences publication is unconfirmed",
                ) from error
            except NativeUiPreferencesFailure as error:
                if scope.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native UI preferences publication is unconfirmed",
                    ) from error
                failure: Exception
                if error.code == "invalid":
                    failure = ValueError("preferences input is invalid")
                elif error.code == "settings-corrupt":
                    failure = ValueError("frontend settings snapshot is corrupt")
                elif error.code == "denied":
                    failure = PermissionError("preferences write is denied")
                elif error.code == "conflict":
                    failure = RuntimeError("settings document revision changed")
                else:
                    failure = RuntimeError("invalid native UI preferences rejection")
            else:
                guard()
                if not scope.publication_possible(envelope):
                    raise RuntimeError("native UI preferences result has no permit")
                if (
                    not isinstance(result, Mapping)
                    or result.keys() != {"values", "document_revision"}
                    or type(result["document_revision"]) is not int
                    or result["document_revision"] != revision + 1
                    or canonical_digest(result["values"]) != changes_digest
                ):
                    raise HostPublicationUnconfirmed(
                        "native UI preferences publication is unconfirmed",
                    )
                return result
            # HTTP walks exception context as well as explicit causes. Raise
            # outside the wire handler so its code cannot replace the owner error.
            raise failure

        return replace(contribution, invoke=invoke)

    def is_native_ui_model_state_route(
        context: RequestContext,
        payload: Mapping[str, Any],
        method: str,
    ) -> bool:
        edge = native_ui_model_state_edges.get(method)
        scope = current_ui_model_state_http_scope()
        expected_payload: dict[str, Any] | None = None
        if scope is not None:
            expected_payload = dict(scope.request)
            expected_payload["profile_id"] = profile_id
        return (
            capture_native_ui_model_state is not None
            and edge is not None
            and scope is not None
            and scope.method == method
            and bool(dispatch_holder)
            and scope.session is dispatch_holder[0]
            and payload == scope.normalized_payload == expected_payload
            and context.profile_id == profile_id
            and context.caller_principal.value == edge.caller.principal_id
            and context.caller_session_id == authority_session_id(
                scope.panel_session_id, context.caller_principal.value,
            )
            and parent_invocation_scopes.lookup(context.caller_session_id) is None
        )

    def ui_model_state_strategy_catalog(
        invocation: HostProviderInvocationContextV4,
        strategy_reference: str,
    ) -> Mapping[str, Any]:
        """Read the exact signed strategy child and retain only its public IDs."""

        catalog = invocation.contract_client(
            allowed_contract_ids=frozenset({NATIVE_STRATEGY_CATALOG_CONTRACT}),
            consumer_pack_id=NATIVE_UI_MODEL_STATE_PACK,
            include_credentials=False,
        ).invoke(
            NATIVE_STRATEGY_CATALOG_CONTRACT,
            NATIVE_STRATEGY_CATALOG_OPERATION,
            {},
        )
        if not isinstance(catalog, Mapping):
            raise PermissionError("strategy catalog is unavailable")
        strategies = catalog.get("strategies")
        if not isinstance(strategies, list):
            raise PermissionError("strategy catalog is unavailable")
        matches = [
            item for item in strategies
            if (
                isinstance(item, Mapping)
                and item.get("strategy_reference") == strategy_reference
            )
        ]
        if len(matches) != 1:
            raise PermissionError("selected strategy is unavailable")
        invocation.assert_current()
        return {"strategies": [{"strategy_reference": strategy_reference}]}

    def wrap_native_ui_model_state(
        contribution: HostProviderContributionV4,
        edge: _CapturedPlanEdge,
        method: Literal["read", "write"],
        transport: NativeUiModelStateTransport,
    ) -> HostProviderContributionV4:
        """Borrow a signed direct Shell call without bypassing Broker admission."""

        operation_id = (
            NATIVE_UI_MODEL_STATE_READ_OPERATION
            if method == "read"
            else NATIVE_UI_MODEL_STATE_WRITE_OPERATION
        )
        contract_id = (
            NATIVE_UI_MODEL_STATE_READ_CONTRACT
            if method == "read"
            else NATIVE_UI_MODEL_STATE_WRITE_CONTRACT
        )

        def invoke(
            called_operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native UI Model State context is unavailable")
            scope = current_ui_model_state_http_scope()
            if scope is None:
                return contribution.invoke(
                    called_operation_id, payload, invocation,
                )
            envelope = invocation.envelope
            if (
                not is_native_ui_model_state_route(context=envelope.context,
                                                   payload=payload, method=method)
                or invocation.parent_invocation is not None
                or called_operation_id != operation_id
                or envelope.contract_id != contract_id
                or payload is not envelope.payload
                or envelope.target_principal != edge.resolved_binding.principal_ref
                or scope.runtime_instance == ""
            ):
                raise AuthorityDenied("native UI Model State lineage changed")
            reservation_id = envelope.resource_reservation_id

            def guard() -> None:
                invocation.assert_current()
                scope.assert_current()
                production_admission.native_resources(reservation_id)

            def legacy_operation() -> Mapping[str, Any]:
                if scope.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native UI Model State publication is unconfirmed",
                    )
                guard()
                result = contribution.invoke(called_operation_id, payload, invocation)
                guard()
                return result

            guard()
            resources = production_admission.native_resources(reservation_id)
            if resources.memory_bytes < NATIVE_UI_MODEL_STATE_MEMORY:
                return legacy_operation()

            strategy_catalog: Mapping[str, Any] | None = None
            if method == "write":
                request = scope.normalized_payload
                if not {"expected_revision", "mutation_id"} <= request.keys():
                    raise PermissionError("state write request is invalid")
                expected_revision = request["expected_revision"]
                mutation_id = request["mutation_id"]
                identifier = r"[A-Za-z0-9][A-Za-z0-9._:-]{7,255}"
                if (
                    type(expected_revision) is not int or expected_revision < 0
                    or not isinstance(mutation_id, str)
                    or re.fullmatch(identifier, mutation_id) is None
                ):
                    raise ValueError("state mutation control is invalid")
                if expected_revision > (1 << 53) - 1:
                    return legacy_operation()
                kind = request.get("kind")
                value = request.get("value")
                if kind == "preferred_model" and (
                    not isinstance(value, str) or not value.strip() or len(value) > 256
                ):
                    raise ValueError("preferred model is invalid")
                if kind == "thinking_level":
                    if isinstance(value, (dict, list)):
                        raise TypeError("thinking level is not hashable")
                    if value not in {"none", "low", "medium", "high", "xhigh"}:
                        raise ValueError("thinking level is invalid")
                if kind == "strategy_reference" and value is not None:
                    if (
                        not isinstance(value, str)
                        or re.fullmatch(identifier, value) is None
                    ):
                        raise ValueError("strategy reference is invalid")
                    strategy_catalog = ui_model_state_strategy_catalog(
                        invocation, value,
                    )
            else:
                request = None

            try:
                result = transport(NativeUiModelStateRequest(
                    context=envelope.context,
                    runtime_instance=scope.runtime_instance,
                    deadline_monotonic=envelope.deadline_monotonic,
                    assert_current=guard,
                    method=method,
                    request=request,
                    strategy_catalog=strategy_catalog,
                    mark_publication_possible=(
                        (lambda: scope.mark_publication_possible(envelope))
                        if method == "write" else None
                    ),
                ))
            except (
                NativeUiModelStateUnsupported,
                NativeProviderPrepareUnavailable,
                NativeProviderRegistryRequiresLegacyRead,
            ):
                return legacy_operation()
            except NativeUiModelStateFailure as error:
                if (
                    method == "write"
                    and scope.publication_possible(envelope)
                    and error.code in {"recovered-conflict", "recovered-invalid"}
                ):
                    guard()
                    rejection = (
                        NativeUiModelStateRecoveredConflict(
                            "UI Model State mutation conflicts with durable state",
                        )
                        if error.code == "recovered-conflict"
                        else NativeUiModelStateRecoveredInvalid(
                            "UI Model State mutation receipt is invalid",
                        )
                    )
                    scope.record_recovered_rejection(envelope, rejection)
                    raise rejection from error
                if scope.publication_possible(envelope):
                    raise HostPublicationUnconfirmed(
                        "native UI Model State publication is unconfirmed",
                    ) from error
                if error.code in {"recovered-conflict", "recovered-invalid"}:
                    raise RuntimeError("native UI Model State rejection is invalid") from error
                if error.code == "settings-corrupt":
                    raise ValueError("frontend settings snapshot is corrupt") from None
                if error.code == "denied":
                    raise PermissionError("UI Model State operation is denied") from None
                if error.code == "invalid":
                    raise ValueError("UI Model State input is invalid") from None
                if error.code == "conflict":
                    raise RuntimeError(
                        "UI Model State mutation conflicts with durable state",
                    ) from None
                raise RuntimeError("native UI Model State rejection is invalid") from error
            except NativeUiModelStatePublicationUnconfirmed as error:
                scope.record_uncertain_publication(envelope)
                raise HostPublicationUnconfirmed(
                    "native UI Model State publication is unconfirmed",
                ) from error
            except Exception as error:
                if method == "write":
                    scope.record_uncertain_publication(envelope)
                    raise HostPublicationUnconfirmed(
                        "native UI Model State publication is unconfirmed",
                    ) from error
                raise
            guard()
            if not isinstance(result, Mapping) or "caller_session_digest" in result:
                if method == "write":
                    scope.record_uncertain_publication(envelope)
                    raise HostPublicationUnconfirmed(
                        "native UI Model State publication is unconfirmed",
                    )
                raise RuntimeError("native UI Model State result is invalid")
            projected = dict(result)
            if method == "read":
                guard()
                return projected
            presentation_session = invocation.presentation_owner_session_id
            if not presentation_session:
                raise AuthorityDenied("UI Model State caller session is unavailable")
            projected["caller_session_digest"] = hashlib.sha256(
                presentation_session.encode(),
            ).hexdigest()
            guard()
            return projected

        return replace(contribution, invoke=invoke)

    def is_native_prepare_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        public_prepare = (
            native_provider_prepare_planner is not None
            and native_provider_prepare_planner.supports_public_prepare
            and payload.get("protocol") in ("openai-compatible", "anthropic")
        )
        if native_prepare_edges is None or not (
            is_keyless_local(payload) or public_prepare
        ):
            return False
        if launcher_provider_prepare and current_provider_prepare_http_scope() is None:
            return False
        shell_edge, _ = native_prepare_edges
        parent = parent_invocation_scopes.lookup(context.caller_session_id)
        if parent is None:
            return False
        envelope = parent.envelope
        return (
            envelope.context.caller_principal.value == shell_edge.caller.principal_id
            and envelope.target_principal == shell_edge.resolved_binding.principal_ref
            and context.caller_principal == envelope.target_principal
            and envelope.contract_id == INTERACTIVE_EFFECT_COORDINATOR_CONTRACT_ID
            and envelope.operation_id == INTERACTIVE_EFFECT_COORDINATOR_OPERATION_ID
            and envelope.payload.get("phase") == "prepare"
            and envelope.payload.get("effect_kind") == "provider_configure"
        )

    def wrap_native_provider_prepare(
        contribution: HostProviderContributionV4,
        capture: HostProviderCaptureContextV4,
        planner: NativeProviderPreparePlanner,
        prepare_edge: _CapturedPlanEdge,
    ) -> HostProviderContributionV4:
        """Borrow one verified Shell -> coordinator -> Provider preparation."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Provider preparation context is unavailable")
            envelope = invocation.envelope
            if not is_native_prepare_route(envelope.context, payload):
                return contribution.invoke(operation_id, payload, invocation)
            invocation.assert_current()
            parent = invocation.parent_invocation
            if (
                parent is None
                or parent is not parent_invocation_scopes.lookup(envelope.context.caller_session_id)
                or operation_id != NATIVE_PROVIDER_PREPARE_OPERATION
                or payload is not envelope.payload
                or envelope.target_principal != prepare_edge.resolved_binding.principal_ref
                or parent.envelope.payload.get("request") != payload
                or capture.user_data_root is None
                or payload.get("profile_id", capture.profile_id) != capture.profile_id
            ):
                raise AuthorityDenied("native Provider preparation lineage changed")

            from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
                configuration_request,
            )

            normalized = configuration_request(payload)
            public_request_digest = None
            if not is_keyless_local(payload):
                from tobkiri_protocol.errors import CanonicalizationError

                try:
                    public_request_digest = canonical_digest(dict(payload))
                except CanonicalizationError:
                    # The original owner reads its revision before hashing. A
                    # request outside the canonical subset must retain that
                    # original read/error ordering instead of entering IPC.
                    invocation.assert_current()
                    return contribution.invoke(operation_id, payload, invocation)
            http_scope = (
                current_provider_prepare_http_scope() if launcher_provider_prepare else None
            )
            reservation_id = envelope.resource_reservation_id
            resources = production_admission.native_resources(reservation_id)

            def guard() -> None:
                invocation.assert_current()
                if http_scope is not None:
                    http_scope[1]()
                production_admission.native_resources(reservation_id)

            if resources.memory_bytes < planner.memory_bytes:
                guard()
                return contribution.invoke(operation_id, payload, invocation)

            borrow = NativeProviderPrepareBorrow(
                context=envelope.context,
                payload=payload,
                deadline_monotonic=envelope.deadline_monotonic,
                resources=resources,
                guard=guard,
                runtime_instance=http_scope[0] if http_scope is not None else None,
                public_request_digest=public_request_digest,
            )
            try:
                plan = invoke_native_provider_prepare(
                    planner, borrow, payload=payload, normalized=normalized,
                )
            except NativeProviderPublicPrepareFailure as error:
                guard()
                if error.code in PUBLIC_PREPARE_SOURCE_ERRORS:
                    raise public_prepare_source_error(error.code) from None
                if error.code == "denied":
                    raise PermissionError(
                        "native Provider preparation denied"
                    ) from None
                if error.code == "conflict":
                    raise RuntimeError(
                        "native Provider preparation conflicted"
                    ) from None
                raise ValueError(
                    "native Provider preparation input or data is invalid"
                ) from None
            except (
                NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
            ):
                guard()
                return contribution.invoke(operation_id, payload, invocation)
            guard()
            budget = capture.generation_budget_port
            if budget is not None:
                plan = budget.prepare(plan)
                guard()
            return plan

        return replace(contribution, invoke=invoke)

    def is_native_execute_route(
        context: RequestContext, payload: Mapping[str, Any],
    ) -> bool:
        request, plan = payload.get("request"), payload.get("plan")
        return (
            native_execute_edge is not None
            and native_provider_runtime is not None
            and context.caller_principal.value
            == native_execute_edge.caller.principal_id
            and set(payload) == {"request", "plan"}
            and isinstance(request, Mapping)
            and is_keyless_local(request)
            and isinstance(plan, Mapping)
            and "generation_budget" not in plan
        )

    def wrap_native_provider_execution(
        contribution: HostProviderContributionV4,
        capture: HostProviderCaptureContextV4,
        planner: NativeProviderPreparePlanner,
        edge: _CapturedPlanEdge,
    ) -> HostProviderContributionV4:
        """Delegate publication of a detached approved effect to the live Launcher."""

        def invoke(
            operation_id: str,
            payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            if type(invocation) is not _HostInvocation:
                raise AuthorityDenied("native Provider execution context unavailable")
            envelope = invocation.envelope
            context = envelope.context
            if not is_native_execute_route(context, payload):
                return contribution.invoke(operation_id, payload, invocation)
            pinned_runtime = native_provider_runtime
            if (
                pinned_runtime is None
                or operation_id != NATIVE_PROVIDER_EXECUTE_OPERATION
                or payload is not envelope.payload
                or envelope.target_principal != edge.resolved_binding.principal_ref
                or capture.user_data_root is None
                or capture.generation_budget_port is not None
            ):
                raise AuthorityDenied("native Provider execution lineage changed")
            reservation = envelope.resource_reservation_id
            owner = (
                invocation.presentation_owner_principal_id,
                invocation.presentation_owner_session_id,
            )

            def guard() -> None:
                invocation.assert_current()
                if native_provider_runtime is not pinned_runtime:
                    raise AuthorityDenied("native Provider runtime publication changed")
                pinned_runtime[1]()
                with caller_session_bindings_lock:
                    retained_owner = presentation_owner_bindings.get(
                        context.caller_session_id,
                    )
                    if retained_owner != owner:
                        raise AuthorityDenied("native Provider approval owner changed")
                production_admission.native_resources(reservation)

            guard()
            lease, _state, _epoch, _revoked = (
                authority_store.inspect_dispatch_authority(
                    envelope.lease.token.decode("ascii"),
                )
            )
            grant = authority_store.get_grant(lease.grant_id)
            if (
                grant is None
                or grant.lifetime is not GrantLifetime.ONE_SHOT
                or grant.approval_id is None
                or grant.scope.exact_request_digest != envelope.request_digest
                or lease.authorized_scope.exact_request_digest
                != envelope.request_digest
            ):
                raise AuthorityDenied("native Provider execution lacks an exact approval")
            resources = production_admission.native_resources(reservation)
            if resources.memory_bytes < planner.memory_bytes:
                guard()
                return contribution.invoke(operation_id, payload, invocation)

            from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
                configuration_request,
            )

            request = payload["request"]
            normalized = configuration_request(request)
            borrow = NativeProviderPrepareBorrow(
                context=context, payload=request,
                deadline_monotonic=envelope.deadline_monotonic,
                resources=resources, guard=guard, runtime_instance=pinned_runtime[0],
                frozen_plan=payload["plan"],
            )
            try:
                return invoke_native_provider_commit(
                    planner, borrow, payload=request, normalized=normalized,
                )
            except (
                NativeProviderPrepareUnavailable, NativeProviderRegistryRequiresLegacyRead,
            ):
                guard()
                return contribution.invoke(operation_id, payload, invocation)

        return replace(contribution, invoke=invoke)

    workspace_binding_resolver: Callable[[str, str], WorkspaceMutationBinding] | None = None
    for _function_id, captured_bindings, factory, _backend_id in loaded_host_factories:
        resolver_capture = getattr(factory, "capture_workspace_binding_resolver", None)
        if not callable(resolver_capture):
            continue
        if workspace_binding_resolver is not None:
            raise AuthorityDenied("workspace mutation resolver is ambiguous")
        candidate_resolver = resolver_capture(
            host_provider_capture_context(
                captured_bindings,
                workspace_mutation_port=None,
            )
        )
        if not callable(candidate_resolver):
            raise AuthorityDenied("workspace mutation resolver is invalid")
        workspace_binding_resolver = candidate_resolver

    workspace_mutation_port = (
        HostWorkspaceMutationPort(
            WorkspaceMutationCoordinator(host_provider_state_root / "workspace_mutation"),
            binding_resolver=workspace_binding_resolver,
        )
        if workspace_binding_resolver is not None
        else None
    )

    from core_runtime.host_provider_hooks_v4 import group_host_provider_captures

    def wrap_media_file_workspace(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        def invoke(
            operation: str, payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            parent = invocation.parent_invocation
            envelope = invocation.envelope
            routes = [
                route for route in media_workspace_routes
                if (
                    parent is not None
                    and matches_captured_edge(parent.envelope, route.media)
                    and matches_captured_edge(envelope, route.file)
                )
            ]
            if not routes or payload.get("require_selected") is not True:
                return contribution.invoke(operation, payload, invocation)
            if (
                len(routes) != 1 or parent is None or parent.parent is not None
                or payload is not envelope.payload or media_workspace_exchange.get() is not None
                or resolve_bridge_outer(parent.envelope) is not routes[0].media
            ):
                raise AuthorityDenied("Media File Workspace lineage changed")
            require_retained_ancestors(envelope, (parent.envelope,))
            invocation.assert_current()
            client = invocation.contract_client(
                allowed_contract_ids=frozenset({MEDIA_WORKSPACE_OPERATION[0]}),
                consumer_pack_id=MEDIA_FILE_PACK,
                include_credentials=False,
            )
            lock = threading.Lock()
            route = routes[0]
            name = payload.get("name")
            native_effect = name if isinstance(name, str) and name in route.native_effects else None
            exchange = _MediaWorkspaceExchange(
                parent=envelope, media=parent.envelope, edge=route.workspace,
                list_request={"operation": "list", "profile_id": envelope.context.profile_id},
                inspect=lambda: contribution.invoke(operation, payload, invocation),
                native_effect=native_effect,
                native_workspace=route.native_workspace and native_effect is not None,
                claim=lambda: lock.acquire(blocking=False),
                closed=threading.Event(), result=[],
            )
            token = media_workspace_exchange.set(exchange)
            try:
                client.invoke(*MEDIA_WORKSPACE_OPERATION, exchange.list_request)
                invocation.assert_current()
                if len(exchange.result) != 1:
                    raise AuthorityDenied("Media File Workspace read did not complete")
                return exchange.result[0]
            finally:
                exchange.closed.set()
                media_workspace_exchange.reset(token)

        return replace(contribution, invoke=invoke)

    def wrap_media_workspace_resource(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        def invoke(
            operation: str, payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            exchange = media_workspace_exchange.get()
            if exchange is None:
                return contribution.invoke(operation, payload, invocation)
            envelope = invocation.envelope
            if (
                payload is not envelope.payload
                or not matches_captured_edge(envelope, exchange.edge)
                or {key: value for key, value in payload.items() if key != "_session_id"}
                != exchange.list_request
                or exchange.closed.is_set()
                or not exchange.claim()
            ):
                raise AuthorityDenied("Media Workspace authorization changed")
            require_retained_ancestors(envelope, (exchange.parent, exchange.media))
            invocation.assert_current()
            snapshot_owner = threading.get_ident()
            expected_snapshots = 1 if exchange.native_workspace else 3
            snapshot_count = 0
            last_snapshot: Mapping[str, Any] | None = None
            reading = True

            def snapshot() -> Mapping[str, Any]:
                nonlocal last_snapshot, snapshot_count
                if (
                    threading.get_ident() != snapshot_owner or not reading
                    or exchange.closed.is_set() or snapshot_count >= expected_snapshots
                ):
                    raise AuthorityDenied("Media Workspace snapshot scope has ended")
                # The exact File implementation checks its full, retained
                # capture on both sides of this call. Check the additional
                # Workspace lease on both sides of the physical metadata read.
                require_retained_ancestors(envelope, (exchange.parent, exchange.media))
                assert_dispatched_invocation(envelope, authority_store)
                current = contribution.invoke(operation, payload, invocation)
                assert_dispatched_invocation(envelope, authority_store)
                runtime.composition.catalog.validate_output(exchange.edge.resolved_binding, current)
                snapshot_count += 1
                last_snapshot = current
                return current

            def execute_native_file() -> Mapping[str, Any]:
                from ..native_provider_prepare_ipc import (
                    NativeMediaFileReadRequest, NativeMediaFileStat, NativeMediaFileStatRequest,
                )

                runtime_instance = native_provider_runtime
                file_payload = exchange.parent.payload
                workspace = file_payload.get("_workspace_binding")
                if runtime_instance is None or not isinstance(workspace, Mapping):
                    raise AuthorityDenied("native Media File capture is unavailable")

                effect_snapshot = 1 if exchange.native_workspace else 2

                def assert_effect_current() -> None:
                    if (
                        threading.get_ident() != snapshot_owner or not reading
                        or exchange.closed.is_set() or snapshot_count != effect_snapshot
                        or native_provider_runtime is not runtime_instance
                    ):
                        raise AuthorityDenied("native Media File capture changed")
                    require_retained_ancestors(envelope, (exchange.parent, exchange.media))
                    for scoped in (envelope, exchange.parent, exchange.media):
                        assert_dispatched_invocation(scoped, authority_store)
                    runtime_instance[1]()

                common = (
                    exchange.parent.context, runtime_instance[0],
                    min(
                        envelope.deadline_monotonic, exchange.parent.deadline_monotonic,
                        exchange.media.deadline_monotonic,
                    ),
                    assert_effect_current,
                )

                def read_raw(relative_path: str, limit: int) -> tuple[bytes, int]:
                    if (
                        native_media_file_read_port is None or limit != MEDIA_DOCUMENT_MAX_BYTES
                        or file_payload.get("max_bytes") != limit
                        or file_payload.get("path") != relative_path
                    ):
                        raise AuthorityDenied("native Media File read inputs changed")
                    assert_effect_current()
                    result = native_media_file_read_port[1](NativeMediaFileReadRequest(
                        *common, relative_path, workspace,
                    ))
                    assert_effect_current()
                    return result

                def stat_file(relative_path: str) -> NativeMediaFileStat:
                    if (
                        native_media_file_stat_port is None
                        or file_payload.get("path") != relative_path
                    ):
                        raise AuthorityDenied("native Media File stat inputs changed")
                    assert_effect_current()
                    result = native_media_file_stat_port[1](NativeMediaFileStatRequest(
                        *common, relative_path, workspace,
                    ))
                    assert_effect_current()
                    return result

                with bind_native_media_file_effect(
                    exchange.parent,
                    read=read_raw if exchange.native_effect == "read" else None,
                    stat=stat_file if exchange.native_effect == "stat" else None,
                ):
                    result = exchange.inspect()
                if exchange.native_workspace:
                    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import (
                        capture_selected_workspace_binding,
                    )

                    # Keep the post-projection physical observation inside the
                    # same lease, after Launcher IPC and File text decoding.
                    assert_effect_current()
                    current = capture_selected_workspace_binding(
                        envelope.context.profile_id, user_data_root=authority_user_data,
                    )
                    assert_effect_current()
                    if current != workspace:
                        raise AuthorityDenied("selected Workspace changed after native File inspection")
                return result

            token = media_workspace_reader.set((exchange, snapshot))
            try:
                result = execute_native_file() if exchange.native_effect else exchange.inspect()
                invocation.assert_current()
                if snapshot_count != expected_snapshots or last_snapshot is None:
                    raise AuthorityDenied("Media File Workspace checks did not complete")
                exchange.result.append(result)
                return last_snapshot
            finally:
                reading = False
                media_workspace_reader.reset(token)

        return replace(contribution, invoke=invoke)

    def saved_calculator_lineage(
        context: RequestContext, parent: CapturedInvocationScopeV4 | None,
        *, validation: bool, admission: bool = False,
    ) -> tuple[
        SavedCalculatorCaller, tuple[RequestEnvelope, ...],
        _CalendarSavedCalculatorProof | None,
    ] | None:
        index = 1 if validation else 2
        if (
            not saved_calculator_route
            or context.caller_principal.value != saved_calculator_route[index].caller.principal_id
            or ordinary_orchestration_edge is None
            or ordinary_turn_edge is None
        ):
            return None
        prefix = saved_calculator_route[:index][::-1]
        ordinary = match_captured_ancestors(
            parent, (*prefix, ordinary_orchestration_edge, ordinary_turn_edge),
        )
        if ordinary is not None:
            return "ordinary", ordinary, None
        if (
            native_side_chat_calculator
            and side_chat_edge is not None
            and side_chat_turn_edge is not None
            and side_chat_orchestration_edge is not None
            and side_chat_orchestration_edge.target
            == ordinary_orchestration_edge.target
        ):
            side = match_captured_ancestors(
                parent,
                (*prefix, side_chat_orchestration_edge, side_chat_turn_edge, side_chat_edge),
            )
            if side is not None and is_original_side_chat_send(
                side[-2], side[-1], context.profile_id,
            ):
                return "side-chat", side, None

        if incoming_calculator_delivery:
            incoming = incoming_calculator_lineage(
                parent, (*prefix, *incoming_calculator_delivery), len(prefix),
            )
            if incoming is not None:
                caller, ancestors = incoming
                return caller, ancestors, None

        start = calendar_turn_start.get()
        roles: tuple[CalendarSavedCaller, ...] = (
            "calendar", "calendar-manual", "calendar-status",
        )
        guest_scope = parent
        for _ in prefix:
            if guest_scope is None:
                return None
            guest_scope = guest_scope.parent
        edge = calendar_orchestration_edge
        if (
            guest_scope is None or edge is None
            or not matches_captured_edge(guest_scope.envelope, edge)
            or edge.target.principal_id != ordinary_orchestration_edge.target.principal_id
        ):
            return None
        matched_callers = tuple(
            candidate
            for candidate in roles
            if native_calendar_calculators[candidate]
            and candidate in native_calendar_saved_executions
            and native_calendar_saved_executions[candidate].matches(
                guest_scope.envelope.context, edge.resolved_binding,
            )
        )
        if len(matched_callers) != 1:
            if matched_callers:
                raise AuthorityDenied("native Calendar Calculator domain is ambiguous")
            return None
        caller = matched_callers[0]
        calendar_route = calendar_orchestration_routes.get(caller)
        if (
            calendar_route is None
            or start is None
            or start.route is not calendar_route
            or start.route.caller != caller
        ):
            raise AuthorityDenied("native Calendar Calculator selection changed")
        expected_operation = "status" if caller == "calendar-status" else "dispatch"
        if start.parent.payload.get("operation") != expected_operation:
            raise AuthorityDenied("native Calendar Calculator operation changed")
        calendar = match_captured_ancestors(
            parent, (*prefix, edge, *calendar_route.edges[1:]),
        )
        if calendar is None:
            raise AuthorityDenied("native Calendar Calculator ancestry changed")
        accepted_digest = start.claimed_input()
        if (
            not isinstance(accepted_digest, str)
            or canonical_digest(guest_scope.public_payload()) != accepted_digest
        ):
            raise AuthorityDenied("native Calendar Calculator input changed")
        calendar_parent_scope = guest_scope.parent
        if (
            calendar_parent_scope is None
            or calendar_parent_scope.envelope is not start.parent
        ):
            raise AuthorityDenied("native Calendar Calculator parent changed")
        route_ancestors = calendar[index + 1:]
        owner = presentation_owner_for(start.parent)
        calendar_proof = nested_cancellation_proof_for(start.parent, *owner)
        if (
            calendar_proof is None
            or calendar_proof._envelope is not start.parent
        ):
            raise AuthorityDenied("native Calendar Calculator tracking changed")
        assert_calendar_orchestration_tracking(start, calendar_proof, route_ancestors)
        source_digest = None
        if not admission:
            if start.source_key is None:
                start.recheck_source()
            else:
                source_digest = start.guard_liveness()
        return caller, calendar, _CalendarSavedCalculatorProof(
            caller=caller,
            start=start,
            guest_scope=guest_scope,
            accepted_digest=accepted_digest,
            source_digest=source_digest,
            proof=calendar_proof,
            route_ancestors=route_ancestors,
        )

    def incoming_calculator_lineage(
        parent: CapturedInvocationScopeV4 | None,
        edges: tuple[_CapturedPlanEdge, ...],
        recipient_index: int,
    ) -> tuple[SavedCalculatorCaller, tuple[RequestEnvelope, ...]] | None:
        recipient_execution = native_saved_execution
        if (
            recipient_execution is None
            or ordinary_orchestration_edge is None or ordinary_turn_edge is None
        ):
            return None
        if native_incoming_ordinary_calculator:
            ordinary = match_captured_ancestors(
                parent, (*edges, ordinary_orchestration_edge, ordinary_turn_edge),
            )
            binding = ordinary_orchestration_edge.resolved_binding
            if ordinary is not None and all(
                recipient_execution.matches(guest.context, binding)
                for guest in (ordinary[recipient_index], ordinary[-2])
            ):
                return "incoming-ordinary", ordinary

        source_edge = calendar_orchestration_edge
        if source_edge is None or source_edge.target != ordinary_orchestration_edge.target:
            return None
        for role, caller in incoming_calendar_roles.items():
            route = calendar_orchestration_routes.get(role)
            source_execution = native_calendar_saved_executions.get(role)
            if route is None or source_execution is None:
                continue
            incoming = match_captured_ancestors(
                parent, (*edges, source_edge, *route.edges[1:]),
            )
            if incoming is None:
                continue
            source = incoming[len(edges)]
            if (
                not source_execution.matches(source.context, source_edge.resolved_binding)
                or not recipient_execution.matches(
                    incoming[recipient_index].context, ordinary_orchestration_edge.resolved_binding,
                )
            ):
                continue
            start = calendar_turn_start.get()
            source_scope = parent_invocation_scopes.lookup(
                incoming[len(edges) - 1].context.caller_session_id,
            )
            if (
                start is None or start.route is not route
                or start.parent is not incoming[len(edges) + 1]
                or start.parent.payload.get("operation") != "dispatch"
                or source_scope is None or source_scope.envelope is not source
                or start.claimed_input() != canonical_digest(source_scope.public_payload())
            ):
                raise AuthorityDenied("native incoming Calculator Calendar source changed")
            return caller, incoming
        return None

    def assert_calendar_saved_calculator_proof(
        proof: _CalendarSavedCalculatorProof,
    ) -> None:
        start = calendar_turn_start.get()
        if (
            start is not proof.start
            or start.route is not calendar_orchestration_routes.get(proof.caller)
            or start.route.caller != proof.caller
            or start.claimed_input() != proof.accepted_digest
            or canonical_digest(proof.guest_scope.public_payload())
            != proof.accepted_digest
        ):
            raise AuthorityDenied("native Calendar Calculator selection changed")
        if start.source_key is None:
            start.recheck_source()
        elif start.guard_liveness() != proof.source_digest:
            raise AuthorityDenied("native Calendar Calculator source changed")
        owner = presentation_owner_for(start.parent)
        current_proof = nested_cancellation_proof_for(start.parent, *owner)
        if current_proof is not proof.proof:
            raise AuthorityDenied("native Calendar Calculator tracking changed")
        assert_calendar_orchestration_tracking(
            start, current_proof, proof.route_ancestors,
        )

    def assert_calendar_saved_calculator_chain(
        envelope: RequestEnvelope,
        ancestors: tuple[RequestEnvelope, ...],
        *,
        validation: bool,
        proof: _CalendarSavedCalculatorProof,
    ) -> None:
        index = 1 if validation else 2
        start = calendar_turn_start.get()
        if start is not proof.start or start.route.caller != proof.caller:
            raise AuthorityDenied("native Calendar Calculator selection changed")
        route = calendar_orchestration_routes[proof.caller]
        edge = calendar_orchestration_edge
        if edge is None or not native_calendar_saved_executions[proof.caller].matches(
            ancestors[index].context, edge.resolved_binding,
        ):
            raise AuthorityDenied("native Calendar Calculator Saved guest changed")
        chain = (envelope, *ancestors)
        reservation = envelope.resource_reservation_id
        if (
            reservation is None
            or any(reservation == parent.resource_reservation_id for parent in ancestors)
            or len({item.lease.token for item in chain}) != len(chain)
            or any(
                child.deadline_monotonic > parent.deadline_monotonic
                for child, parent in zip(chain[:-1], ancestors, strict=True)
            )
        ):
            raise AuthorityDenied("native Calendar Calculator lineage changed")
        # Original Tool Broker calls do not expose their resource reservation.
        # Calculator's reservation and the Calendar owner's are checked separately.
        assert_calendar_saved_job_chain(
            ancestors[index:], (edge, *route.edges[1:]),
        )

    def validate_saved_calculator(
        invocation: Any, payload: Mapping[str, Any],
    ) -> bool:
        envelope = invocation.envelope
        lineage = saved_calculator_lineage(
            envelope.context, invocation.parent_invocation, validation=True,
        )
        if lineage is None:
            return False
        caller, ancestors, calendar_proof = lineage
        launcher_runtime = native_provider_runtime
        if (
            type(invocation) is not _HostInvocation
            or native_saved_calculator_wasm is None
            or launcher_runtime is None
            or not matches_captured_edge(envelope, saved_calculator_route[1])
            or envelope.deadline_monotonic > ancestors[0].deadline_monotonic
            or dict(payload) != {
                key: envelope.payload.get(key)
                for key in ("tool_id", "tool_call_id", "arguments")
            }
        ):
            raise AuthorityDenied("native saved Calculator validation capture changed")

        def assert_current() -> None:
            if native_provider_runtime is not launcher_runtime:
                raise AuthorityDenied("native saved Calculator Launcher changed")
            require_retained_ancestors(envelope, ancestors)
            if calendar_proof is not None:
                assert_calendar_saved_calculator_chain(
                    envelope, ancestors, validation=True, proof=calendar_proof,
                )
                assert_calendar_saved_calculator_proof(calendar_proof)
            if caller in ("incoming-ordinary", "incoming-calendar", "incoming-calendar-manual"):
                from tobkiri_host.saved_tool_request_scope import saved_tool_request_scope

                # This is the real recipient Executor. Its finite delivery
                # proof binds the live source approval and the distinct recipient.
                recipient = saved_tool_request_scope(invocation)
                if recipient.envelope is not ancestors[1]:
                    raise AuthorityDenied("native incoming Calculator recipient changed")
            else:
                invocation.assert_current()
            launcher_runtime[1]()
            resources = production_admission.native_resources(envelope.resource_reservation_id)
            if resources.memory_bytes < SAVED_CALCULATOR_MINIMUM_MEMORY:
                raise AuthorityDenied("native saved Calculator validation capacity is unavailable")

        assert_current()
        _, _, submit = native_saved_calculator_wasm
        submit(NativeSavedCalculatorValidationRequest(
            context=envelope.context,
            runtime_instance=launcher_runtime[0],
            deadline_monotonic=envelope.deadline_monotonic,
            assert_current=assert_current,
            cancellation_requested=envelope.cancellation_requested,
            input=payload["arguments"],
            caller=caller,
        ))
        assert_current()
        return True

    def wrap_saved_calculator(
        contribution: HostProviderContributionV4,
        submit: Callable[[NativeSavedCalculatorEvaluationRequest], dict[str, Any]],
    ) -> HostProviderContributionV4:
        calculator = saved_calculator_route[-1]

        def invoke(
            operation: str, payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            envelope = invocation.envelope
            lineage = saved_calculator_lineage(
                envelope.context, invocation.parent_invocation, validation=False,
            )
            if lineage is None:
                return contribution.invoke(operation, payload, invocation)
            caller, ancestors, calendar_proof = lineage
            # The exact entry guard is installed after consumption of the
            # recipient consent. Invocation liveness rechecks it, including
            # the original Executor's two-guest proof, on every IPC checkpoint.
            proof = saved_tool_entry_guards.capture(envelope)
            launcher_runtime = native_provider_runtime
            if (
                type(invocation) is not _HostInvocation
                or launcher_runtime is None
                or proof is None
                or not matches_captured_edge(envelope, calculator)
                or operation != saved_calculator_operation[1]
                or payload is not envelope.payload
                or envelope.deadline_monotonic > ancestors[0].deadline_monotonic
                or dict(payload) != {
                    key: ancestors[0].payload.get(key)
                    for key in ("tool_id", "tool_call_id", "arguments")
                }
            ):
                raise AuthorityDenied("native saved Calculator capture changed")

            def assert_current() -> None:
                if native_provider_runtime is not launcher_runtime:
                    raise AuthorityDenied("native saved Calculator Launcher changed")
                require_retained_ancestors(envelope, ancestors)
                if calendar_proof is not None:
                    assert_calendar_saved_calculator_chain(
                        envelope, ancestors, validation=False, proof=calendar_proof,
                    )
                    assert_calendar_saved_calculator_proof(calendar_proof)
                invocation.assert_current()
                launcher_runtime[1]()
                resources = production_admission.native_resources(envelope.resource_reservation_id)
                if resources.memory_bytes < SAVED_CALCULATOR_MINIMUM_MEMORY:
                    raise AuthorityDenied("native saved Calculator capacity is unavailable")

            assert_current()
            result = submit(NativeSavedCalculatorEvaluationRequest(
                context=envelope.context,
                runtime_instance=launcher_runtime[0],
                deadline_monotonic=envelope.deadline_monotonic,
                assert_current=assert_current,
                cancellation_requested=envelope.cancellation_requested,
                input=payload,
                caller=caller,
            ))
            assert_current()
            return result

        return replace(contribution, invoke=invoke)

    def wrap_saved_file(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        broker_edge, executor, tools, _file, _workspace = saved_file_route
        parent_edges = (
            tools, executor, broker_edge, ordinary_orchestration_edge, ordinary_turn_edge,
        )
        assert all(edge is not None for edge in parent_edges)

        def invoke(
            operation: str, payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            envelope = invocation.envelope
            effect = payload.get("name")
            if (
                payload.get("require_selected") is not True or native_provider_runtime is None
            ):
                return contribution.invoke(operation, payload, invocation)
            if (
                effect == "list" and native_file_list_port is not None
                and not payload.get("tracked_only")
            ):
                allowed_tools = ("coding_file_list",)
            elif effect == "read" and native_file_read_port is not None:
                allowed_tools = ("coding_file_read", "file_reader")
            elif effect == "search" and native_file_search_port is not None:
                allowed_tools = ("coding_file_search",)
            else:
                return contribution.invoke(operation, payload, invocation)
            ancestors = match_captured_ancestors(invocation.parent_invocation, parent_edges)
            if ancestors is None:
                return contribution.invoke(operation, payload, invocation)
            tool, execution, _broker, _saved, _turn = ancestors
            arguments = tool.payload.get("arguments")
            tool_call_id = tool.payload.get("tool_call_id")
            tool_id = tool.payload.get("tool_id")
            if (
                tool_id not in allowed_tools
                or execution.payload.get("tool_id") != tool_id
                or execution.payload.get("tool_call_id") != tool_call_id
                or not isinstance(arguments, Mapping)
                or execution.payload.get("arguments") != arguments
                or {key: value for key, value in payload.items()
                    if key not in {"name", "profile_id", "workspace_id", "require_selected",
                                   "_workspace_binding", "_session_id"}}
                    != arguments
            ):
                return contribution.invoke(operation, payload, invocation)
            proof = saved_tool_entry_guards.capture(tool)
            if proof is None:
                return contribution.invoke(operation, payload, invocation)
            workspace = payload.get("_workspace_binding")
            if (
                payload is not envelope.payload or saved_file_exchange.get() is not None
                or not isinstance(workspace, Mapping)
                or workspace.get("workspace_id") != payload.get("workspace_id")
                or workspace.get("access") != "read_only"
                or payload.get("profile_id") != envelope.context.profile_id
            ):
                raise AuthorityDenied("native Saved File capture changed")

            def assert_current() -> None:
                require_retained_ancestors(envelope, ancestors)
                invocation.assert_current()
                proof()

            assert_current()
            client = invocation.contract_client(
                allowed_contract_ids=frozenset({saved_file_workspace_operation[0]}),
                consumer_pack_id="rumi_file_inspect_pack",
                include_credentials=False,
            )
            lock = threading.Lock()
            exchange = _NativeSavedFileExchange(
                file=envelope, ancestors=ancestors, effect=effect,
                request={"operation": "list", "profile_id": envelope.context.profile_id},
                workspace=workspace,
                inspect=lambda: contribution.invoke(operation, payload, invocation),
                assert_file_current=assert_current,
                claim=lambda: lock.acquire(blocking=False),
                closed=threading.Event(), result=[],
            )
            token = saved_file_exchange.set(exchange)
            try:
                client.invoke(*saved_file_workspace_operation, exchange.request)
                assert_current()
                if len(exchange.result) != 1:
                    raise AuthorityDenied("native Saved File Workspace dispatch did not complete")
                return exchange.result[0]
            finally:
                exchange.closed.set()
                saved_file_exchange.reset(token)

        return replace(contribution, invoke=invoke)

    def wrap_saved_file_workspace(
        contribution: HostProviderContributionV4,
    ) -> HostProviderContributionV4:
        edge = saved_file_route[4]

        def invoke(
            operation: str, payload: Mapping[str, Any],
            invocation: HostProviderInvocationContextV4,
        ) -> Mapping[str, Any]:
            exchange = saved_file_exchange.get()
            parent = invocation.parent_invocation
            if exchange is None or parent is None or parent.envelope is not exchange.file:
                return contribution.invoke(operation, payload, invocation)

            from ..native_provider_prepare_ipc import (
                NativeFileListRequest, NativeFileReadRequest, NativeFileSearchRequest,
            )
            from ecosystem.rumi_workspace_mount_pack.runtime.mounts import (
                capture_selected_workspace_binding,
            )
            from tobkiri_host.native_file_list import bind_native_saved_file

            envelope = invocation.envelope
            launcher = native_provider_runtime
            if (
                launcher is None
                or not matches_captured_edge(envelope, edge)
                or payload is not envelope.payload
                or {key: value for key, value in payload.items() if key != "_session_id"}
                    != exchange.request
                or exchange.closed.is_set() or not exchange.claim()
            ):
                raise AuthorityDenied("native Saved File Workspace capture changed")
            owner_thread = threading.get_ident()
            scope = (exchange.file, *exchange.ancestors)
            deadline = min(item.deadline_monotonic for item in (envelope, *scope))

            def assert_current() -> None:
                if (
                    threading.get_ident() != owner_thread or exchange.closed.is_set()
                    or native_provider_runtime is not launcher
                ):
                    raise AuthorityDenied("native Saved File Workspace scope ended")
                require_retained_ancestors(envelope, scope)
                invocation.assert_current()
                exchange.assert_file_current()
                launcher[1]()

            assert_current()
            snapshot = contribution.invoke(operation, payload, invocation)
            assert_current()
            runtime.composition.catalog.validate_output(edge.resolved_binding, snapshot)
            inspected = False

            def read_snapshot() -> Mapping[str, Any]:
                nonlocal inspected
                assert_current()
                if inspected:
                    raise AuthorityDenied("native Saved File Workspace snapshot was already used")
                inspected = True
                return snapshot

            def assert_snapshot_used() -> None:
                assert_current()
                if not inspected:
                    raise AuthorityDenied("native Saved File Workspace snapshot is unverified")

            def list_once(directory: str, recursive: bool) -> Mapping[str, Any]:
                assert_snapshot_used()
                if native_file_list_port is None:
                    raise AuthorityDenied("native Saved File list transport is unavailable")
                result = native_file_list_port[1](NativeFileListRequest(
                    exchange.file.context, launcher[0], deadline, assert_current,
                    directory, recursive, exchange.workspace,
                ))
                assert_current()
                return result

            def read_once(relative: str, limit: int) -> tuple[bytes, int]:
                assert_snapshot_used()
                if native_file_read_port is None or limit != 4 * 1024 * 1024:
                    raise AuthorityDenied("native Saved File read transport or limit changed")
                try:
                    return native_file_read_port[1](NativeFileReadRequest(
                        exchange.file.context, launcher[0], deadline, assert_current,
                        relative, exchange.workspace,
                    ))
                finally:
                    assert_current()

            def search_once(directory: str, pattern: str) -> Mapping[str, Any]:
                assert_snapshot_used()
                if native_file_search_port is None:
                    raise AuthorityDenied("native Saved File search transport is unavailable")
                try:
                    return native_file_search_port[1](NativeFileSearchRequest(
                        exchange.file.context, launcher[0], deadline, assert_current,
                        directory, pattern, exchange.workspace,
                    ))
                finally:
                    assert_current()

            token = saved_file_reader.set((exchange, read_snapshot))
            try:
                with bind_native_saved_file(
                    exchange.file,
                    list_files=list_once if exchange.effect == "list" else None,
                    read_file=read_once if exchange.effect == "read" else None,
                    search_files=search_once if exchange.effect == "search" else None,
                ):
                    result = exchange.inspect()
                assert_current()
                selected = capture_selected_workspace_binding(
                    envelope.context.profile_id, user_data_root=authority_user_data,
                )
                assert_current()
                if selected != exchange.workspace:
                    raise AuthorityDenied("selected Workspace changed after native Saved File")
                exchange.result.append(result)
                return snapshot
            finally:
                saved_file_reader.reset(token)

        return replace(contribution, invoke=invoke)

    saved_file_keys = tuple(
        (*edge.binding_key[1:], edge.target.principal_id) for edge in saved_file_route[3:]
    )
    saved_calculator_key = (
        (*saved_calculator_operation, saved_calculator_route[-1].target.principal_id)
        if saved_calculator_route else None
    )
    saved_calculator_validation_key = (
        (*saved_calculator_route[1].binding_key[1:], saved_calculator_route[1].target.principal_id)
        if saved_calculator_route else None
    )

    media_file_workspace_keys = {
        (*route.file.binding_key[1:], route.file.target.principal_id)
        for route in media_workspace_routes
    }
    media_workspace_resource_keys = {
        (*route.workspace.binding_key[1:], route.workspace.target.principal_id)
        for route in media_workspace_routes
    }

    host_provider_data = HostProviderDataCaptureV4(lock, ecosystem_root)

    def capture_provider_pack_data(factory: Any) -> tuple[CapturedHostPackDataV4, ...]:
        """Read finite factory data under the captured owner and fresh baseline."""
        scoped_baseline = (
            bundled_host_baseline_read(retained_origin, bundle_root=bundle_root)
            if retained_origin is not None
            else nullcontext()
        )
        with runtime_user_data_scope(authority_user_data), scoped_baseline:
            return host_provider_data.capture_for(factory)

    native_prepare_key: tuple[str, str, str] | None = None
    native_execute_key: tuple[str, str, str] | None = None
    native_model_settings_key: tuple[str, str, str] | None = None
    native_model_save_key: tuple[str, str, str] | None = None
    native_ui_preferences_key: tuple[str, str, str] | None = None
    native_ui_settings_view_keys: set[tuple[str, str, str]] = set()
    native_ui_model_state_keys: set[tuple[str, str, str]] = set()
    native_ui_model_state_write_keys: set[tuple[str, str, str]] = set()
    native_ui_model_state_bindings: dict[str, ResolvedOperationBinding] = {}
    native_provider_snapshot_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_conversation_get_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_saved_receipt_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_turn_settlement_bindings: dict[
        tuple[str, str, str], tuple[ResolvedOperationBinding, tuple[_SavedTurnRoute, ...]]
    ] = {}
    native_turn_cancellation_key: tuple[str, str, str] | None = None
    native_conversation_confirmation_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_saved_turn_read_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_saved_input_bindings: dict[tuple[str, str, str], ResolvedOperationBinding] = {}
    calendar_job_adapter_keys: set[tuple[str, str, str]] = set()
    native_saved_turn_start_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    turn_start_edges = tuple(route[0] for route in turn_start_routes.values())
    native_saved_append_binding: ResolvedOperationBinding | None = None
    native_saved_append_key: tuple[str, str, str] | None = None
    native_model_resolve_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    native_ai_routing_bindings: dict[
        tuple[str, str, str], ResolvedOperationBinding
    ] = {}
    captured_wake_ports: list[tuple[LateBoundWakePortV4, CapturedWakeDeclarationV4,
                                   ResolvedOperationBinding]] = []
    native_broker_status_key: tuple[str, str, str] | None = None
    for captured_bindings, factory, backend_id in group_host_provider_captures(loaded_host_factories):
        declaration = getattr(factory, "wake_declaration", None)
        if declaration is not None and (
            type(declaration) is not CapturedWakeDeclarationV4 or len(captured_bindings) != 1
        ):
            raise AuthorityDenied("captured wake declaration is invalid")
        wake_port = LateBoundWakePortV4() if declaration is not None else None
        declared_pack_data = capture_provider_pack_data(factory)
        turn_cancellation_port = None
        if (
            native_stop_edge is not None
            and captured_bindings == (native_stop_edge.resolved_binding,)
            and getattr(factory, "cancellation_group", None) == "saved-turn"
            and getattr(factory, "cancellation_role", None) == "stop"
        ):
            binding = native_stop_edge.resolved_binding
            native_turn_cancellation_key = (
                *native_stop_edge.binding_key[1:], binding.principal_ref.value,
            )
            turn_cancellation_port = borrow_native_stop
        turn_settlement_port = None
        if (
            native_saved_turn_settlement_writer is not None
            and getattr(factory, "saved_turn_settlement_v1", False) is True
            and len(captured_bindings) == 1
        ):
            binding = captured_bindings[0]
            routes = tuple(
                route for route in saved_turn_routes.get(binding.principal_ref.value, [])
                if route.edge.resolved_binding == binding
            )
            if routes:
                turn_settlement_port = capture_turn_settlement_port(
                    routes, native_saved_turn_settlement_writer,
                )
                native_turn_settlement_bindings[(
                    *routes[0].edge.binding_key[1:], binding.principal_ref.value,
                )] = (binding, routes)
        confirmation_port = None
        if (
            native_confirmation_writer is not None
            and getattr(factory, "saved_conversation_confirmation_v1", False) is True
            and len(captured_bindings) == 1
            and captured_bindings[0].function.function_id == completion_function
        ):
            binding = captured_bindings[0]
            if any(
                route.completion.resolved_binding == binding
                for routes in confirmation_routes.values()
                for route in routes
            ):
                confirmation_port = capture_conversation_confirmation_port(native_confirmation_writer)
                native_conversation_confirmation_bindings[(
                    *completion_operation, binding.principal_ref.value,
                )] = binding
        saved_append_port = None
        if (
            append_routes
            and getattr(factory, "saved_message_append_v1", False) is True
            and len(captured_bindings) == 1
            and captured_bindings[0].function.function_id == append_function
            and any(captured_bindings[0] == edges[0].resolved_binding
                    for edges in append_routes.values())
        ):
            binding = captured_bindings[0]
            native_saved_append_binding = binding
            native_saved_append_key = (*append_operation, binding.principal_ref.value)
            saved_append_port = borrow_saved_append_port
        provider_capture = host_provider_capture_context(
            captured_bindings,
            workspace_mutation_port=workspace_mutation_port,
            saved_turn_settlement_port=turn_settlement_port,
            saved_turn_cancellation_port=turn_cancellation_port,
            conversation_confirmation_port=confirmation_port,
            saved_message_append_port=saved_append_port,
            declared_pack_data=declared_pack_data,
            interactive_effect_port=(
                interactive_effect_port
                if interactive_effect_coordinator is not None
                and factory is interactive_effect_coordinator[2]
                else None
            ),
            workflow_port=(workflow_attempt_port if workflow_assembly is not None
                           and workflow_assembly.supplies(factory) else None),
            wake_port=wake_port,
            saved_tool_port=(saved_tool_consent_port if
                factory.function_id == LOCAL_EXECUTOR_FUNCTION else None),
            saved_tool_mode_port=(saved_tool_mode_admission if
                factory.function_id == LOCAL_EXECUTOR_FUNCTION else None),
            selected_tool_policy_port=(policy_invocation_registry.capture_current if
                factory.function_id in {
                    "rumi_default_tools_pack.file-create-tool",
                    "rumi_host_authority_bridge_pack.host-authority.interactive-effect",
                } else None),
            action_approval_policy_port=(policy_selection_dispatch if
                factory.function_id == ("rumi_host_authority_bridge_pack"
                                        ".host-authority.approval-policy") else None),
            capabilities_port=(
                project_approval_policy_capabilities
                if factory.function_id == _APPROVAL_POLICY_CAPABILITIES_FUNCTION else None
            ),
            directory_port=(directory_selection_port if
                factory.function_id in {
                    "rumi_workspace_mount_pack.project-directory.service",
                    "rumi_workspace_mount_pack.project-workspace-prepare.service",
                } else None),
        )
        captured_provider = factory.capture(provider_capture)
        try:
            _validate_host_provider_contributions(
                captured_bindings,
                captured_provider.contributions,
                dynamic_domain_ids,
            )
        except Exception:
            captured_provider.close()
            raise AuthorityDenied("Host Provider hook contribution set is incomplete")
        try:
            verified_issuers = {item.principal_ref.value for item in captured_bindings}
            declarations = []
            for evidence in captured_provider.evidence_contributions:
                if evidence.issuer_principal_id not in verified_issuers:
                    raise AuthorityDenied("Host evidence issuer is not a verified contribution")
                declarations.append((
                    evidence.issuer_principal_id, evidence.kind, evidence.resolve,
                    evidence.data_fields,
                ))
            invocation_evidence_registry.register_many(tuple(declarations))
        except BaseException:
            # No dispatch exists yet. Revoke evidence before closing stores,
            # including factories captured earlier in this failed bootstrap.
            invocation_evidence_registry.close()
            for close in (*close_callbacks, captured_provider.close):
                try:
                    close()
                except Exception:
                    pass  # Keep the original invalid-capture error primary.
            raise
        contributions = captured_provider.contributions
        if (
            native_model_access_effect_edges is not None
            and interactive_effect_coordinator is not None
            and factory is interactive_effect_coordinator[2]
        ):
            contributions = tuple(
                wrap_model_access_effect_coordinator(item) for item in contributions
            )
        contributions = tuple(
            wrap_media_file_workspace(item) if item.key in media_file_workspace_keys
            else wrap_media_workspace_resource(item) if item.key in media_workspace_resource_keys
            else wrap_native_gateway_quote(item) if (
                (
                    item.key in gateway_result_routes
                    and gateway_result_routes[item.key][0] == "quote-generate"
                )
                or item.key in reviewer_quote_projection_keys
            )
            else item
            for item in contributions
        )
        if saved_file_keys:
            file_key, workspace_key = saved_file_keys
            contributions = tuple(
                wrap_saved_file(item) if item.key == file_key
                else wrap_saved_file_workspace(item) if item.key == workspace_key
                else item
                for item in contributions
            )
        if saved_calculator_key is not None and native_saved_calculator_wasm is not None:
            _, evaluate_saved_calculator, _ = native_saved_calculator_wasm
            contributions = tuple(
                wrap_saved_calculator(item, evaluate_saved_calculator)
                if item.key == saved_calculator_key else item
                for item in contributions
            )
        if (
            broker_route is not None
            and broker_binding in captured_bindings
            and broker_owner is not None
            and native_job_dispatch_status is not None
        ):
            broker_edge = broker_route.edges[2]
            native_broker_status_key = (
                *broker_edge.binding_key[1:], broker_edge.target.principal_id,
            )
            contributions = tuple(
                wrap_native_calendar_broker_status(
                    item, provider_capture, broker_route, broker_owner,
                    native_job_dispatch_status,
                ) if item.key == native_broker_status_key else item
                for item in contributions
            )
        start_bindings = {
            (*lifecycle.binding_key[1:], lifecycle.target.principal_id):
                lifecycle.resolved_binding
            for lifecycle in turn_start_edges
            if lifecycle.resolved_binding in captured_bindings
        }
        if start_bindings:
            native_saved_turn_start_bindings.update(start_bindings)
            contributions = tuple(
                wrap_native_saved_turn_start(item)
                if item.key in start_bindings else item
                for item in contributions
            )
        if saved_input_route is not None:
            lifecycle, input_turn = saved_input_route
            if input_turn.resolved_binding in captured_bindings:
                input_turn_key = (*input_turn.binding_key[1:], input_turn.target.principal_id)
                contributions = tuple(
                    wrap_native_ordinary_saved_turn(
                        item, provider_capture, lifecycle, input_turn,
                    ) if item.key == input_turn_key else item
                    for item in contributions
                )
        calendar_adapters = {
            (*adapter.binding_key[1:], adapter.target.principal_id)
            for route in calendar_saved_job_routes
            for adapter in route.edges[1:2]
            if adapter.resolved_binding in captured_bindings
        }
        if calendar_adapters:
            calendar_job_adapter_keys.update(calendar_adapters)
            contributions = tuple(
                wrap_native_calendar_saved_job(item, provider_capture)
                if item.key in calendar_adapters else item
                for item in contributions
            )
        input_bindings = {
            (*lifecycle.binding_key[1:], lifecycle.target.principal_id):
                lifecycle.resolved_binding
            for lifecycle in saved_input_lifecycle_edges
            if lifecycle.resolved_binding in captured_bindings
        }
        if input_bindings:
            native_saved_input_bindings.update(input_bindings)
            contributions = tuple(
                wrap_native_saved_input(item) if item.key in input_bindings else item
                for item in contributions
            )
        if native_model_resolve_reader is not None:
            resolve_bindings = {
                (*edge.binding_key[1:], edge.target.principal_id): edge.resolved_binding
                for _role, (edge, *_parents) in model_resolve_routes.values()
                if edge.resolved_binding in captured_bindings
            }
            native_model_resolve_bindings.update(resolve_bindings)
            contributions = tuple(
                wrap_native_model_resolve(item, native_model_resolve_reader)
                if item.key in resolve_bindings else item
                for item in contributions
            )
        if native_provider_snapshot_reader is not None:
            snapshot_edges = (
                *(route.registry for routes in saved_local_chat_routes.values()
                  for route in routes),
                *(edge for routes in gateway_snapshot_routes.values()
                  for _, _, edge, _ in routes),
                *(edge for routes in gateway_health_routes.values()
                  for _, _, edge, _ in routes),
                *(edge for _, _, edge in reviewer_health_routes.values()),
                *((conversation_health_edge,) if conversation_health_edge is not None else ()),
                *(edge for _, edge, _ in projected_snapshot_routes.values()),
                *(edge for routes in workflow_snapshot_routes.values()
                  for _, edge, _ in routes),
            )
            snapshot_bindings = {
                (*edge.binding_key[1:], edge.target.principal_id): edge.resolved_binding
                for edge in snapshot_edges if edge.resolved_binding in captured_bindings
            }
            native_provider_snapshot_bindings.update(snapshot_bindings)
            native_provider_snapshot_bindings.update(
                ((*edge.binding_key[1:], edge.target.principal_id), edge.resolved_binding)
                for _, edge in model_access_snapshot_routes.values()
                if edge.resolved_binding in captured_bindings
            )
            contributions = tuple(
                wrap_native_provider_snapshot(item)
                if item.key in snapshot_bindings else item
                for item in contributions
            )
        for kind, evaluator in (
            ("AI routing", native_ai_routing_evaluator),
            ("AI stream normalization", native_ai_stream_result_normalizer),
            ("AI Usage Cost", native_ai_usage_cost_calculator),
            ("AI tool intent normalization", native_ai_tool_intents_normalizer),
            ("AI pipeline", native_ai_pipeline_evaluator),
        ):
            if evaluator is None:
                continue
            routing_bindings = {
                (*edge.binding_key[1:], edge.target.principal_id): edge.resolved_binding
                for _role, (edge, *_parents) in ai_routing_routes.values()
                if (
                    ai_gateway_child_kind(edge.binding_key[2]) == kind
                    and edge.resolved_binding in captured_bindings
                )
            }
            native_ai_routing_bindings.update(routing_bindings)
            contributions = tuple(
                wrap_native_ai_routing(item, evaluator)
                if item.key in routing_bindings else item
                for item in contributions
            )
        if native_conversation_get_reader is not None:
            conversation_bindings = {
                (
                    conversation_contract,
                    conversation_operation,
                    edge.target.principal_id,
                ): edge.resolved_binding
                for _caller, edge in native_conversation_get_edges.values()
                if edge.resolved_binding in captured_bindings
            }
            native_conversation_get_bindings.update(conversation_bindings)
            contributions = tuple(
                wrap_native_conversation_read(item, native_conversation_get_reader)
                if item.key in conversation_bindings else item
                for item in contributions
            )
        if native_saved_receipt_reader is not None:
            receipt_bindings = {
                (*edge.binding_key[1:], edge.target.principal_id): edge.resolved_binding
                for routes in saved_receipt_routes.values()
                for _, edge in routes
                if edge.resolved_binding in captured_bindings
            }
            native_saved_receipt_bindings.update(receipt_bindings)
            contributions = tuple(
                wrap_native_saved_receipt(item, native_saved_receipt_reader)
                if item.key in receipt_bindings else item
                for item in contributions
            )
        if native_saved_turn_reader is not None:
            turn_read_bindings = {
                (*route.resource.binding_key[1:], route.resource.target.principal_id):
                    route.resource.resolved_binding
                for routes in confirmation_routes.values()
                for route in routes
                if route.resource.resolved_binding in captured_bindings
            }
            native_saved_turn_read_bindings.update(turn_read_bindings)
            contributions = tuple(
                wrap_native_saved_turn_read(item, native_saved_turn_reader)
                if item.key in turn_read_bindings else item
                for item in contributions
            )
        if (
            native_model_save_edge is not None
            and native_model_save_writer is not None
            and native_model_save_edge.resolved_binding in captured_bindings
        ):
            native_model_save_key = (
                _MODEL_SAVE_CONTRACT, _MODEL_SAVE_OPERATION,
                native_model_save_edge.target.principal_id,
            )
            contributions = tuple(
                wrap_native_model_save(
                    item, native_model_save_edge, native_model_save_writer,
                ) if item.key == native_model_save_key else item
                for item in contributions
            )
        if (
            native_model_settings_edge is not None
            and native_model_settings_reader is not None
            and native_model_settings_edge.resolved_binding in captured_bindings
        ):
            native_model_settings_key = (
                NATIVE_MODEL_SETTINGS_CONTRACT, NATIVE_MODEL_SETTINGS_OPERATION,
                native_model_settings_edge.target.principal_id,
            )
            contributions = tuple(
                wrap_native_model_settings(
                    item, native_model_settings_edge, native_model_settings_reader,
                ) if item.key == native_model_settings_key else item
                for item in contributions
            )
        for role, edges in native_ui_settings_view_edges.items():
            outer = edges[0]
            if outer.resolved_binding not in captured_bindings:
                continue
            key = (*outer.binding_key[1:], outer.target.principal_id)
            contributions = tuple(
                wrap_native_ui_settings_view(
                    item, role, edges, native_ui_settings_view[role], factory, provider_capture,
                ) if item.key == key else item
                for item in contributions
            )
            native_ui_settings_view_keys.add(key)
        if (
            native_ui_preferences_edge is not None
            and capture_native_ui_preferences is not None
            and native_ui_preferences_edge.resolved_binding in captured_bindings
        ):
            native_ui_preferences_key = (
                NATIVE_UI_PREFERENCES_CONTRACT, NATIVE_UI_PREFERENCES_OPERATION,
                native_ui_preferences_edge.target.principal_id,
            )
            contributions = tuple(
                wrap_native_ui_preferences(
                    item, native_ui_preferences_edge, capture_native_ui_preferences,
                ) if item.key == native_ui_preferences_key else item
                for item in contributions
            )
        if capture_native_ui_model_state is not None:
            for method, edge in native_ui_model_state_edges.items():
                if edge.resolved_binding not in captured_bindings:
                    continue
                state_key = (
                    edge.resolved_binding.operation.contract_id,
                    edge.resolved_binding.operation.operation_id,
                    edge.target.principal_id,
                )
                native_ui_model_state_keys.add(state_key)
                native_ui_model_state_bindings[method] = edge.resolved_binding
                if method == "write":
                    native_ui_model_state_write_keys.add(state_key)
                contributions = tuple(
                    wrap_native_ui_model_state(
                        item, edge, method, capture_native_ui_model_state,
                    ) if item.key == state_key else item
                    for item in contributions
                )
        if native_prepare_edges is not None and native_provider_prepare_planner is not None:
            _, prepare_edge = native_prepare_edges
            if prepare_edge.resolved_binding in captured_bindings:
                native_prepare_key = (
                    NATIVE_PROVIDER_PREPARE_CONTRACT, NATIVE_PROVIDER_PREPARE_OPERATION,
                    prepare_edge.target.principal_id,
                )
                contributions = tuple(
                    wrap_native_provider_prepare(
                        item, provider_capture, native_provider_prepare_planner,
                        prepare_edge,
                    ) if item.key == native_prepare_key else item
                    for item in contributions
                )
            if (
                native_execute_edge is not None
                and native_execute_edge.resolved_binding in captured_bindings
            ):
                native_execute_key = (
                    NATIVE_PROVIDER_PREPARE_CONTRACT, NATIVE_PROVIDER_EXECUTE_OPERATION,
                    native_execute_edge.target.principal_id,
                )
                contributions = tuple(
                    wrap_native_provider_execution(
                        item, provider_capture, native_provider_prepare_planner,
                        native_execute_edge,
                    ) if item.key == native_execute_key else item
                    for item in contributions
                )
        host_contributions_by_backend.setdefault(backend_id, []).extend(contributions)
        close_callbacks.append(captured_provider.close)
        if wake_port is not None and declaration is not None:
            captured_wake_ports.append((wake_port, declaration, captured_bindings[0]))
    for backend_id, contributions in sorted(host_contributions_by_backend.items()):
        registered_backends += (
            ExactHostProviderBackendV4(
                tuple(contributions),
                backend_id=backend_id,
                profile_id=str(profile["profile_id"]),
                plan_digest=str(plan["plan_digest"]),
                security_epoch=int(active.activation["security_epoch"]),
                invocation_context=invocation_context,
                native_provider_configuration_publication_possible=(
                    remote_publication_possible
                    if any(item.key == native_remote_publication_key
                           for item in contributions) else None
                ),
                native_model_access_publication_possible=(
                    native_model_access_publication.publication_possible
                    if native_model_access_publication is not None
                    and any(item.key == native_model_access_execute_key
                            for item in contributions) else None
                ),
                native_model_access_replacement_reported=(
                    native_model_access_publication.confirmed_replacement_rejection
                    if native_model_access_publication is not None
                    and any(item.key == native_model_access_execute_key
                            for item in contributions) else None
                ),
                native_model_save_publication_possible=(
                    (
                        lambda envelope: (
                            model_save_publication_possible(envelope)
                            or ui_preferences_publication_possible(envelope)
                            or ui_model_state_publication_possible(envelope)
                        )
                    )
                    if any(
                        item.key in {native_model_save_key, native_ui_preferences_key}
                        or item.key in native_ui_model_state_write_keys
                        for item in contributions
                    )
                    else None
                ),
                native_conversation_title_replacement_reported=(
                    conversation_title_replacement_reported
                    if any(item.key == native_conversation_title_key
                           for item in contributions) else None
                ),
                native_model_state_recovered_rejection=(
                    ui_model_state_recovered_rejection
                    if any(
                        item.key in native_ui_model_state_write_keys
                        for item in contributions
                    )
                    else None
                ),
                native_turn_settlement_publication_possible=(
                    saved_owner_publication_possible
                    if any(item.key in native_turn_settlement_bindings for item in contributions)
                    else None
                ),
                native_turn_start_publication_possible=(
                    saved_owner_publication_possible
                    if any(
                        item.key in calendar_job_adapter_keys
                        or item.key == native_broker_status_key
                        or item.key in native_saved_turn_start_bindings
                        or item.key in native_saved_input_bindings
                        for item in contributions
                    )
                    else None
                ),
                native_turn_cancellation_publication_possible=(
                    saved_owner_publication_possible
                    if any(item.key == native_turn_cancellation_key for item in contributions)
                    else None
                ),
                native_conversation_confirmation_publication_possible=(
                    saved_owner_publication_possible
                    if any(item.key in native_conversation_confirmation_bindings
                           for item in contributions)
                    else None
                ),
                native_conversation_title_publication_possible=(
                    conversation_title_publication_possible
                    if any(item.key == native_conversation_title_key
                           for item in contributions) else None
                ),
                native_conversation_append_publication_possible=(
                    saved_owner_publication_possible
                    if any(item.key == native_saved_append_key for item in contributions)
                    else None
                ),
                admission_bound_operations=frozenset(
                    item.key for item in contributions
                    if item.key in {
                        native_prepare_key,
                        native_execute_key,
                        native_model_settings_key,
                        native_remote_publication_key,
                        native_model_access_execute_key,
                        native_conversation_title_key,
                        native_model_access_effect_key,
                        native_ui_preferences_key,
                        native_model_save_key,
                        native_saved_append_key,
                        native_broker_status_key,
                        native_turn_cancellation_key,
                        saved_calculator_key,
                        saved_calculator_validation_key,
                    } or item.key in native_saved_input_bindings
                    or item.key in native_ui_model_state_keys
                    or item.key in native_ui_settings_view_keys
                    or item.key in native_saved_turn_start_bindings
                    or item.key in calendar_saved_job_keys
                    or item.key in native_conversation_get_bindings
                    or item.key in native_provider_snapshot_bindings
                    or item.key in native_saved_receipt_bindings
                    or item.key in native_model_resolve_bindings
                    or item.key in native_ai_routing_bindings
                    or item.key in gateway_projection_keys
                    or item.key in native_turn_settlement_bindings
                    or item.key in native_conversation_confirmation_bindings
                    or item.key in native_saved_turn_read_bindings
                    or item.key in saved_local_chat_bindings
                ),
            ),
        )
    backend_registry = BackendRegistry(registered_backends)
    for binding in plan["bindings"]:
        binding_key = (
            str(binding["caller_function_id"]),
            str(binding["contract_id"]),
            str(binding["operation_id"]),
        )
        target = FunctionPrincipal.from_dict(binding["function_principal"])
        resolved_binding = resolved_binding_by_edge[binding_key]
        try:
            selected_backend = backend_registry.select(resolved_binding)
        except Exception:
            selected_backend = None
        selected_digest = (
            selected_backend.status.backend_digest
            if selected_backend is not None
            else next(
                (
                    candidate.status.backend_digest
                    for candidate in registered_backends
                    if candidate.status.backend_id == resolved_binding.variant.backend
                ),
                None,
            )
        )
        if selected_digest is not None:
            previous_digest = target_backend_digests.get(target.principal_id)
            if previous_digest is not None and previous_digest != selected_digest:
                raise AuthorityDenied("selected Provider backend identity changed")
            target_backend_digests[target.principal_id] = selected_digest
    def confirmed_supervisor_release(
        saved_identity: Mapping[str, str],
        reservations: tuple[ResourceReservation, ...],
    ) -> tuple[str, ...]:
        """Return only reservations with an exact supervisor release proof.

        Non-detached charges are owned by the supervisor process that
        journaled them, so a dead recorded owner proves the charge is
        reusable. Detached PackVM charges can outlive their owner and still
        require exact interrupted-allocation reconciliation.
        """

        released: set[str] = set(dead_owner_reservation_ids(reservations))
        recover = getattr(packvm_provisioner, "recover_interrupted_allocation", None)
        current_fencing = int(active.activation["fencing_token"])
        saved_activation_id = saved_identity.get("activation_id", "")
        if (
            not callable(recover)
            or saved_identity.get("profile_id") != profile_id
            or saved_activation_id == activation_id
            or current_fencing <= 1
            or not reservations
            or any(item.profile_id != profile_id for item in reservations)
        ):
            return tuple(sorted(released))
        activation_name = saved_activation_id.removeprefix("activation:")
        if (
            not activation_name
            or len(activation_name) > 255
            or Path(activation_name).name != activation_name
        ):
            return tuple(sorted(released))
        try:
            envelope = json.loads(
                (
                    authority_workspace
                    / "activation"
                    / "activations"
                    / f"{activation_name}.json"
                ).read_text(encoding="utf-8")
            )
            saved_activation = envelope["activation"]
            saved_fencing = saved_activation["fencing_token"]
        except (OSError, KeyError, TypeError, ValueError, json.JSONDecodeError):
            return tuple(sorted(released))
        if (
            not isinstance(saved_activation, Mapping)
            or type(saved_fencing) is not int
            or saved_fencing < 1
            or saved_fencing >= current_fencing
            or any(
                saved_activation.get(field) != saved_identity.get(field)
                for field in (
                    "profile_id",
                    "profile_revision",
                    "activation_id",
                    "plan_digest",
                )
            )
        ):
            return tuple(sorted(released))
        candidates = {
            (
                f"domain.provider."
                f"{binding.principal_ref.value.removeprefix('sha256:')[:24]}."
                f"{saved_fencing}",
                item.reservation_id,
                binding.function.implementation_digest,
            )
            for item in reservations
            for binding in catalog_bindings
            if binding.variant.execution_kind is ExecutionKind.PACK_VM
        }
        for domain_id, reservation_id, executable_digest in sorted(candidates):
            if recover(
                domain_id=domain_id,
                reservation_id=reservation_id,
                executable_digest=executable_digest,
            ):
                released.add(reservation_id)
        return tuple(sorted(released))

    native_admission_rules = [
        (
            binding,
            CONVERSATION_GET_MINIMUM_MEMORY,
            is_native_conversation_read_route,
        )
        for binding in native_conversation_get_bindings.values()
    ]
    if native_model_access_effect_edges is not None:
        model_access_outer = native_model_access_effect_edges[0]
        native_admission_rules.append((
            model_access_outer.resolved_binding,
            MINIMUM_PREPARE_MEMORY,
            lambda context, payload: (
                context.caller_principal.value == model_access_outer.caller.principal_id
                and payload.get("phase") == "prepare"
                and payload.get("effect_kind") == "provider_model_access"
                and parent_invocation_scopes.lookup(context.caller_session_id) is None
            ),
        ))
    if saved_calculator_route:
        native_admission_rules.append((
            saved_calculator_route[1].resolved_binding,
            SAVED_CALCULATOR_MINIMUM_MEMORY,
            lambda context, payload: payload.get("tool_id") == "calculator"
            and saved_calculator_lineage(
                context, parent_invocation_scopes.lookup(context.caller_session_id),
                validation=True, admission=True,
            ) is not None,
        ))
        native_admission_rules.append((
            saved_calculator_route[-1].resolved_binding,
            SAVED_CALCULATOR_MINIMUM_MEMORY,
            lambda context, _payload: saved_calculator_lineage(
                context, parent_invocation_scopes.lookup(context.caller_session_id),
                validation=False, admission=True,
            ) is not None,
        ))
    native_admission_rules.extend(
        (
            binding,
            PROVIDER_SNAPSHOT_MINIMUM_MEMORY,
            lambda context, payload, operation_id=binding.operation.operation_id:
                native_provider_snapshot_source(context, payload, operation_id) is not None
                or native_model_access_snapshot_source(context, payload, operation_id) is not None,
        )
        for binding in native_provider_snapshot_bindings.values()
    )
    native_admission_rules.extend(
        (binding, SAVED_RECEIPT_MINIMUM_MEMORY, is_native_saved_receipt_route)
        for binding in native_saved_receipt_bindings.values()
    )
    native_admission_rules.extend(
        (
            binding,
            SAVED_TURN_SETTLEMENT_MINIMUM_MEMORY,
            partial(is_native_saved_turn_settlement_route, routes=routes),
        )
        for binding, routes in native_turn_settlement_bindings.values()
    )
    if native_turn_cancellation_key is not None and native_stop_edge is not None:
        native_admission_rules.append((
            native_stop_edge.resolved_binding,
            SAVED_TURN_CANCELLATION_MINIMUM_MEMORY,
            lambda context, payload: native_stop_id(context, payload) is not None,
        ))
    native_admission_rules.extend(
        (
            binding,
            CONVERSATION_CONFIRMATION_MINIMUM_MEMORY,
            is_native_conversation_confirmation_route,
        )
        for binding in native_conversation_confirmation_bindings.values()
    )
    native_admission_rules.extend(
        (binding, SAVED_TURN_READ_MINIMUM_MEMORY, is_native_saved_turn_read_route)
        for binding in native_saved_turn_read_bindings.values()
    )
    native_admission_rules.extend(
        (binding, SAVED_INPUT_MINIMUM_MEMORY, is_native_saved_input_route)
        for binding in native_saved_input_bindings.values()
    )
    native_admission_rules.extend(
        (binding, SAVED_TURN_START_MINIMUM_MEMORY, is_native_saved_turn_start_route)
        for binding in native_saved_turn_start_bindings.values()
    )
    if native_broker_status_key is not None and broker_binding is not None:
        native_admission_rules.append((
            broker_binding,
            MINIMUM_PREPARE_MEMORY,
            is_native_calendar_broker_status_route,
        ))
    native_admission_rules.extend(
        (
            binding,
            MODEL_RESOLVE_MINIMUM_MEMORY,
            partial(is_native_model_resolve_route, operation_id=operation_id),
        )
        for (_, operation_id, _), binding in native_model_resolve_bindings.items()
    )
    native_admission_rules.extend(
        (
            binding,
            AI_ROUTING_MINIMUM_MEMORY,
            partial(is_native_ai_routing_route, operation_id=operation_id),
        )
        for (_, operation_id, _), binding in native_ai_routing_bindings.items()
    )
    native_admission_rules.extend(
        (
            edges[0].resolved_binding,
            AI_ROUTING_MINIMUM_MEMORY,
            partial(is_native_gateway_projection_route, role=role, edges=edges),
        )
        for role, edges in (gateway_result_routes | gateway_policy_routes).values()
    )
    if reviewer_quote_result_captured and reviewer_quote_edge is not None:
        native_admission_rules.append((
            reviewer_quote_edge.resolved_binding,
            AI_ROUTING_MINIMUM_MEMORY,
            is_native_reviewer_gateway_quote_projection_route,
        ))
    if reviewer_generate_result_captured and reviewer_generate_edge is not None:
        native_admission_rules.append((
            reviewer_generate_edge.resolved_binding,
            AI_ROUTING_MINIMUM_MEMORY,
            is_native_reviewer_gateway_generate_projection_route,
        ))
    if native_saved_append_binding is not None:
        native_admission_rules.append((
            native_saved_append_binding,
            CONVERSATION_APPEND_MINIMUM_MEMORY,
            is_native_saved_append_route,
        ))
    saved_executions = (
        native_saved_execution, *native_calendar_saved_executions.values(),
    )
    native_admission_rules.extend(
        (
            native.binding,
            SAVED_ORCHESTRATION_MINIMUM_MEMORY,
            lambda context, _, *, domain_id=native.domain_id: (
                context.target_domain_id == domain_id
            ),
        )
        for native in saved_executions
        if native is not None
    )
    if native_conversation is not None:
        native_admission_rules.append((
            native_conversation.binding,
            CONVERSATION_COMPLETE_MINIMUM_MEMORY,
            lambda context, _: context.target_domain_id == native_conversation.domain_id,
        ))
    if native_workflow_messages is not None:
        native_admission_rules.append((
            native_workflow_messages.binding,
            NativeWorkflowMessagesBackend.memory_reservation_bytes,
            lambda context, _: context.target_domain_id == native_workflow_messages.domain_id,
        ))
    native_admission_rules.extend(
        (
            native.binding,
            APPLICATION_PRESENTATION_MINIMUM_MEMORY,
            lambda context, _, *, domain_id=native.domain_id: (
                context.target_domain_id == domain_id
            ),
        )
        for native in native_presentation_bindings.values()
    )
    native_admission_rules.extend(
        (
            native.binding,
            SHELL_POLICY_MINIMUM_MEMORY,
            lambda context, _, *, native=native: native.matches(
                context, native.binding,
            ),
        )
        for native in native_shell_policy_bindings.values()
    )
    native_admission_rules.extend(
        (
            native.binding,
            native.backend.memory_reservation_bytes,
            lambda context, _, *, native=native: native.matches(
                context, native.binding,
            ),
        )
        for native in native_nested_wasm_bindings.values()
    )
    native_admission_rules.extend(
        (
            binding,
            SAVED_LOCAL_CHAT_MINIMUM_MEMORY,
            is_native_saved_local_chat_route,
        )
        for binding in saved_local_chat_bindings.values()
    )
    if native_model_save_key is not None and native_model_save_edge is not None:
        native_admission_rules.append((
            native_model_save_edge.resolved_binding,
            NATIVE_MODEL_SETTINGS_MEMORY,
            is_native_model_save_route,
        ))
    if native_model_settings_key is not None and native_model_settings_edge is not None:
        native_admission_rules.append((
            native_model_settings_edge.resolved_binding,
            NATIVE_MODEL_SETTINGS_MEMORY,
            is_native_model_settings_route,
        ))
    for role, (outer, _, _) in native_ui_settings_view_edges.items():
        if (*outer.binding_key[1:], outer.target.principal_id) in native_ui_settings_view_keys:
            native_admission_rules.append((
                outer.resolved_binding,
                NATIVE_UI_SETTINGS_VIEW_MEMORY,
                partial(is_native_ui_settings_view_route, role=role),
            ))
    if native_ui_preferences_key is not None and native_ui_preferences_edge is not None:
        native_admission_rules.append((
            native_ui_preferences_edge.resolved_binding,
            NATIVE_UI_PREFERENCES_MEMORY,
            is_native_ui_preferences_route,
        ))
    for method, binding in native_ui_model_state_bindings.items():
        native_admission_rules.append((
            binding,
            NATIVE_UI_MODEL_STATE_MEMORY,
            lambda context, payload, *, method=method: (
                is_native_ui_model_state_route(context, payload, method)
            ),
        ))
    if native_conversation_title_edge is not None:
        native_admission_rules.append((
            native_conversation_title_edge.resolved_binding,
            MINIMUM_PREPARE_MEMORY,
            is_native_conversation_title_route,
        ))
    if native_remote_publication_edge is not None:
        native_admission_rules.append((
            native_remote_publication_edge.resolved_binding,
            MINIMUM_PREPARE_MEMORY,
            is_native_remote_publication_route,
        ))
    if native_model_access_execute_edge is not None:
        native_admission_rules.append((
            native_model_access_execute_edge.resolved_binding,
            MINIMUM_PREPARE_MEMORY,
            is_native_model_access_publication_route,
        ))
    if native_provider_prepare_planner is not None:
        memory = native_provider_prepare_planner.memory_bytes
        if native_prepare_key is not None and native_prepare_edges is not None:
            native_admission_rules.append(
                (
                    native_prepare_edges[1].resolved_binding,
                    memory,
                    is_native_prepare_route,
                )
            )
        if native_execute_key is not None and native_execute_edge is not None:
            native_admission_rules.append(
                (native_execute_edge.resolved_binding, memory, is_native_execute_route)
            )
    production_admission = _PlanAdmission(
        profile_id=profile_id,
        activation_id=activation_id,
        plan=plan,
        state_path=authority_workspace / "admission" / "reservations.json",
        confirmed_supervisor_release=confirmed_supervisor_release,
        native_bindings=tuple(native_admission_rules),
    )
    use_native_wasm = (
        native_saved_execution is not None
        or bool(native_calendar_saved_executions)
        or native_conversation is not None
        or native_workflow_messages is not None
        or bool(native_shell_policy_bindings)
        or bool(native_nested_wasm_bindings)
        or bool(native_presentation_bindings)
    )
    if use_native_wasm:
        authority_control.install_native_wasm_binding_resolver(selected_native_authority)
    broker = runtime.broker(
        authority_store=authority_store,
        adapters=AdapterPlanner(()),
        adapter_executor=_NoAdapterExecution(),
        backends=backend_registry,
        materialization=MaterializationCoordinator(),
        admission=production_admission,
        reconciliation=InMemoryReconciliationStore(),
        authority_adapter=authority_control,
        acceptance_receipts=acceptance_receipts,
        native_wasm_binding_for=(
            selected_native_wasm_binding if use_native_wasm else None
        ),
    )
    activation_digest = canonical_digest(active.activation)
    edge_candidates_by_operation: dict[tuple[str, str], list[_CapturedPlanEdge]] = {}
    for captured_edge in captured_edges:
        operation_key = (
            captured_edge.resolved_binding.operation.contract_id,
            captured_edge.resolved_binding.operation.operation_id,
        )
        edge_candidates_by_operation.setdefault(operation_key, []).append(captured_edge)

    caller_sessions: set[str] = set()
    caller_sessions_lock = threading.RLock()

    def select_edge(
        contract_id: str,
        operation_id: str,
        session_id: str,
    ) -> _CapturedPlanEdge:
        """Select one exact signed edge; never fall back by operation name."""

        candidates = tuple(edge_candidates_by_operation.get((contract_id, operation_id), ()))
        if not candidates:
            raise AuthorityDenied("operation edge is outside the captured Profile")
        with caller_session_bindings_lock:
            bound_caller = caller_session_bindings.get(session_id)
        if bound_caller is not None:
            matches = tuple(edge for edge in candidates if edge.caller.principal_id == bound_caller)
            if len(matches) != 1:
                raise AuthorityDenied("authenticated nested caller edge is invalid")
            return matches[0]
        # An external panel session belongs to the captured Shell, never to
        # an arbitrary Provider which happens to call the same operation.
        # Nested Provider sessions above retain their exact Host binding.
        shell_candidates = tuple(
            edge for edge in candidates if edge.caller.principal_id in shell_principal_ids
        )
        if len(shell_candidates) != 1:
            raise AuthorityDenied(
                "operation does not identify one captured Shell caller edge"
            )
        return shell_candidates[0]

    def context_for(contract_id: str, operation_id: str, session_id: str) -> RequestContext:
        if not isinstance(session_id, str) or not session_id.strip() or len(session_id) > 512:
            raise AuthorityDenied("authenticated session binding is invalid")
        captured_edge = select_edge(contract_id, operation_id, session_id)
        caller = captured_edge.caller
        target = captured_edge.target
        target_suffix = target.principal_id.removeprefix("sha256:")[:24]
        native = physical_wasm_for_edge(captured_edge)
        # One authenticated panel session may invoke operations whose
        # resolved Shell caller principals differ.  Authority session
        # bindings are principal-specific, so include that exact caller in
        # the Host-derived session identity instead of reusing a session
        # already bound to another caller.
        resolved_authority_session_id = authority_session_id(
            session_id,
            caller.principal_id,
        )
        if (
            captured_edge is calendar_orchestration_edge
            and native_calendar_saved_executions
        ):
            calendar = selected_calendar_orchestration(resolved_authority_session_id)
            if calendar is not None:
                native = native_calendar_saved_executions[calendar.start.route.caller]
        caller_suffix = canonical_digest(
            {
                "session_id": resolved_authority_session_id,
                "caller": caller.principal_id,
            }
        ).removeprefix("sha256:")[:24]
        context = RequestContext(
            request_id="request." + secrets.token_hex(16),
            trace_id="trace." + secrets.token_hex(16),
            caller_principal=OpaqueAuthorityRef(caller.principal_id),
            profile_id=str(profile["profile_id"]),
            activation_id=str(active.activation["activation_id"]),
            activation_digest=activation_digest,
            plan_digest=str(plan["plan_digest"]),
            profile_revision=str(plan["profile_revision"]),
            security_epoch=int(active.activation["security_epoch"]),
            caller_session_id=resolved_authority_session_id,
            caller_domain_id=f"domain.panel.{caller_suffix}.{activation_suffix}",
            caller_boot_epoch=1,
            target_domain_id=(
                native.domain_id if native is not None
                else f"domain.provider.{target_suffix}.{activation_suffix}"
            ),
            target_boot_epoch=1,
            target_backend_digest=(
                native.backend_digest if native is not None else target_backend_digests.get(
                    target.principal_id,
                    canonical_digest({
                        "backend": "captured-but-not-materialized",
                        "target": target.principal_id,
                    }),
                )
            ),
            profile_authority_digest=str(active.activation["profile_authority_snapshot_digest"]),
            fencing_token=int(active.activation["fencing_token"]),
            handle_namespace=f"activation.{target_suffix}",
        )
        with caller_sessions_lock:
            if resolved_authority_session_id not in caller_sessions:
                caller_domain = _execution_domain(
                    domain_id=context.caller_domain_id,
                    principal=caller,
                    active=active,
                    boundary=DomainBoundary.UNPRIVILEGED_WORKER,
                    channel_seed=f"panel:{session_id}",
                )
                _register_exact_domain(
                    authority_store,
                    authority_control,
                    caller_domain,
                    session_id=resolved_authority_session_id,
                    principal=caller,
                )
                caller_sessions.add(resolved_authority_session_id)
        return context

    def presentation_backend_for(
        binding: ResolvedOperationBinding,
    ) -> ExecutionBackend | None:
        return next((
            native.backend for native in native_presentation_bindings.values()
            if native.binding == binding
        ), None)

    def shell_policy_backend_for(
        binding: ResolvedOperationBinding,
    ) -> ExecutionBackend | None:
        # The provider row is target-scoped; dispatch still selects one of the
        # two caller-scoped bindings through selected_native_authority.
        return next((
            native.backend for native in native_shell_policy_bindings.values()
            if native.binding == binding
        ), None)

    def ready_native_backend(
        binding: ResolvedOperationBinding,
    ) -> ExecutionBackend | None:
        if native_workflow_messages is not None and native_workflow_messages.binding == binding:
            if native_provider_runtime is None or native_workflow_messages_edge is None:
                raise BackendUnavailableError("native Workflow messages is unavailable")
            native_provider_runtime[1]()
            provider, grant = profile_edge_authority_records[native_workflow_messages_edge.binding_key]
            assert_original_workflow_messages_provider_current()
            if (
                grant is None
                or authority_store.is_revoked("grant", grant.grant_id)
                or authority_store.is_revoked("provider_authority", provider.record_id)
            ):
                raise AuthorityDenied("native Workflow messages authority was revoked")
            return native_workflow_messages.backend
        if native_conversation is not None and native_conversation.binding == binding:
            if native_provider_runtime is None or native_conversation_edge is None:
                raise BackendUnavailableError("native Conversation is unavailable")
            native_provider_runtime[1]()
            provider, grant = profile_edge_authority_records[
                native_conversation_edge.binding_key
            ]
            assert_original_conversation_provider_current()
            if (
                grant is None
                or authority_store.is_revoked("grant", grant.grant_id)
                or authority_store.is_revoked("provider_authority", provider.record_id)
            ):
                raise AuthorityDenied("native Conversation authority was revoked")
            require_native_conversation_gateway()
            return native_conversation.backend
        backend = shell_policy_backend_for(binding)
        if backend is not None:
            if native_provider_runtime is None:
                raise BackendUnavailableError("native Shell policy is unavailable")
            native_provider_runtime[1]()
            for native in native_shell_policy_bindings.values():
                if native.binding == binding:
                    assert_original_shell_policy_authority_current(native.domain_id)
            return backend
        nested_bindings = [
            native for native in native_nested_wasm_bindings.values()
            if native.binding == binding
        ]
        if nested_bindings:
            if native_provider_runtime is None:
                raise BackendUnavailableError("native nested Wasm Launcher is unavailable")
            native_provider_runtime[1]()
            for native in nested_bindings:
                assert_native_nested_wasm_authority_current(native)
            return nested_bindings[0].backend
        backend = presentation_backend_for(binding)
        if backend is not None:
            if native_provider_runtime is None:
                raise BackendUnavailableError("native Application presentation is unavailable")
            native_provider_runtime[1]()
            for native in native_presentation_bindings.values():
                if native.binding == binding:
                    assert_original_presentation_provider_current(native.domain_id)
        return backend

    providers: dict[str, tuple[Mapping[str, Any], ...]] = {}
    provider_keys: set[tuple[str, str, str]] = set()
    for binding in plan["bindings"]:
        binding_key = (
            str(binding["caller_function_id"]),
            str(binding["contract_id"]),
            str(binding["operation_id"]),
        )
        resolved_binding = resolved_binding_by_edge[binding_key]
        provider_key = (
            resolved_binding.operation.contract_id,
            resolved_binding.operation.operation_id,
            resolved_binding.principal_ref.value,
        )
        if provider_key in provider_keys:
            continue
        provider_keys.add(provider_key)
        backend_error: str | None = None
        projected_backend: ExecutionBackend | None
        try:
            projected_backend = (
                native_saved_execution.backend
                if native_saved_execution is not None
                and resolved_binding == native_saved_execution.binding
                else native_conversation.backend
                if native_conversation is not None
                and resolved_binding == native_conversation.binding
                else native_workflow_messages.backend
                if native_workflow_messages is not None
                and resolved_binding == native_workflow_messages.binding
                else shell_policy_backend_for(resolved_binding)
                or presentation_backend_for(resolved_binding)
                or next((
                    native.backend for native in native_nested_wasm_bindings.values()
                    if native.binding == resolved_binding
                ), None)
                or broker._backends.select(resolved_binding)
            )
        except Exception as error:
            projected_backend = None
            backend_error = str(error) or "production backend is unavailable"
        function_principal = binding["function_principal"]
        function_id = str(function_principal["function_id"])
        pack_id = str(binding["pack_id"])
        pack_manifest = catalog.packs.get(pack_id)
        pack_identity = (
            pack_manifest.get("pack")
            if isinstance(pack_manifest, Mapping)
            else None
        )
        if not isinstance(pack_identity, Mapping):
            raise AuthorityDenied("selected Provider Pack identity is unavailable")
        pack_display_name = pack_identity.get("display_name")
        pack_description = pack_identity.get("description", "")
        if not isinstance(pack_display_name, str) or not pack_display_name.strip():
            raise AuthorityDenied("selected Provider Pack display name is invalid")
        if not isinstance(pack_description, str):
            raise AuthorityDenied("selected Provider Pack description is invalid")
        provider_prefix = f"{pack_id}."
        provider_instance_id = (
            function_id.removeprefix(provider_prefix)
            if function_id.startswith(provider_prefix)
            else function_id
        )
        if not provider_instance_id:
            raise AuthorityDenied("selected Provider instance identity is invalid")
        providers.setdefault(binding["contract_id"], ())
        providers[binding["contract_id"]] += (
            {
                "provider_id": function_id,
                "provider_instance_id": provider_instance_id,
                "pack_id": pack_id,
                "pack_display_name": pack_display_name.strip(),
                "pack_description": pack_description.strip(),
                "function_id": function_id,
                "principal_id": resolved_binding.principal_ref.value,
                "implementation_digest": resolved_binding.function.implementation_digest,
                "contract_id": binding["contract_id"],
                "operation_id": binding["operation_id"],
                "effect_class": resolved_binding.operation.effect_class.value,
                "artifact_digest": binding["artifact_digest"],
                **(
                    {
                        "backend_id": projected_backend.status.backend_id,
                        "backend_digest": projected_backend.status.backend_digest,
                    }
                    if projected_backend is not None
                    else {}
                ),
                **(
                    {"backend_unavailable_reason": backend_error}
                    if backend_error is not None
                    else {}
                ),
                "profile_id": profile["profile_id"],
                "profile_revision": plan["profile_revision"],
                "activation_id": active.activation["activation_id"],
                "plan_digest": plan["plan_digest"],
            },
        )

    captured_activation = dict(active.activation)
    captured_profile = dict(active.resolved.profile)
    captured_lock = dict(active.resolved.lock)
    captured_plan = dict(active.resolved.plan)

    def assert_current_capture() -> None:
        _check_shared_capture(_assert_current_capture)

    def _assert_current_capture() -> None:
        from ..pack_control_v4 import PackControlDenied
        from .profile_capture import capture_active_profile

        # Reuse only the explicit operation-local capture opened by the HTTP
        # boundary or runtime-surface operation. Outside that scope this is
        # still a fresh canonical capture on every assertion.
        with runtime_user_data_scope(authority_user_data):
            current = capture_active_profile()
        if (
            dict(current.activation) != captured_activation
            or dict(current.resolved.profile) != captured_profile
            or dict(current.resolved.lock) != captured_lock
            or dict(current.resolved.plan) != captured_plan
            or authority_store.security_epoch != int(captured_activation["security_epoch"])
        ):
            raise AuthorityDenied(
                "captured Profile activation is stale",
                code="stale_revision",
            )
        if _pack_root_identities(pack_roots) != captured_pack_root_identities:
            raise AuthorityDenied(
                "captured Pack filesystem identity changed",
                code="digest_mismatch",
            )
        ui_asset_packs.assert_current()
        for pack_id in retained_pack_roots:
            assert_retained_root_current(pack_id)
        host_provider_data.assert_current()
        if captured_dynamic_approvals:
            try:
                with runtime_user_data_scope(authority_user_data):
                    approvals = capture_valid_pack_approvals(
                        captured_dynamic_approvals, verified_active=current,
                    )
            except PackControlDenied:
                raise
            except Exception as error:
                raise AuthorityDenied("captured optional Pack approval is unavailable") from error
            if any(
                approvals[pack_id].get("approval_revision") != revision
                for pack_id, revision in captured_dynamic_approvals.items()
            ):
                raise AuthorityDenied(
                    "captured optional Pack approval changed",
                    code="digest_mismatch",
                )


    if workflow_attempt_port is not None and workflow_assembly is not None:
        workflow_binding = workflow_assembly.binding
        workflow_principal = workflow_binding.principal_ref

        def workflow_session_id(invocation: Any, reservation_id: str) -> str:
            # Stable across approval resume, unique across concurrent attempts.
            # Both owner and reservation identity are verified Host inputs.
            return "session.workflow-attempt." + canonical_digest({
                "owner_principal": invocation.presentation_owner_principal_id,
                "owner_session": invocation.presentation_owner_session_id,
                "profile_id": profile_id,
                "activation_id": activation_id,
                "reservation_id": reservation_id,
            }).removeprefix("sha256:")

        def context_for_workflow_attempt(
            route: Any, invocation: Any, reservation_id: str,
        ) -> RequestContext:
            invocation.assert_current()
            if route.caller_principal != workflow_principal:
                raise AuthorityDenied("Workflow caller binding changed")
            session_id = workflow_session_id(invocation, reservation_id)
            owner = (invocation.presentation_owner_principal_id,
                     invocation.presentation_owner_session_id)
            resolved_session_id = bind_nested_session(
                session_id, workflow_principal.value, owner,
            )
            try:
                operation = route.binding.operation
                edge = select_edge(operation.contract_id, operation.operation_id, session_id)
                if edge.resolved_binding != route.binding:
                    raise AuthorityDenied("Workflow child signed binding changed")
                context = context_for(operation.contract_id, operation.operation_id, session_id)
                native = physical_wasm_for_edge(edge)
                matches_target = (
                    native.matches(context, route.binding) if native is not None
                    else context.target_domain_id == authority_target_domain(route.binding)
                )
                if context.caller_principal != workflow_principal or not matches_target:
                    raise AuthorityDenied("Workflow child context binding changed")
                return context
            finally:
                release_nested_session(session_id, resolved_session_id, release_parent=False)

        @contextmanager
        def workflow_execution_scope(context: RequestContext, invocation: Any) -> Iterator[None]:
            invocation.assert_current()
            parent = capture_invocation_scope(invocation.envelope)
            session_id = workflow_session_id(invocation, context.request_id)
            resolved_session_id = bind_nested_session(
                session_id, workflow_principal.value,
                (invocation.presentation_owner_principal_id,
                 invocation.presentation_owner_session_id),
                parent_invocation=parent,
            )
            try:
                if resolved_session_id != context.caller_session_id:
                    raise AuthorityDenied("Workflow execution session changed")
                parent.assert_current()
                yield
                parent.assert_current()
            finally:
                release_nested_session(session_id, resolved_session_id)

        def workflow_evidence_scope(route: Any, invocation: Any, request: Mapping[str, Any]) -> Any:
            invocation.assert_current()
            context = invocation.envelope.context
            if (invocation.envelope.contract_id, invocation.envelope.operation_id,
                    invocation.envelope.target_principal.value) not in workflow_assembly.admitted_invocations:
                raise AuthorityDenied("Workflow evidence parent is outside captured admission")
            return invocation_evidence_registry.dispatch(
                kind=WORKFLOW_EVIDENCE_KIND,
                reference=str(request["request_id"]),
                binding=EvidenceBinding(
                    issuer_principal=workflow_principal.value,
                    target_principal=route.binding.principal_ref.value,
                    contract_id=route.binding.operation.contract_id,
                    contract_version=route.binding.operation.contract_version,
                    operation_id=route.binding.operation.operation_id,
                    payload_digest=digest_payload(request["input"]),
                    idempotency_key=str(request["idempotency_key"]),
                    profile_id=context.profile_id,
                    plan_digest=context.plan_digest,
                    activation_id=context.activation_id,
                    activation_digest=context.activation_digest,
                    security_epoch=context.security_epoch,
                    presentation_owner_principal=invocation.presentation_owner_principal_id,
                    presentation_owner_session=invocation.presentation_owner_session_id,
                ),
                guard=invocation.assert_current,
            )

        workflow_attempt_port.bind(create_workflow_attempt_service_v4(
            WorkflowAttemptServiceConfigV4(
                broker=broker, authority=authority_control, approvals=authority_control,
                routes=workflow_assembly.routes,
                context_for_attempt=context_for_workflow_attempt,
                execution_scope=workflow_execution_scope,
                presentation_owner_scope=pending_effect_owner_scope,
                assert_current_capture=assert_current_capture,
                state_path=host_provider_state_root / profile_id / "workflow-attempts-v4.sqlite3",
                coordinator_principal=workflow_principal,
                coordinator_publisher_lineage=workflow_binding.artifact.publisher_lineage,
                profile_id=profile_id, activation_id=activation_id,
                activation_digest=activation_digest,
                plan_digest=str(plan["plan_digest"]),
                security_epoch=int(active.activation["security_epoch"]),
                admitted_invocations=tuple(
                    (contract, operation, OpaqueAuthorityRef(principal))
                    for contract, operation, principal in workflow_assembly.admitted_invocations
                ),
                stop_principals=workflow_assembly.stop_principals,
                evidence_scope=workflow_evidence_scope,
            )
        ))

    if interactive_effect_port is not None and interactive_effect_coordinator is not None:
        coordinator_binding = interactive_effect_coordinator[1][0]
        coordinator_principal = OpaqueAuthorityRef(coordinator_binding.principal_ref.value)
        routes = _captured_interactive_effect_routes(
            captured_edges,
            coordinator_principal=coordinator_principal,
            dynamic_domain_ids=dynamic_domain_ids,
        )

        def context_for_interactive_effect(
            route: CapturedInteractiveEffectRoute,
            presentation_context: RequestContext,
        ) -> RequestContext:
            """Recreate the signed prepare caller for the execute-only edge."""

            session_id = _nested_host_provider_session_id_for(
                caller_session_id=presentation_context.caller_session_id,
                target_principal_id=route.coordinator_principal.value,
                profile_id=presentation_context.profile_id,
                activation_id=presentation_context.activation_id,
                plan_digest=presentation_context.plan_digest,
            )
            with caller_session_bindings_lock:
                owner = presentation_owner_bindings.get(
                    presentation_context.caller_session_id,
                    (presentation_context.caller_principal.value, presentation_context.caller_session_id),
                )
            resolved_session_id = bind_nested_session(
                session_id, route.coordinator_principal.value, owner,
            )
            try:
                context = context_for(
                    route.spec.execute_contract_id,
                    route.spec.execute_operation_id,
                    session_id,
                )
            finally:
                release_nested_session(session_id, resolved_session_id)
            expected_domain = dynamic_domain_ids.get(
                (
                    route.spec.execute_contract_id,
                    route.spec.execute_operation_id,
                    route.execute_target_principal.value,
                )
            )
            if (
                expected_domain is None
                or context.caller_principal != route.coordinator_principal
                or context.target_domain_id != expected_domain
            ):
                raise AuthorityDenied("interactive effect context binding changed")
            return context

        from tobkiri_host.typed_pending_effect_persistence import (
            TypedPendingEffectPersistence,
        )

        from tobkiri_host.policy_effect_authorization import PolicyEffectAuthorizationAdapter
        from core_runtime.owned_file_approval_v4 import assert_file_request_live

        def authenticated_policy_root(selection_id: str) -> Any:
            root = policy_kernel.policy_roots.get(selection_id)
            if root is None:
                raise AuthorityDenied("native selected policy root unavailable")
            root.resolve_current()
            return root

        policy_effect_authorizations = PolicyEffectAuthorizationAdapter(
            authority=authority_control, broker=broker,
            root_for=authenticated_policy_root,
            owned_file_guard=assert_file_request_live,
        )

        interactive_effect_controller = PendingEffectController(
            persistence=TypedPendingEffectPersistence(authority_control),
            approvals=authority_control,
            policy_authorizations=policy_effect_authorizations,
            coordinator_principal=coordinator_principal,
            coordinator_publisher_lineage=coordinator_binding.artifact.publisher_lineage,
            presentation_owner_scope=pending_effect_owner_scope,
        )
        _recover_interactive_effect_controller(interactive_effect_controller)
        interactive_effect_port.bind(
            HostInteractiveEffectService(
                broker=broker,
                controller=interactive_effect_controller,
                policy_effect_authorization_port=policy_effect_authorizations,
                routes=tuple(routes),
                context_for_execute=context_for_interactive_effect,
                resume_invocation_scope=retained_effect_resume_scope,
                model_access_effect_validator=validate_model_access_effect,
                assert_current_capture=assert_current_capture,
                profile_id=str(profile["profile_id"]),
                activation_id=str(active.activation["activation_id"]),
                plan_digest=str(plan["plan_digest"]),
                security_epoch=int(active.activation["security_epoch"]),
            )
        )

    def effect_scope_for(
        contract_id: str,
        operation_id: str,
        _payload: Mapping[str, Any],
        context: RequestContext | None = None,
    ) -> Mapping[str, Any]:
        """Return the caller-specific effect ceiling for one captured edge."""

        candidates = tuple(edge_candidates_by_operation.get((contract_id, operation_id), ()))
        if context is not None:
            caller_id = context.caller_principal.value
            candidates = tuple(edge for edge in candidates if edge.caller.principal_id == caller_id)
        if len(candidates) != 1:
            raise AuthorityDenied("operation effect edge is ambiguous or outside the Profile")
        return candidates[0].ceilings.caller_effect.to_dict()

    executor_bindings = tuple(
        binding
        for function_id, bindings, _factory, _backend_id in loaded_host_factories
        if function_id == LOCAL_EXECUTOR_FUNCTION
        for binding in bindings
    )
    consent_route = (optional_captured_consent_route(captured_edges, executor_bindings)
                     if executor_bindings else None)
    ask_saved_tool_execution = None
    if consent_route is not None:
        from tobkiri_host.saved_tool_consent import SavedToolConsentExecution
        from tobkiri_host.saved_tool_context import NestedToolBinding
        from tobkiri_host.consumed_tool_consent import ConsumedConsentVerifier

        def bind_saved_tool_nested(
            invocation: Any, contract_id: str, operation_id: str,
            payload: Mapping[str, Any],
        ) -> NestedToolBinding:
            """Retain the same production ancestry until prepared execution ends."""
            scope = capture_invocation_scope(invocation.envelope)
            scope.assert_current()
            session_id = execution_session_id(invocation.envelope)
            owner = (invocation.presentation_owner_principal_id,
                     invocation.presentation_owner_session_id)
            authority_session_id = bind_nested_session(
                session_id, invocation.envelope.target_principal.value, owner,
                parent_invocation=scope,
            )
            try:
                context = context_for(contract_id, operation_id, session_id)
                ceiling = effect_scope_for(contract_id, operation_id, payload, context)
                if context.caller_principal != executor_bindings[0].principal_ref:
                    raise AuthorityDenied("saved tool nested caller changed")
                return NestedToolBinding(
                    context=context, ceiling=ceiling,
                    caller_publisher_lineage=executor_bindings[0].artifact.publisher_lineage,
                    cancellation_proof=nested_cancellation_proof_for(
                        invocation.envelope, owner[0], owner[1],
                    ),
                    release=lambda: release_nested_session(
                        session_id, authority_session_id,
                    ),
                    inline_parent_scope=scope,
                )
            except BaseException:
                release_nested_session(session_id, authority_session_id)
                raise

        ask_saved_tool_execution = SavedToolConsentExecution(
            broker=broker, authority=authority_control,
            window=authority_approval_window,
            consent_proof=ConsumedConsentVerifier(authority_store),
            entry_guard_registry=saved_tool_entry_guards,
            route=consent_route,
            bind_nested=bind_saved_tool_nested,
            calculator_validator=validate_saved_calculator if saved_calculator_route else None,
        )

    from core_runtime.approval_policy_capabilities_v4 import (
        HostApprovalPolicyCapabilitiesV4,
    )
    def approval_policy_conversation_membership(
        invocation: Any, conversation_id: str, workspace_id: str,
    ) -> bool:
        invocation.assert_current()
        client = invocation.contract_client(
            allowed_contract_ids=frozenset({"tobkiri.resource.conversation.v1"}),
            consumer_pack_id="rumi_host_authority_bridge_pack",
            include_credentials=False,
        )
        result = client.invoke(
            "tobkiri.resource.conversation.v1",
            "rumi_conversation_store_pack.conversation-resource",
            {"profile_id": str(profile["profile_id"]), "operation": "get",
             "conversation_id": conversation_id},
        )
        invocation.assert_current()
        return (isinstance(result, Mapping)
                and isinstance(result.get("conversation"), Mapping)
                and result["conversation"].get("id") == conversation_id
                and isinstance(result["conversation"].get("metadata"), Mapping)
                and result["conversation"]["metadata"].get("workspace_id") == workspace_id)

    policy_projection = None
    if (ask_saved_tool_execution is not None
            and workspace_binding_resolver is not None
            and authority_approval_window_open is not None):
        from core_runtime.bootstrap.saved_tool_policy_composition_v4 import compose_saved_tool_policy_v4

        def current_selected_workspace() -> Mapping[str, Any]:
            return saved_selected_workspace()

        def policy_owner_context(function_id: str) -> HostProviderCaptureContextV4:
            matches = tuple(item for item in loaded_host_factories if item[0] == function_id)
            if len(matches) != 1:
                raise AuthorityDenied("reviewer captured owner source unavailable")
            _, bindings_for_owner, owner_factory, _ = matches[0]
            return host_provider_capture_context(
                bindings_for_owner, workspace_mutation_port=workspace_mutation_port,
                declared_pack_data=capture_provider_pack_data(owner_factory),
            )

        def read_policy_conversation(invocation: Any, conversation_id: str) -> Mapping[str, Any]:
            invocation.assert_current()
            client = invocation.contract_client(
                allowed_contract_ids=frozenset({"tobkiri.resource.conversation.v1"}),
                consumer_pack_id="rumi_tool_local_executor_pack", include_credentials=False,
            )
            result = client.invoke("tobkiri.resource.conversation.v1",
                "rumi_conversation_store_pack.conversation-resource",
                {"profile_id": str(profile["profile_id"]), "operation": "get",
                 "conversation_id": conversation_id})
            invocation.assert_current()
            conversation = result.get("conversation") if isinstance(result, Mapping) else None
            if not isinstance(conversation, Mapping):
                raise AuthorityDenied("policy conversation resource unavailable")
            return conversation

        try:
            composed_policy = compose_saved_tool_policy_v4(
                broker=broker, authority=authority_control, store=authority_store,
                kernel=policy_kernel, catalog=runtime.composition.catalog,
                profile_id=str(profile["profile_id"]), edges=tuple(captured_edges),
                bindings=tuple(catalog_bindings), window=authority_approval_window,
                ask=ask_saved_tool_execution, bind_nested=bind_saved_tool_nested,
                entry_guards=saved_tool_entry_guards,
                policy_invocations=policy_invocation_registry,
                selection_dispatch=policy_selection_dispatch,
                read_conversation=read_policy_conversation,
                resolve_workspace=workspace_binding_resolver,
                selected_workspace=current_selected_workspace,
                host_context=policy_owner_context, invocation_context=invocation_context,
                bind_nested_session=bind_nested_session,
                release_nested_session=release_nested_session,
                context_for=context_for, effect_scope_for=effect_scope_for,
                capture_invocation_scope=capture_invocation_scope,
                nested_cancellation_proof_for=nested_cancellation_proof_for,
                assert_current_capture=assert_current_capture,
                authority_records=profile_edge_authority_records,
                reviewer_dispatches=reviewer_dispatches,
                captures_reviewer_capabilities_settings=captures_reviewer_capabilities_settings,
                native_saved_calculator_settler=native_saved_calculator_settler,
                native_provider_runtime=lambda: native_provider_runtime,
                calculator_validator=validate_saved_calculator if saved_calculator_route else None,
                dispatch_capture={"profile_revision": str(plan["profile_revision"]),
                    "plan_digest": str(plan["plan_digest"]),
                    "activation_id": str(active.activation["activation_id"]),
                    "security_epoch": int(active.activation["security_epoch"])},
            )
        except (AuthorityDenied, PermissionError, KeyError, LookupError):
            # Optional topology does not prevent local-first startup or native ask.
            saved_tool_consent_port.bind(ask_saved_tool_execution)
        else:
            saved_tool_consent_port.bind(composed_policy.execute)
            saved_tool_mode_admission_holder[0] = composed_policy.admit
            policy_projection = composed_policy.project
    elif ask_saved_tool_execution is not None:
        saved_tool_consent_port.bind(ask_saved_tool_execution)

    approval_policy_capabilities_holder.append(HostApprovalPolicyCapabilitiesV4(
        profile_id=str(profile["profile_id"]),
        activation_id=str(active.activation["activation_id"]),
        capture={"plan_digest": str(plan["plan_digest"]),
                 "activation_digest": activation_digest,
                 "security_epoch": int(active.activation["security_epoch"])},
        assert_current_capture=assert_current_capture,
        workspace_binding=workspace_binding_resolver,
        policy_projection=policy_projection,
        conversation_membership=approval_policy_conversation_membership,
    ))

    wake_drivers: list[CapturedWakeDriverV4] = []

    def close_wake_drivers() -> None:
        """Fence Host sources before any Broker shutdown or read restart."""
        close_captured_wake_drivers_v4(wake_drivers)

    from ..captured_pack_ui_assets_v4 import CapturedPackUIAssets
    from ..pack_boundary import load_pack_catalog, resolve_pack_root

    ui_baseline_records = load_pack_catalog()
    ui_artifact_pins = {
        str(row["identity"]): str(row["artifact_digest"])
        for row in lock["effective_set"]
    }

    def capture_selected_pack_ui_assets(
        owner_pack_id: str, index_file: str,
    ) -> CapturedPackUIAssets | None:
        """Bind a trusted mount to its exact selected Pack, never its latest revision."""
        root = pack_roots.get(owner_pack_id)
        if root is None:
            dispatch.assert_current()
            return ui_asset_packs.capture(
                owner_pack_id, index_file, assert_current=dispatch.assert_current,
            )
        dispatch.assert_current()
        assert_retained_root_current(owner_pack_id)
        pin = ui_artifact_pins[owner_pack_id]
        baseline = ui_baseline_records.get(owner_pack_id)
        legacy_builtin = (
            baseline is not None
            and root == resolve_pack_root(owner_pack_id, ecosystem_root)
            and compile_pack_root(root).artifact.digest == pin
        )

        def assert_ui_current() -> None:
            dispatch.assert_current()
            assert_retained_root_current(owner_pack_id)

        return CapturedPackUIAssets.capture(
            pack_id=owner_pack_id,
            artifact_digest=pin,
            pack_root=root,
            owner_root=authority_user_data,
            index_file=index_file,
            assert_current=assert_ui_current,
            legacy_builtin=legacy_builtin,
        )

    dispatch = runtime.dispatch_session(
        broker=broker,
        context_for=context_for,
        effect_scope_for=effect_scope_for,
        providers=providers,
        authority_control=authority_control,
        current_capture_check=assert_current_capture,
        pack_ui_assets_for=capture_selected_pack_ui_assets,
        owned_authority_store=authority_store,
        close_callbacks=(
            *close_callbacks,
            *((workspace_mutation_port.close,) if workspace_mutation_port else ()),
            *((control_session.close,) if control_session is not None else ()),
            *tuple(
                backend.close
                for backend in (*owned_packvm_backends, *owned_wasm_backends)
                if callable(getattr(backend, "close", None))
            ),
        ),
        stop_callbacks=(
            close_wake_drivers,
            cancellation_handles.close,
            *((control_session.cancel_pending_reads,) if control_session is not None else ()),
        ),
        before_close_callbacks=(close_wake_drivers,),
        native_provider_runtime_publish=(
            publish_native_provider_runtime
            if (native_remote_publication_edge is not None
                or native_conversation_title_edge is not None
                or native_model_access_effect_edges is not None
                or native_model_access_execute_edge is not None
                or native_execute_key is not None or native_conversation_get_bindings
                or native_saved_receipt_bindings or native_model_resolve_bindings
                or native_ai_routing_bindings
                or gateway_projection_keys
                or native_turn_settlement_bindings or native_conversation_confirmation_bindings
                or native_turn_cancellation_key is not None
                or native_saved_turn_read_bindings
                or native_saved_turn_start_bindings
                or native_saved_input_bindings
                or (native_saved_calculator_settler is not None
                    and policy_projection is not None)
                or saved_calculator_route
                or native_saved_append_key is not None or native_saved_execution is not None
                or native_calendar_saved_executions
                or saved_local_chat_routes or native_provider_snapshot_bindings
                or native_presentation_bindings
                or native_ui_settings_view_keys
                or native_shell_policy_bindings
                or native_nested_wasm_bindings
                or saved_file_route
                or native_workflow_messages is not None
                or native_conversation is not None)
            else None
        ),
        native_readiness_for=(
            ready_native_backend
            if (native_presentation_bindings or native_shell_policy_bindings
                or native_nested_wasm_bindings
                or native_conversation is not None
                or native_workflow_messages is not None)
            else None
        ),
    )
    dispatch_holder.append(dispatch)
    for wake_port, declaration, owner_binding in captured_wake_ports:
        owner_id = owner_binding.principal_ref.value
        candidates = tuple(edge for edge in captured_edges
            if edge.caller.principal_id == owner_id
            and edge.resolved_binding.operation.contract_id == declaration.contract_id
            and edge.resolved_binding.operation.operation_id == declaration.operation_id)
        # A declaration creates neither a selected edge nor a Grant. Missing
        # or ambiguous routes keep only the unbound/unavailable public port.
        if len(candidates) != 1:
            continue
        edge = candidates[0]
        target_id = edge.target.principal_id
        identity = {"profile_id": profile_id, "profile_revision": plan["profile_revision"],
            "activation_id": activation_id, "activation_digest": activation_digest,
            "plan_digest": plan["plan_digest"], "security_epoch": active.activation["security_epoch"],
            "owner_artifact": owner_binding.artifact.digest,
            "owner_implementation": owner_binding.function.implementation_digest,
            "target_artifact": edge.resolved_binding.artifact.digest,
            "target_implementation": edge.resolved_binding.function.implementation_digest}
        state_key = canonical_digest({"profile_id": profile_id,
            "function_id": owner_binding.function.function_id}).removeprefix("sha256:")

        @contextmanager
        def wake_context_scope(occurrence: str, *, caller_id: str = owner_id,
                               fixed_declaration: CapturedWakeDeclarationV4 = declaration,
                               fixed_target: str = target_id,
                               session_key: str = state_key) -> Iterator[RequestContext]:
            """Register a dedicated Host clock session for one fresh request."""
            session_id = "wake-" + canonical_digest({"registration": session_key,
                "occurrence": occurrence}).removeprefix("sha256:")
            owner_session = authority_session_id(session_id, caller_id)
            resolved_session = bind_nested_session(session_id, caller_id,
                                                   (caller_id, owner_session))
            try:
                context = context_for(fixed_declaration.contract_id,
                                      fixed_declaration.operation_id, session_id)
                expected_domain = dynamic_domain_ids.get((fixed_declaration.contract_id,
                    fixed_declaration.operation_id, fixed_target))
                if (context.caller_principal.value != caller_id
                        or expected_domain != context.target_domain_id):
                    raise AuthorityDenied("captured wake session edge changed")
                yield context
            finally:
                release_nested_session(session_id, resolved_session)

        def wake_effect_scope(context: RequestContext, *,
                              fixed: CapturedWakeDeclarationV4 = declaration) -> Mapping[str, Any]:
            return effect_scope_for(fixed.contract_id, fixed.operation_id,
                                    fixed.payload, context)

        try:
            wake_drivers.append(bind_production_wake_v4(
                port=wake_port, declaration=declaration, owner_principal_id=owner_id,
                target_principal_id=target_id,
                state_path=host_provider_state_root / "wakes" / f"{state_key}.sqlite3",
                identity=identity, broker=broker, authority=authority_control,
                authority_store=authority_store, context_scope=wake_context_scope,
                effect_scope=wake_effect_scope,
                assert_current=assert_current_capture,
            ))
        except Exception:
            dispatch.close()
            raise
    if control_session is not None and http_contract_bindings:
        if capability_binding_selector is None:
            dispatch.close()
            raise AuthorityDenied("application capability binding selector is unavailable")
        capability_binding = capability_binding_selector(http_contract_bindings)
        if capability_binding is None or capability_binding not in http_contract_bindings:
            dispatch.close()
            raise AuthorityDenied("capability invocation binding is absent or ambiguous")

        @profile_operation_phase("capability_binding")
        def capability_binding_reader() -> tuple[Mapping[str, object], Mapping[str, Any]]:
            from ..pack_control_v4 import capture_pack_catalog_reader

            if capability_binding_snapshot_factory is None:
                raise AuthorityDenied("capability projection factory is unavailable")
            catalog = capture_pack_catalog_reader().read()
            capability = capability_binding_snapshot_factory(
                capability_binding,
                session=dispatch,
                catalog=catalog,
            )
            return capability, catalog

        control_session.bind_capability_reader(capability_binding_reader)
    return dispatch


__all__ = ["capture_production_dispatch"]

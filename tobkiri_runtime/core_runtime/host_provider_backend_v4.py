"""Exact Function-principal routing for captured Host Provider contributions."""

from __future__ import annotations

from tobkiri_host.native_policy_ports import NativePolicySelectionPort

from core_runtime.project_directory_port import ProjectDirectoryPort
from core_runtime.workspace_mount_effect import ProjectMountPersistenceUncertain

from dataclasses import dataclass
from contextlib import AbstractContextManager
from pathlib import Path
from typing import TYPE_CHECKING, Any, Callable, Mapping, Protocol

from tobkiri_host.artifact_materialization import MaterializedArtifactFile
from tobkiri_host.backends import BackendStatus, REQUIRED_PRODUCTION_GATES
from tobkiri_host.broker import RequestEnvelope
from tobkiri_host.contracts import ResolvedOperationBinding
from tobkiri_host.effects import ProviderOutcome, EffectDisposition
from tobkiri_host.errors import AuthorizationError
from tobkiri_host.models import (
    ExecutionKind,
    OpaqueAuthorityRef,
    RuntimeEvidence,
)
from tobkiri_host.ports import (
    AuthorityApprovalWindowPort,
    ChatApprovalContinuationPort,
    InteractiveApprovalPort,
    InteractiveEffectPort,
    ModelSearchPort,
    WorkspaceMutationPort,
)
from tobkiri_host.operation_cancellation import CancellationObservation, OwnedCancellationBinding
from tobkiri_protocol.canonical import canonical_digest
from core_runtime.captured_wake_v4 import CapturedWakePortV4
from core_runtime.invocation_scope_v4 import CapturedInvocationScopeV4

from .invocation_evidence import BoundInvocationEvidence, EvidenceResolver

if TYPE_CHECKING:
    from .workflow_v4.attempt_port import WorkflowAttemptPortV4


@dataclass(frozen=True)
class HostInvocationEvidenceReferenceV4:
    """An issuer-local evidence locator, never a grant or asserted provenance."""

    kind: str
    reference: str


@dataclass(frozen=True)
class HostInvocationEvidenceContributionV4:
    """A read-only resolver supplied by one verified captured Host issuer."""

    kind: str
    issuer_principal_id: str
    resolve: EvidenceResolver
    data_fields: tuple[str, ...] = ()


class HostProviderInvocationContextV4(Protocol):
    """Restricted Host capabilities bound to one authenticated invocation."""

    @property
    def envelope(self) -> RequestEnvelope:
        """Return the Broker-authenticated envelope for this invocation."""

    @property
    def presentation_owner_principal_id(self) -> str:
        """Return the Host-preserved principal which originated this call chain."""

    @property
    def presentation_owner_session_id(self) -> str:
        """Return the Host-preserved session which originated this call chain."""

    @property
    def parent_invocation(self) -> CapturedInvocationScopeV4 | None:
        """Return Host-private authenticated ancestry, never client payload claims."""

    @property
    def cancellation(self) -> OwnedCancellationBinding:
        """Return only this verified factory's owner-scoped cancellation role."""

    @property
    def approved_interrupt(self) -> Any:
        """Return the Host-only approved-delivery interruption binding."""

    @property
    def scheduled_job_cancellation(self) -> Any:
        """Return the Host-private exact granted JobBroker occurrence stop port."""

    def contract_client(
        self,
        *,
        allowed_contract_ids: frozenset[str],
        consumer_pack_id: str,
        include_credentials: bool = True,
    ) -> Any:
        """Build a client restricted to declared contracts and this envelope."""

    def update_conversation_title(
        self, payload: Mapping[str, Any],
    ) -> Mapping[str, Any] | None:
        """Delegate only the exact signed title mutation, or retain its owner."""
        return None

    def model_access_registry_snapshot(self) -> Mapping[str, Any] | None:
        """Read the current Registry for the original bound Model Access operation."""
        return None

    def project_model_access(
        self, phase: str, *, catalog: Mapping[str, Any] | None = None,
    ) -> Mapping[str, Any] | None:
        """Run a pure projection for the admitted Model Access invocation."""
        return None

    def post_saved_local_chat(
        self,
        connection: Mapping[str, Any],
        encoded: bytes,
        deadline_monotonic: float,
    ) -> bytes | dict[str, Any] | None:
        """POST one compiled local chat request under this invocation's authority.

        Return raw response bytes or the projected adapter result. None means
        the route is ineligible or the authenticated launcher declined before
        requesting the body. Failures raise and must never trigger a second POST.
        """
        return None

    @property
    def supports_saved_local_chat_request_compilation(self) -> bool:
        """Report whether this invocation can delegate local chat compilation."""
        return False

    @property
    def supports_saved_local_chat_policy_compilation(self) -> bool:
        """Report whether this invocation can delegate saved model access policy."""
        return False

    def post_saved_local_chat_source(
        self,
        connection: Mapping[str, Any],
        request: Mapping[str, Any],
        deadline_monotonic: float,
        *,
        compile_policy: bool = False,
    ) -> bytes | dict[str, Any] | None:
        """Delegate one authorized local chat request using its source fields.

        Return None when the caller can safely use the compatibility transport.
        """
        return None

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

        Only Host-owned consumers may reach this narrow API: the durable
        attempt idempotency key, the caller's bounded timeout (never wider
        than the envelope deadline) and the digest of the pinned resolved
        input all reach the real ``RequestBroker``.  Implementations that do
        not opt in stay fail-closed.
        """
        raise PermissionError("bounded workflow dispatch is unavailable")

    def invocation_evidence(self, kind: str) -> BoundInvocationEvidence:
        """Read exact one-hop owner evidence carried outside request JSON."""
        raise PermissionError("invocation evidence is unavailable")

    def assert_current(self) -> None:
        """Reject cancelled, expired or stale captured invocations."""


class SavedConversationContextPortV4(Protocol):
    """Fixed operation-local DATA resolver; no module/target selection API."""

    def resolve(
        self, operation: object, conversation: Mapping[str, Any],
    ) -> Mapping[str, Any]: ...

    def retain_effect(
        self, operation: object, conversation: Mapping[str, Any], accepted: Mapping[str, Any],
    ) -> Mapping[str, Any]: ...


@dataclass(frozen=True)
class HostProviderContributionV4:
    """One callable bound to an exact resolved Function operation."""

    contract_id: str
    contract_version: str
    operation_id: str
    principal_id: str
    artifact_digest: str
    implementation_digest: str
    domain_id: str
    invoke: Callable[
        [str, Mapping[str, Any], HostProviderInvocationContextV4],
        Mapping[str, Any],
    ]

    @property
    def key(self) -> tuple[str, str, str]:
        """Return the immutable dispatch key."""
        return self.contract_id, self.operation_id, self.principal_id


@dataclass(frozen=True)
class HostProviderDataRequestV4:
    """Static data prefix requested by a verified factory, if its Pack is selected."""

    pack_id: str
    path_prefix: str


@dataclass(frozen=True)
class CapturedHostPackDataV4:
    """Digest-bound bytes, without a Pack path or an execution capability."""

    pack_id: str
    artifact_digest: str
    path_prefix: str
    files: tuple[MaterializedArtifactFile, ...]


SavedTurnSettlementPort = Callable[
    [str, str, Mapping[str, Any], int | None], dict[str, Any] | None
]
@dataclass(frozen=True)
class SavedGuidanceStopPreparation:
    """An observed prepare result and its optional exact child confirmation."""

    prepared: bool
    confirm_child: Callable[[CancellationObservation], Mapping[str, Any] | None] | None = None


@dataclass(frozen=True)
class SavedTurnCancellationPort:
    """Owner operations borrowed from one signed Stop invocation."""

    cancel: Callable[[CancellationObservation | None], Mapping[str, Any] | None]
    prepare_guidance: Callable[[str | None], SavedGuidanceStopPreparation | None]


SavedConversationConfirmationPort = Callable[
    [Mapping[str, Any]], Mapping[str, Any] | None
]
SavedMessageAppendPort = Callable[[], Mapping[str, Any] | None]


class ProviderConfigurationPublicationDenied(PermissionError):
    """Native admission/transport rejection is not a Registry save outcome."""


ProviderConfigurationPublication = Callable[[Mapping[str, Any], str, Any], bool]
ProviderModelAccessPublication = Callable[
    [str, Mapping[str, Any], int], Mapping[str, Any] | None
]


@dataclass(frozen=True)
class HostProviderCaptureContextV4:
    """Host-owned immutable inputs supplied to a built-in Provider hook."""

    profile_id: str
    plan_digest: str
    security_epoch: int
    activation: Mapping[str, Any]
    state_root: Path
    provider_bindings: tuple[ResolvedOperationBinding, ...]
    catalog_bindings: tuple[ResolvedOperationBinding, ...]
    domain_ids: Mapping[tuple[str, str, str], str]
    user_data_root: Path | None = None
    # Built-in providers receive only narrow Host ports.  The authority
    # kernel/store and workspace coordinator/handle table remain Host-owned.
    interactive_approval_port: InteractiveApprovalPort | None = None
    chat_approval_continuation_port: ChatApprovalContinuationPort | None = None
    authority_approval_window_port: AuthorityApprovalWindowPort | None = None
    model_search_port: ModelSearchPort | None = None
    # This late-bound port is supplied only to the one verified coordinator
    # Function which declares it.  It is unavailable until production capture
    # has built the single Broker for the active Profile.
    interactive_effect_port: InteractiveEffectPort | None = None
    workspace_mutation_port: WorkspaceMutationPort | None = None
    # Activation-owned native selections, supplied only to exact verified hooks.
    directory_selection_port: ProjectDirectoryPort | None = None
    # Supplied only to the exact signed native policy-selection Function.
    action_approval_policy_port: NativePolicySelectionPort | None = None
    declared_pack_data: tuple[CapturedHostPackDataV4, ...] = ()
    # Supplied only to a verified factory declaring one fixed wake target.
    # It cannot reuse an invocation, choose a caller/target or mint a Grant.
    wake_port: CapturedWakePortV4 | None = None
    # Only the exact verified local executor receives this Host-private callable.
    saved_tool_consent_port: Callable[..., Mapping[str, Any]] | None = None
    saved_tool_mode_admission: Callable[[Any], str] | None = None
    # Presentation only, supplied to the verified capabilities resource.
    action_approval_policy_capabilities_port: Callable[..., Mapping[str, Any]] | None = None
    # Host-private inheritance; no selected mode or authority is parsed from Pack payloads.
    selected_tool_policy_port: Callable[[Any], Any] | None = None
    # Only exact Native configure and credential-manage hooks receive this
    # Host-owned port. No budget decision is parsed from renderer flags.
    generation_budget_port: Any | None = None
    # Only the signed configure.execute hook may borrow its live post-ACK writer.
    borrow_provider_configuration_publication: (
        Callable[
            [HostProviderInvocationContextV4],
            AbstractContextManager[ProviderConfigurationPublication | None],
        ] | None
    ) = None
    # The exact Model Access execute shares its original lease and final permit.
    borrow_provider_model_access_publication: (
        Callable[
            [HostProviderInvocationContextV4],
            AbstractContextManager[ProviderModelAccessPublication | None],
        ] | None
    ) = None
    # Target operations selected by this Function's own outgoing Plan edges.
    # This is read-only capture evidence, not a new grant or caller override.
    outbound_catalog_bindings: tuple[ResolvedOperationBinding, ...] | None = None
    workflow_attempt_port: WorkflowAttemptPortV4 | None = None
    borrow_saved_context: (
        Callable[[HostProviderInvocationContextV4], AbstractContextManager[SavedConversationContextPortV4 | None]]
        | None
    ) = None
    # A private port for the current signed Turn factory, bound again per call.
    borrow_saved_turn_settlement: (
        Callable[[HostProviderInvocationContextV4], SavedTurnSettlementPort | None]
        | None
    ) = None
    borrow_saved_turn_cancellation: (
        Callable[[HostProviderInvocationContextV4], SavedTurnCancellationPort | None]
        | None
    ) = None
    # The exact signed completion owner calls this after reading the Turn.
    borrow_saved_conversation_confirmation: (
        Callable[
            [HostProviderInvocationContextV4], SavedConversationConfirmationPort | None
        ] | None
    ) = None
    # The exact signed message owner uses only the admitted append envelope.
    borrow_saved_message_append: (
        Callable[[HostProviderInvocationContextV4], SavedMessageAppendPort | None] | None
    ) = None


@dataclass(frozen=True)
class CapturedHostProviderV4:
    """Contributions and resources owned by one captured Provider hook."""

    contributions: tuple[HostProviderContributionV4, ...]
    close: Callable[[], None]
    evidence_contributions: tuple[HostInvocationEvidenceContributionV4, ...] = ()


class HostProviderFactoryV4(Protocol):
    """Static Host-TCB hook for one exact Function identity."""

    function_id: str

    def capture(
        self,
        context: HostProviderCaptureContextV4,
    ) -> CapturedHostProviderV4:
        """Capture contributions from verified resolved bindings."""


class HostPublicationUnconfirmed(RuntimeError):
    """The native Host call lost confirmation of its final publication."""


class HostSavedTurnSettlementConflict(RuntimeError):
    """The current owner row no longer matches the settlement request."""


class HostSavedTurnSettlementUnconfirmed(HostPublicationUnconfirmed):
    """The owner may have published the saved-turn settlement."""


class ExactHostProviderBackendV4:
    """Route a shared Host substrate by exact resolved Function principal."""

    # A completed canonical metadata write can outlive deadline/capture fencing.
    cancellation_may_leave_effect_operations = frozenset(
        {
            ("tobkiri.service.workspace.project.v1", "workspace.mount.execute"),
        }
    )

    def __init__(
        self,
        contributions: tuple[HostProviderContributionV4, ...],
        *,
        backend_id: str,
        profile_id: str,
        plan_digest: str,
        security_epoch: int,
        invocation_context: Callable[
            [RequestEnvelope], HostProviderInvocationContextV4
        ],
        admission_bound_operations: frozenset[tuple[str, str, str]] = frozenset(),
        native_provider_configuration_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_model_access_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_model_access_replacement_reported: (
            Callable[[RequestEnvelope, BaseException], bool] | None
        ) = None,
        native_model_save_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_conversation_title_replacement_reported: (
            Callable[[RequestEnvelope, BaseException], bool] | None
        ) = None,
        native_model_state_recovered_rejection: (
            Callable[[RequestEnvelope, BaseException], bool] | None
        ) = None,
        native_turn_settlement_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_turn_start_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_turn_cancellation_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_conversation_confirmation_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_conversation_title_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
        native_conversation_append_publication_possible: (
            Callable[[RequestEnvelope], bool] | None
        ) = None,
    ) -> None:
        if not contributions:
            raise ValueError("Host Provider backend requires contributions")
        self._contributions = {item.key: item for item in contributions}
        if len(self._contributions) != len(contributions):
            raise ValueError("duplicate Host Provider contribution")
        self._invocation_context = invocation_context
        self._admission_bound_operations = admission_bound_operations
        self._native_confirmed_publication_rejections = tuple(
            check for check in (
                native_model_state_recovered_rejection,
                native_conversation_title_replacement_reported,
                native_model_access_replacement_reported,
            ) if check is not None
        )
        self._native_publication_checks = tuple(
            check for check in (
                native_provider_configuration_publication_possible,
                native_model_access_publication_possible,
                native_model_save_publication_possible,
                native_turn_settlement_publication_possible,
                native_turn_start_publication_possible,
                native_turn_cancellation_publication_possible,
                native_conversation_confirmation_publication_possible,
                native_conversation_append_publication_possible,
                native_conversation_title_publication_possible,
            ) if check is not None
        )
        if not admission_bound_operations.issubset(self._contributions):
            raise ValueError("Host Provider admission binding is unavailable")
        backend_digest = canonical_digest(
            {
                "backend": "tobkiri.exact-host-provider.v4",
                "backend_id": backend_id,
                "profile_id": profile_id,
                "plan_digest": plan_digest,
                "security_epoch": security_epoch,
                "contributions": [
                    {
                        "contract_id": item.contract_id,
                        "contract_version": item.contract_version,
                        "operation_id": item.operation_id,
                        "principal_id": item.principal_id,
                        "artifact_digest": item.artifact_digest,
                        "implementation_digest": item.implementation_digest,
                        "domain_id": item.domain_id,
                    }
                    for item in sorted(contributions, key=lambda value: value.key)
                ],
            }
        )
        self.status = BackendStatus(
            backend_id=backend_id,
            execution_kind=ExecutionKind.HOST_EXTENSION,
            platform="any-any",
            backend_digest=backend_digest,
            production_enabled=True,
            conformance_only=False,
            satisfied_gates=REQUIRED_PRODUCTION_GATES,
        )

    def supports(self, binding: ResolvedOperationBinding) -> bool:
        """Return true only for one completely matching contribution."""
        contribution = self._contribution(binding)
        return contribution is not None

    def materialize(
        self,
        binding: ResolvedOperationBinding,
        reservation_id: str,
    ) -> RuntimeEvidence:
        """Produce evidence for the exact contribution and no other target."""
        contribution = self._contribution(binding)
        if not reservation_id or contribution is None:
            raise AuthorizationError("Host Provider contribution is unavailable")
        return RuntimeEvidence(
            domain_ref=OpaqueAuthorityRef(contribution.domain_id),
            executable_digest=contribution.implementation_digest,
            backend_digest=self.status.backend_digest,
            authenticated_channel=True,
            nonce_fresh=True,
            resource_reservation_id=(
                reservation_id if contribution.key in self._admission_bound_operations
                else None
            ),
        )

    def invoke(self, request: object) -> ProviderOutcome:
        """Invoke only an envelope matching the captured contribution."""
        if not isinstance(request, RequestEnvelope):
            raise AuthorizationError("Host Provider envelope is invalid")
        key = (
            request.contract_id,
            request.operation_id,
            request.target_principal.value,
        )
        contribution = self._contributions.get(key)
        if (
            contribution is None
            or request.contract_version != contribution.contract_version
            or request.target_domain.value != contribution.domain_id
        ):
            raise AuthorizationError("Host Provider envelope binding is invalid")
        invocation = self._invocation_context(request)
        invocation.assert_current()
        try:
            outcome = ProviderOutcome(
                dict(
                    contribution.invoke(
                        request.operation_id,
                        request.payload,
                        invocation,
                    )
                )
            )
        except ProjectMountPersistenceUncertain:
            if (
                request.contract_id,
                request.operation_id,
            ) not in self.cancellation_may_leave_effect_operations:
                raise
            return ProviderOutcome(None, disposition=EffectDisposition.UNKNOWN)
        except HostPublicationUnconfirmed:
            if not self.publication_may_have_occurred(request):
                raise
            return ProviderOutcome(None, disposition=EffectDisposition.UNKNOWN)
        try:
            invocation.assert_current()
        except Exception:
            if not self.cancellation_may_leave_effect(request):
                raise
            # Report uncertainty through the existing Broker audit/reconciliation
            # path rather than claiming a completed write safely failed.
            return ProviderOutcome(None, disposition=EffectDisposition.UNKNOWN)
        return outcome

    def cancellation_may_leave_effect(self, request: RequestEnvelope) -> bool:
        """Check for a workspace write or this request's publication marker."""
        if (
            request.contract_id,
            request.operation_id,
        ) in self.cancellation_may_leave_effect_operations:
            return True
        return self.publication_may_have_occurred(request)

    def publication_may_have_occurred(self, request: RequestEnvelope) -> bool:
        """Return the capture-owned final permit marker for this exact request."""
        return any(check(request) for check in self._native_publication_checks)

    def confirmed_publication_rejection(
        self, request: RequestEnvelope, error: BaseException,
    ) -> bool:
        """Verify a reported terminal rejection against the captured owner proof."""
        return any(
            confirm(request, error)
            for confirm in self._native_confirmed_publication_rejections
        )

    def cancel(self, request_id: str) -> None:
        """Accept cancellation; individual providers observe durable fences."""
        if not request_id:
            raise AuthorizationError("Host Provider cancellation ID is invalid")

    def terminate(self, domain_id: str) -> None:
        """Reject termination requests outside captured contribution domains."""
        if domain_id not in {item.domain_id for item in self._contributions.values()}:
            raise AuthorizationError("Host Provider domain is invalid")

    def _contribution(
        self,
        binding: ResolvedOperationBinding,
    ) -> HostProviderContributionV4 | None:
        contribution = self._contributions.get(
            (
                binding.operation.contract_id,
                binding.operation.operation_id,
                binding.principal_ref.value,
            )
        )
        if contribution is None:
            return None
        if (
            binding.operation.contract_version != contribution.contract_version
            or binding.artifact.digest != contribution.artifact_digest
            or binding.function.implementation_digest
            != contribution.implementation_digest
        ):
            return None
        return contribution


__all__ = [
    "CapturedHostProviderV4",
    "ExactHostProviderBackendV4",
    "HostProviderCaptureContextV4",
    "HostProviderContributionV4",
    "HostProviderFactoryV4",
    "HostProviderInvocationContextV4",
    "HostPublicationUnconfirmed",
    "HostSavedTurnSettlementConflict",
    "HostSavedTurnSettlementUnconfirmed",
    "SavedTurnSettlementPort",
]

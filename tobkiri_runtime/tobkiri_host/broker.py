"""Canonical fail-closed Request execution and materialization path."""

from __future__ import annotations

from concurrent.futures import Future, ThreadPoolExecutor, TimeoutError
import contextvars
from dataclasses import dataclass, field, replace
import hashlib
import json
import math
import threading
import time
from types import MappingProxyType
from typing import Any, Callable, Mapping, Protocol, Sequence, cast

from .admission import AdmissionEstimate, QueueScope, ResourceReservation
from .acceptance_receipts import AcceptanceReceipt, AcceptanceReceiptPort
from .backends import (
    BackendRegistry,
    ExecutionBackend,
    NativeWasmBinding,
    RequestScopedBackend,
)
from .contracts import (
    AdapterExecutor,
    AdapterPlanner,
    OperationCatalog,
    ResolvedOperationBinding,
)
from .effects import (
    EffectDisposition,
    ProviderOutcome,
    ReconciliationStore,
    raise_ambiguous,
)
from .errors import (
    AdmissionError,
    AmbiguousEffectError,
    AuditUnavailableError,
    AuthorizationError,
    BackendUnavailableError,
    ProviderExecutionError,
    PackVMAcceptanceError,
    RequestTimedOutError,
    RequestCancellationRequestedError,
    ResolutionError,
)
from .models import (
    EffectClass,
    InvocationFrame,
    OpaqueAuthorityRef,
    RequestContext,
    RuntimeEvidence,
)
from .materialization import MaterializationCoordinator, WorkloadInstanceKey
from .ports import (
    AuditPort,
    AuthorityPort,
    FinalAuthorizationQuery,
    OpaqueAuditReservation,
    OpaqueInvocationLease,
    PendingEffectLeaseLink,
    StaticAuthorityQuery,
)
from tobkiri_protocol.canonical import strict_loads
from tobkiri_protocol.data_codec import Limits, clone_payload


# These Host-owned operations are reads even though their signed executable
# metadata uses the broad PRIVILEGED UI effect hint.  Shutdown may cancel
# them without making a committed Profile mutation look like a failed read.
_HOST_CONTROL_READS = frozenset(
    {
        ("tobkiri.host.pack-control.v4", operation)
        for operation in ("catalog.read", "dashboard.read", "pack.status")
    }
    | {
        ("tobkiri.host.control-presentation.v4", operation)
        for operation in (
            "profile.catalog.read",
            "operation.status.read",
            "profile.read",
            "settings.read",
            "topology.contracts.read",
            "topology.operations.read",
            "topology.packs.read",
            "topology.principals.read",
        )
    }
)


@dataclass(frozen=True)
class AdmissionTicket:
    """Reservation returned after bounded queue admission."""

    reservation: ResourceReservation


class RequestAdmissionPort(Protocol):
    """Static metadata validation and bounded fair admission interface.

    Exact required methods:

    * ``estimate`` validates only signed, non-executable metadata and returns
      the measured/declaration/floor/Profile/backend inputs used for charging.
    * ``acquire`` applies global/Profile/caller/Pack/binding quotas, waits no
      longer than the supplied budget, and returns an owned reservation.
    * ``release`` idempotently releases queue/workload accounting.
    """

    def estimate(
        self,
        context: RequestContext,
        binding: ResolvedOperationBinding,
        payload: Mapping[str, Any],
    ) -> AdmissionEstimate:
        """Validate static metadata without importing or executing Pack code."""

    def acquire(
        self,
        scope: QueueScope,
        estimate: AdmissionEstimate,
        wait_timeout_seconds: float,
    ) -> AdmissionTicket:
        """Return an accepted queue reservation or fail before materialization."""

    def release(self, ticket: AdmissionTicket) -> None:
        """Release all queue/workload charges for the ticket."""


class NestedCancellationProof(Protocol):
    """Private Host proof for one exact nested Broker Future tree."""

    def validate_parent(self, cancellation_requested: threading.Event) -> None:
        """Reject a foreign, stale, or already-cancelled parent scope."""

    def reserve_child(self, envelope: "RequestEnvelope") -> int:
        """Reserve a child before Broker submission."""

    def reserve_independent_saved_child(self, envelope: "RequestEnvelope") -> int:
        """Reserve an authenticated saved child with its own cancellation signal."""

    def independent_saved_execution_scope(self, envelope: "RequestEnvelope") -> Any:
        """Enter the private proof of one exact registered saved branch."""

    def reserve_independent_calendar_child(self, envelope: "RequestEnvelope") -> int:
        """Reserve one exact selected Calendar adapter with a fresh signal."""

    def independent_calendar_execution_scope(self, envelope: "RequestEnvelope") -> Any:
        """Enter one enrolled real-Future Calendar execution branch."""

    def abandon_child(self, child_id: int) -> None:
        """Discard a reservation which never submitted work."""

    def bind_child(self, child_id: int, future: Future[object]) -> None:
        """Bind one exact Future to its reservation."""

    def record_queued_cancellation(
        self, child_id: int, future: Future[object]
    ) -> None:
        """Record an unstarted Future cancellation."""

    def record_backend_cancellation(
        self, child_id: int, future: Future[object]
    ) -> None:
        """Record successful authenticated backend cancellation."""

    def record_resource_drain(self, future: Future[object]) -> None:
        """Record release of the exact child execution resources."""


@dataclass(frozen=True)
class RequestEnvelope:
    """Host-generated provider envelope; caller identity is never payload data."""

    context: RequestContext
    target_principal: OpaqueAuthorityRef
    target_domain: OpaqueAuthorityRef
    contract_id: str
    contract_version: str
    operation_id: str
    payload: Mapping[str, Any]
    request_digest: str
    deadline_monotonic: float
    lease: OpaqueInvocationLease
    idempotency_key: str | None
    resource_reservation_id: str | None = None
    cancellation_requested: threading.Event = field(default_factory=threading.Event)


@dataclass(frozen=True)
class PreparedInvocation:
    """Host-only, side-effect-free result of request normalization.

    ``normalized_payload`` is an immutable JSON-shaped snapshot.  The Broker
    thaws a private copy immediately before dispatch, so caller-owned mutable
    payload objects cannot alter a request after its digest is calculated.
    This type is intentionally not a Pack contract or UI response.
    """

    binding: ResolvedOperationBinding
    normalized_payload: Mapping[str, Any]
    request_digest: str
    timeout_ms: int
    deadline_monotonic: float
    idempotency_key: str | None
    binding_fingerprint: Mapping[str, Any]
    context_fingerprint: Mapping[str, Any]
    allow_lossy_adapters: bool
    native_wasm_binding: NativeWasmBinding | None = None

    def to_snapshot(self) -> "PreparedInvocationSnapshot":
        """Create a JSON-only Host-private snapshot for durable pending work."""

        return PreparedInvocationSnapshot(
            contract_id=self.binding.operation.contract_id,
            contract_version=self.binding.operation.contract_version,
            operation_id=self.binding.operation.operation_id,
            normalized_payload=_thaw_payload(self.normalized_payload),
            request_digest=self.request_digest,
            timeout_ms=self.timeout_ms,
            idempotency_key=self.idempotency_key,
            binding_fingerprint=_thaw_payload(self.binding_fingerprint),
            context_fingerprint=_thaw_payload(self.context_fingerprint),
            allow_lossy_adapters=self.allow_lossy_adapters,
        )


@dataclass
class _ActiveRequest:
    """Broker-private shutdown state for one admitted request."""

    cancellation_requested: threading.Event
    effect_class: EffectClass
    operation_key: tuple[str, str]
    completed: threading.Event = field(default_factory=threading.Event)


@dataclass(frozen=True)
class PreparedInvocationSnapshot:
    """JSON-serializable Host-private input for one durable pending effect.

    A future Host store must encrypt this object at rest: normalized payloads
    may contain secrets.  It is not a Pack contract and must never be returned
    through a Pack, UI, or approval status response.
    """

    contract_id: str
    contract_version: str
    operation_id: str
    normalized_payload: Mapping[str, Any]
    request_digest: str
    timeout_ms: int
    idempotency_key: str | None
    binding_fingerprint: Mapping[str, Any]
    context_fingerprint: Mapping[str, Any]
    allow_lossy_adapters: bool

    def __post_init__(self) -> None:
        """Canonicalize every durable field and reject malformed snapshots."""

        _snapshot_text(self.contract_id, "snapshot contract_id")
        _snapshot_text(self.contract_version, "snapshot contract_version")
        _snapshot_text(self.operation_id, "snapshot operation_id")
        _snapshot_digest(self.request_digest, "snapshot request_digest")
        if (
            isinstance(self.timeout_ms, bool)
            or not isinstance(self.timeout_ms, int)
            or self.timeout_ms <= 0
        ):
            raise ValueError("snapshot timeout_ms is invalid")
        if self.idempotency_key is not None:
            _snapshot_text(self.idempotency_key, "snapshot idempotency_key")
        if not isinstance(self.allow_lossy_adapters, bool):
            raise ValueError("snapshot adapter policy is invalid")
        object.__setattr__(
            self,
            "normalized_payload",
            _snapshot_data_mapping(self.normalized_payload),
        )
        object.__setattr__(
            self,
            "binding_fingerprint",
            _snapshot_mapping(
                self.binding_fingerprint,
                "snapshot binding fingerprint",
            ),
        )
        object.__setattr__(
            self,
            "context_fingerprint",
            _snapshot_mapping(
                self.context_fingerprint,
                "snapshot context fingerprint",
            ),
        )

    def to_dict(self) -> dict[str, Any]:
        """Return an encrypted-store-ready JSON document without clock state."""

        return {
            "schema": "tobkiri.prepared-invocation.v1",
            "contract_id": self.contract_id,
            "contract_version": self.contract_version,
            "operation_id": self.operation_id,
            "normalized_payload": _thaw_payload(self.normalized_payload),
            "request_digest": self.request_digest,
            "timeout_ms": self.timeout_ms,
            "idempotency_key": self.idempotency_key,
            "binding_fingerprint": _thaw_payload(self.binding_fingerprint),
            "context_fingerprint": _thaw_payload(self.context_fingerprint),
            "allow_lossy_adapters": self.allow_lossy_adapters,
        }

    @classmethod
    def from_dict(
        cls,
        value: Mapping[str, Any],
    ) -> "PreparedInvocationSnapshot":
        """Load one exact Host-private snapshot after durable JSON parsing."""

        expected = {
            "schema",
            "contract_id",
            "contract_version",
            "operation_id",
            "normalized_payload",
            "request_digest",
            "timeout_ms",
            "idempotency_key",
            "binding_fingerprint",
            "context_fingerprint",
            "allow_lossy_adapters",
        }
        if set(value) != expected or value.get("schema") != "tobkiri.prepared-invocation.v1":
            raise ValueError("prepared invocation snapshot shape is invalid")
        return cls(
            contract_id=value["contract_id"],
            contract_version=value["contract_version"],
            operation_id=value["operation_id"],
            normalized_payload=value["normalized_payload"],
            request_digest=value["request_digest"],
            timeout_ms=value["timeout_ms"],
            idempotency_key=value["idempotency_key"],
            binding_fingerprint=value["binding_fingerprint"],
            context_fingerprint=value["context_fingerprint"],
            allow_lossy_adapters=value["allow_lossy_adapters"],
        )


class RequestBroker:
    """The only public Pack operation dispatch path in the v4 host package."""

    def __init__(
        self,
        *,
        catalog: OperationCatalog,
        adapters: AdapterPlanner,
        adapter_executor: AdapterExecutor,
        backends: BackendRegistry,
        materialization: MaterializationCoordinator,
        admission: RequestAdmissionPort,
        authority: AuthorityPort,
        audit: AuditPort,
        reconciliation: ReconciliationStore,
        production: bool = True,
        max_workers: int = 16,
        acceptance_receipts: AcceptanceReceiptPort | None = None,
        native_wasm_binding_for: (
            Callable[[RequestContext, ResolvedOperationBinding], NativeWasmBinding | None]
            | None
        ) = None,
    ) -> None:
        self._catalog = catalog
        self._adapters = adapters
        self._adapter_executor = adapter_executor
        self._backends = backends
        self._materialization = materialization
        self._admission = admission
        self._authority = authority
        self._audit = audit
        self._reconciliation = reconciliation
        if acceptance_receipts is not None and type(acceptance_receipts) is not AcceptanceReceiptPort:
            raise TypeError("acceptance receipt port is invalid")
        self._acceptance_receipts = acceptance_receipts
        self._native_wasm_binding_for = native_wasm_binding_for
        # Host-owned test/conformance mode; never caller-controlled request data.
        self._production = production
        self._lifecycle_lock = threading.RLock()
        self._closed = False
        self._active_requests: dict[int, _ActiveRequest] = {}
        self._next_active_request_id = 0
        self._executor = ThreadPoolExecutor(
            max_workers=max_workers,
            thread_name_prefix="tobkiri-v4-request",
        )

    def take_acceptance_receipt(self, request_id: str, nonce: str) -> AcceptanceReceipt:
        """Consume Host-owned QA evidence when the non-publishable port is enabled."""

        if self._acceptance_receipts is None:
            raise PermissionError("PackVM acceptance receipt port is unavailable")
        return self._acceptance_receipts.take(
            request_id,
            nonce,
            timeout_seconds=30.0,
        )

    @property
    def acceptance_receipts_enabled(self) -> bool:
        """Return whether this capture owns the gated CI/E2E receipt ledger."""

        return self._acceptance_receipts is not None

    def invoke(
        self,
        frame: InvocationFrame,
        context: RequestContext,
        *,
        effect_scope: Mapping[str, Any],
        allow_lossy_adapters: bool = False,
        parent_deadline_monotonic: float | None = None,
        parent_cancellation: threading.Event | None = None,
        parent_cancellation_proof: NestedCancellationProof | None = None,
        independent_saved_cancellation: threading.Event | None = None,
        calendar_dispatch_branch: Any = None,
        before_dispatch: Callable[[], None] | None = None,
        execution_guard: Callable[[], None] | None = None,
        inline_parent_scope: Any = None,
    ) -> Mapping[str, Any]:
        """Resolve, admit, materialize, authorize, dispatch, and validate."""
        with self._lifecycle_lock:
            if self._closed:
                raise RuntimeError("request broker is closed")
        _validate_parent_cancellation(parent_cancellation, parent_cancellation_proof)
        if independent_saved_cancellation is not None and (
            type(independent_saved_cancellation) is not threading.Event
            or independent_saved_cancellation.is_set()
            or independent_saved_cancellation is parent_cancellation
            or parent_cancellation is None
            or parent_cancellation_proof is None
            or (frame.contract_id, frame.operation_id)
            != ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
        ):
            raise PermissionError("independent saved cancellation is unavailable")
        if calendar_dispatch_branch is not None:
            from .calendar_dispatch_branch import CalendarDispatchBranch
            if (type(calendar_dispatch_branch) is not CalendarDispatchBranch
                    or independent_saved_cancellation is not None
                    or parent_cancellation is not calendar_dispatch_branch.scope.envelope.cancellation_requested
                    or (frame.contract_id, frame.operation_id) != (
                        "tobkiri.action.job.adapter.v2", "rumi_turn_runtime_pack.chat-saved-job-adapter")):
                raise PermissionError("Calendar independent branch is unavailable")
            calendar_dispatch_branch.scope.assert_current()
            frame = replace(frame, idempotency_key=calendar_dispatch_branch.scope.envelope.payload.get("idempotency_key"))
        if execution_guard is not None:
            execution_guard()
        _validate_parent_deadline(parent_deadline_monotonic, time.monotonic)
        prepared = self._prepare_invocation(
            frame,
            context,
            allow_lossy_adapters=allow_lossy_adapters,
        )
        if parent_deadline_monotonic is not None:
            prepared = replace(
                prepared,
                deadline_monotonic=min(
                    prepared.deadline_monotonic, parent_deadline_monotonic
                ),
            )
        return self._execute_prepared(
            prepared,
            context,
            effect_scope=effect_scope,
            monotonic_clock=time.monotonic,
            before_dispatch=before_dispatch,
            cancellation_requested=(calendar_dispatch_branch.cancellation if calendar_dispatch_branch is not None else independent_saved_cancellation or parent_cancellation),
            independent_parent_cancellation=(parent_cancellation if independent_saved_cancellation is not None or calendar_dispatch_branch is not None else None),
            calendar_dispatch_branch=calendar_dispatch_branch,
            nested_cancellation_proof=parent_cancellation_proof,
            execution_guard=execution_guard,
            inline_parent_scope=inline_parent_scope,
        )

    def invoke_prepared(
        self,
        snapshot: PreparedInvocationSnapshot,
        context: RequestContext,
        effect_scope: Mapping[str, Any],
        *,
        execute_not_after_wall: float,
        wall_clock: Callable[[], float] = time.time,
        monotonic_clock: Callable[[], float] = time.monotonic,
        before_dispatch: Callable[[], None] | None = None,
        pending_effect_link: PendingEffectLeaseLink | None = None,
        cancellation_requested: threading.Event | None = None,
        nested_cancellation_proof: NestedCancellationProof | None = None,
        execution_guard: Callable[[], None] | None = None,
        parent_deadline_monotonic: float | None = None,
        inline_parent_scope: Any = None,
    ) -> Mapping[str, Any]:
        """Execute one durable Host snapshot without re-running adapters.

        The snapshot's encrypted future store is responsible for durability;
        this Broker validates it against the currently pinned catalog and the
        original Host context before entering the same effect pipeline used by
        an immediate invocation.  When ``pending_effect_link`` is supplied,
        each lease lifecycle commit also carries the pending-effect CAS the
        link produces, so the lease and the durable effect settle atomically.
        Cancellation bindings and the repeatable execution guard are private
        Host inputs, preserved through the ordinary backend-entry gate.
        """

        with self._lifecycle_lock:
            if self._closed:
                raise RuntimeError("request broker is closed")
        _validate_parent_cancellation(cancellation_requested, nested_cancellation_proof)
        _validate_parent_deadline(parent_deadline_monotonic, monotonic_clock)
        if not isinstance(snapshot, PreparedInvocationSnapshot):
            raise TypeError("prepared invocation snapshot is required")
        if pending_effect_link is not None and not isinstance(
            pending_effect_link, PendingEffectLeaseLink
        ):
            raise TypeError("pending effect lease link is invalid")
        prepared = self._prepared_from_snapshot(snapshot, context)
        deadline = _fresh_prepared_deadline(
            timeout_ms=prepared.timeout_ms,
            execute_not_after_wall=execute_not_after_wall,
            wall_clock=wall_clock,
            monotonic_clock=monotonic_clock,
        )
        if parent_deadline_monotonic is not None:
            deadline = min(deadline, parent_deadline_monotonic)
        return self._execute_prepared(
            replace(prepared, deadline_monotonic=deadline),
            context,
            effect_scope=effect_scope,
            monotonic_clock=monotonic_clock,
            before_dispatch=before_dispatch,
            pending_effect_link=pending_effect_link,
            cancellation_requested=cancellation_requested,
            nested_cancellation_proof=nested_cancellation_proof,
            execution_guard=execution_guard,
            inline_parent_scope=inline_parent_scope,
        )

    def _execute_prepared(
        self,
        prepared: PreparedInvocation,
        context: RequestContext,
        *,
        effect_scope: Mapping[str, Any],
        monotonic_clock: Callable[[], float],
        before_dispatch: Callable[[], None] | None,
        cancellation_requested: threading.Event | None = None,
        nested_cancellation_proof: NestedCancellationProof | None = None,
        pending_effect_link: PendingEffectLeaseLink | None = None,
        execution_guard: Callable[[], None] | None = None,
        independent_parent_cancellation: threading.Event | None = None,
        inline_parent_scope: Any = None,
        calendar_dispatch_branch: Any = None,
    ) -> Mapping[str, Any]:
        """Run the shared static-auth through dispatch pipeline once."""

        binding = prepared.binding
        native_wasm = prepared.native_wasm_binding
        payload = _thaw_payload(prepared.normalized_payload)
        request_digest = prepared.request_digest
        deadline = prepared.deadline_monotonic
        if execution_guard is not None:
            execution_guard()
        if native_wasm is not None and not native_wasm.matches(context, binding):
            raise AuthorizationError("native Wasm execution binding changed")
        try:
            self._authority.check_static_path(
                StaticAuthorityQuery(
                    context=context,
                    target_principal=binding.principal_ref,
                    request_digest=request_digest,
                    effect_scope=effect_scope,
                )
            )
        except Exception as exc:
            raise AuthorizationError("static authorization failed") from exc
        estimate = self._admission.estimate(context, binding, payload)
        backend = (
            native_wasm.backend
            if native_wasm is not None
            else self._backends.select(binding, production=self._production)
        )
        if isinstance(backend, RequestScopedBackend):
            floor = backend.memory_reservation_bytes
            if isinstance(floor, bool) or not isinstance(floor, int) or floor <= 0:
                raise AdmissionError("request worker memory reservation is invalid")
            # max() must not hide an invalid estimate behind a valid floor.
            overhead = estimate.backend_overhead_bytes
            if type(overhead) is not int or overhead < 0:
                raise AdmissionError("request worker backend estimate is invalid")
            estimate = replace(
                estimate,
                backend_overhead_bytes=max(overhead, floor),
                detached=False if native_wasm is not None else estimate.detached,
            )
        remaining = deadline - monotonic_clock()
        if remaining <= 0:
            raise RequestTimedOutError("deadline expired before queue admission")
        scope = QueueScope(
            profile_id=context.profile_id,
            caller_id=context.caller_principal.value,
            pack_id=binding.artifact.pack_id,
            binding_id=(
                f"{binding.artifact.digest}:{binding.function.function_id}:"
                f"{binding.operation.operation_id}"
            ),
        )
        if execution_guard is not None:
            execution_guard()
        ticket = self._admission.acquire(
            scope,
            estimate,
            min(30.0, remaining),
        )
        cancellation_signal = (
            cancellation_requested
            if cancellation_requested is not None
            else threading.Event()
        )
        active_request = _ActiveRequest(
            cancellation_signal,
            binding.operation.effect_class,
            (binding.operation.contract_id, binding.operation.operation_id),
        )
        with self._lifecycle_lock:
            if self._closed:
                self._admission.release(ticket)
                raise RuntimeError("request broker is closed")
            active_request_id = self._next_active_request_id
            self._next_active_request_id += 1
            self._active_requests[active_request_id] = active_request
        lease_issued = False
        background_requests: list[Future[object]] = []
        acceptance_request_id: str | None = None

        def release_resources(_completed: Future[object] | None = None) -> None:
            if isinstance(backend, RequestScopedBackend):
                materialization_released = False
                try:
                    backend.release_materialization(ticket.reservation.reservation_id)
                    materialization_released = True
                except Exception:
                    self._authority.fence_request(context.request_id)
                    raise
            else:
                # A resident domain outlives its request by design, so
                # "released" here means the materialization is still provably
                # accounted — tracked with a live session or fully released —
                # never vacuously true for an orphaned allocation. Backends
                # without accounting surface keep the request-scoped default.
                accounted = getattr(backend, "materialization_accounted", None)
                materialization_released = True
                if callable(accounted):
                    materialization_released = bool(
                        accounted(ticket.reservation.reservation_id)
                    )
                    if not materialization_released:
                        self._authority.fence_request(context.request_id)
                        raise BackendUnavailableError(
                            "resident backend materialization is unaccounted"
                        )
            self._admission.release(ticket)
            if acceptance_request_id is not None and self._acceptance_receipts is not None:
                self._acceptance_receipts.record_resources_released(
                    acceptance_request_id,
                    reservation=True,
                    materialization=materialization_released,
                )
            with self._lifecycle_lock:
                self._active_requests.pop(active_request_id, None)
            active_request.completed.set()
            if nested_cancellation_proof is not None and _completed is not None:
                nested_cancellation_proof.record_resource_drain(_completed)

        try:
            workload_key = WorkloadInstanceKey(
                profile_id=context.profile_id,
                activation_id=context.activation_id,
                target_principal=binding.principal_ref,
                execution_domain_profile=binding.route.execution_domain_profile,
                security_epoch=context.security_epoch,
            )
            evidence = self._materialization.materialize(
                workload_key,
                backend,
                binding,
                ticket.reservation.reservation_id,
            )
            self._validate_evidence(
                binding,
                backend,
                evidence,
                native_wasm=native_wasm,
                reservation_id=ticket.reservation.reservation_id,
            )
            if (
                self._acceptance_receipts is not None
                and self._acceptance_receipts.is_candidate(
                    binding.artifact.pack_id,
                    binding.artifact.digest,
                    binding.operation.operation_id,
                )
            ):
                nonce = payload.get("nonce")
                if not isinstance(nonce, str):
                    raise AuthorizationError("PackVM acceptance nonce is invalid")
                acceptance_request_id = context.request_id
                self._acceptance_receipts.begin(
                    request_id=context.request_id,
                    pack_id=binding.artifact.pack_id,
                    pack_digest=binding.artifact.digest,
                    operation_id=binding.operation.operation_id,
                    nonce=nonce,
                    evidence=evidence,
                    request_digest=request_digest,
                    original_deadline_ns=int(deadline * 1_000_000_000),
                )
            lease = self._authorize(
                context,
                binding.principal_ref,
                request_digest,
                effect_scope,
                evidence,
            )
            lease_issued = True
            reservation = self._reserve_audit(
                context,
                binding,
                request_digest,
            )
            envelope = RequestEnvelope(
                context=context,
                target_principal=binding.principal_ref,
                target_domain=evidence.domain_ref,
                contract_id=binding.operation.contract_id,
                contract_version=binding.operation.contract_version,
                operation_id=binding.operation.operation_id,
                payload=payload,
                request_digest=request_digest,
                deadline_monotonic=deadline,
                lease=lease,
                idempotency_key=prepared.idempotency_key,
                resource_reservation_id=evidence.resource_reservation_id,
                cancellation_requested=(
                    cancellation_signal
                ),
            )
            if calendar_dispatch_branch is not None:
                with calendar_dispatch_branch.parent_scope(
                    envelope, binding, nested_cancellation_proof,
                ) as calendar_proof:
                    return self._dispatch(
                        backend,
                        envelope,
                        binding,
                        reservation,
                        deadline,
                        monotonic_clock,
                        before_dispatch,
                        background_requests,
                        calendar_proof,
                        acceptance_request_id,
                        pending_effect_link,
                        execution_guard,
                        independent_parent_cancellation,
                        inline_parent_scope,
                        "calendar",
                    )
            return self._dispatch(
                backend,
                envelope,
                binding,
                reservation,
                deadline,
                monotonic_clock,
                before_dispatch,
                background_requests,
                nested_cancellation_proof,
                acceptance_request_id,
                pending_effect_link,
                execution_guard,
                independent_parent_cancellation,
                inline_parent_scope,
            )
        except Exception:
            if lease_issued:
                self._authority.fence_request(context.request_id)
            raise
        finally:
            if background_requests:
                # Cancellation acknowledgement is not proof the invocation
                # stopped. Keep admission and materialization charged until
                # the provider Future actually exits, even after returning
                # an error or reconciliation record to the caller.
                completed_request = background_requests[0]
                if completed_request.done():
                    # Future.add_done_callback only logs callback
                    # exceptions instead of raising them.  Drain a
                    # finished Future inline so release failures still
                    # reach the caller and keep the exact child binding.
                    release_resources(completed_request)
                else:
                    completed_request.add_done_callback(release_resources)
            else:
                release_resources()

    def prepare(
        self,
        frame: InvocationFrame,
        context: RequestContext,
        *,
        allow_lossy_adapters: bool = False,
    ) -> PreparedInvocation:
        """Resolve and normalize an invocation without exercising authority.

        This Host-only API captures any alternate physical pin and stops before
        admission, materialization, audit, or provider dispatch. No Pack
        receives the snapshot directly.
        """

        with self._lifecycle_lock:
            if self._closed:
                raise RuntimeError("request broker is closed")
        return self._prepare_invocation(
            frame,
            context,
            allow_lossy_adapters=allow_lossy_adapters,
        )

    def _prepare_invocation(
        self,
        frame: InvocationFrame,
        context: RequestContext,
        *,
        allow_lossy_adapters: bool,
    ) -> PreparedInvocation:
        """Build one immutable Host snapshot using the legacy digest formula."""

        binding = self._catalog.resolve(
            frame.contract_id,
            frame.operation_id,
            frame.version_range,
        )
        self._catalog.validate_input(binding, frame.payload)
        if binding.operation.idempotency in {"keyed", "replayable"} and not frame.idempotency_key:
            raise ResolutionError("operation requires an idempotency key")
        timeout_ms = frame.timeout_ms or binding.operation.timeout_default_ms
        timeout_ms = min(timeout_ms, binding.operation.timeout_hard_max_ms)
        deadline = time.monotonic() + timeout_ms / 1000
        adapter_plan = self._adapters.plan(
            binding.route.adapter_ids,
            allow_lossy=allow_lossy_adapters,
        )
        payload = self._adapters.execute(
            adapter_plan,
            frame.payload,
            self._adapter_executor,
        )
        request_digest = _request_digest(
            context=context,
            binding=binding,
            payload=payload,
            idempotency_key=frame.idempotency_key,
        )
        native_wasm = self._resolve_native_wasm(context, binding)
        return PreparedInvocation(
            binding=binding,
            normalized_payload=_freeze_payload(payload),
            request_digest=request_digest,
            timeout_ms=timeout_ms,
            deadline_monotonic=deadline,
            idempotency_key=frame.idempotency_key,
            binding_fingerprint=_binding_fingerprint(binding, adapter_plan, native_wasm),
            context_fingerprint=_context_fingerprint(context),
            allow_lossy_adapters=allow_lossy_adapters,
            native_wasm_binding=native_wasm,
        )

    def _resolve_native_wasm(
        self,
        context: RequestContext,
        binding: ResolvedOperationBinding,
    ) -> NativeWasmBinding | None:
        if self._native_wasm_binding_for is None:
            return None
        native_wasm = self._native_wasm_binding_for(context, binding)
        if native_wasm is not None and (
            type(native_wasm) is not NativeWasmBinding
            or not native_wasm.matches(context, binding)
        ):
            raise AuthorizationError(
                "native Wasm execution binding does not match request"
            )
        return native_wasm

    def validate_prepared_snapshot(
        self, snapshot: PreparedInvocationSnapshot, context: RequestContext
    ) -> PreparedInvocation:
        """Authenticate a retained snapshot without invoking or authorizing it."""
        if not isinstance(snapshot, PreparedInvocationSnapshot):
            raise TypeError("prepared invocation snapshot is required")
        with self._lifecycle_lock:
            if self._closed:
                raise RuntimeError("request broker is closed")
            return self._prepared_from_snapshot(snapshot, context)

    def _prepared_from_snapshot(
        self,
        snapshot: PreparedInvocationSnapshot,
        context: RequestContext,
    ) -> PreparedInvocation:
        """Revalidate an encrypted durable snapshot without adapter execution."""

        if _thaw_payload(snapshot.context_fingerprint) != _thaw_payload(
            _context_fingerprint(context)
        ):
            raise AuthorizationError("prepared invocation context changed")
        binding = self._catalog.resolve(
            snapshot.contract_id,
            snapshot.operation_id,
            f"=={snapshot.contract_version}",
        )
        if binding.operation.contract_version != snapshot.contract_version:
            raise ResolutionError("prepared invocation Contract version changed")
        if (
            binding.operation.idempotency in {"keyed", "replayable"}
            and not snapshot.idempotency_key
        ):
            raise AuthorizationError("prepared invocation idempotency key is missing")
        adapter_plan = self._adapters.plan(
            binding.route.adapter_ids,
            allow_lossy=snapshot.allow_lossy_adapters,
        )
        native_wasm = self._resolve_native_wasm(context, binding)
        if _thaw_payload(snapshot.binding_fingerprint) != _thaw_payload(
            _binding_fingerprint(binding, adapter_plan, native_wasm)
        ):
            raise AuthorizationError("prepared invocation binding changed")
        if snapshot.timeout_ms > binding.operation.timeout_hard_max_ms:
            raise AuthorizationError("prepared invocation timeout exceeds binding")
        payload = _thaw_payload(snapshot.normalized_payload)
        self._catalog.validate_input(binding, payload)
        request_digest = _request_digest(
            context=context,
            binding=binding,
            payload=payload,
            idempotency_key=snapshot.idempotency_key,
        )
        if request_digest != snapshot.request_digest:
            raise AuthorizationError("prepared invocation request digest changed")
        return PreparedInvocation(
            binding=binding,
            normalized_payload=snapshot.normalized_payload,
            request_digest=snapshot.request_digest,
            timeout_ms=snapshot.timeout_ms,
            deadline_monotonic=0.0,
            idempotency_key=snapshot.idempotency_key,
            binding_fingerprint=snapshot.binding_fingerprint,
            context_fingerprint=snapshot.context_fingerprint,
            allow_lossy_adapters=snapshot.allow_lossy_adapters,
            native_wasm_binding=native_wasm,
        )

    def _authorize(
        self,
        context: RequestContext,
        target: OpaqueAuthorityRef,
        request_digest: str,
        effect_scope: Mapping[str, Any],
        evidence: RuntimeEvidence,
    ) -> OpaqueInvocationLease:
        try:
            return self._authority.authorize_and_issue_lease(
                FinalAuthorizationQuery(
                    context=context,
                    target_principal=target,
                    request_digest=request_digest,
                    effect_scope=effect_scope,
                    evidence=evidence,
                )
            )
        except Exception as exc:
            raise AuthorizationError("final authorization failed") from exc

    def _reserve_audit(
        self,
        context: RequestContext,
        binding: ResolvedOperationBinding,
        request_digest: str,
    ) -> OpaqueAuditReservation:
        try:
            return self._audit.reserve_effect(context, binding, request_digest)
        except Exception as exc:
            raise AuditUnavailableError("authoritative audit reservation failed") from exc

    def _dispatch(
        self,
        backend: ExecutionBackend,
        envelope: RequestEnvelope,
        binding: ResolvedOperationBinding,
        audit_reservation: OpaqueAuditReservation | None,
        deadline: float,
        monotonic_clock: Callable[[], float],
        before_dispatch: Callable[[], None] | None,
        background_requests: list[Future[object]],
        nested_cancellation_proof: NestedCancellationProof | None,
        acceptance_request_id: str | None,
        pending_effect_link: PendingEffectLeaseLink | None = None,
        execution_guard: Callable[[], None] | None = None,
        independent_parent_cancellation: threading.Event | None = None,
        inline_parent_scope: Any = None,
        independent_branch_kind: str = "saved",
    ) -> Mapping[str, Any]:
        future: Future[object] | None = None
        proof = nested_cancellation_proof
        child_id: int | None = None
        provider_entry_claimed = threading.Event()
        independent_entry_bound = threading.Event()
        registered_child_bound = threading.Event()

        def publication_may_have_occurred() -> bool:
            check = getattr(backend, "publication_may_have_occurred", None)
            return provider_entry_claimed.is_set() and callable(check) and check(envelope)

        def report_ambiguity(receipt: str | None = None) -> None:
            audit_error: Exception | None = None
            try:
                self._record_audit_failure(
                    audit_reservation,
                    ambiguous=True,
                    pending_effect_link=pending_effect_link,
                )
            except Exception as error:
                if not publication_may_have_occurred():
                    raise
                # A final permit makes a failed audit settlement insufficient
                # evidence that the native write never happened.
                audit_error = error
            try:
                raise_ambiguous(
                    self._reconciliation,
                    request_id=envelope.context.request_id,
                    target_ref=envelope.target_principal.value,
                    idempotency_key=envelope.idempotency_key,
                    reconcile_operation=binding.operation.reconcile_operation,
                    receipt=receipt,
                )
            except AmbiguousEffectError as error:
                if audit_error is not None:
                    raise error from audit_error
                raise

        def inherit_parent_cancellation() -> None:
            # Parent timeout/shutdown may set its Event without registry.request.
            # Publish that cancellation on this authenticated independent branch
            # before provider entry, every wait poll, and accepting its result.
            if (
                independent_parent_cancellation is not None
                and independent_parent_cancellation.is_set()
            ):
                envelope.cancellation_requested.set()

        try:
            if execution_guard is not None:
                execution_guard()
            recheck_kwargs: dict[str, Any] = {}
            if pending_effect_link is not None:
                # Fused commit: the pending-effect CAS and the lease's
                # DISPATCHED marker land in one transaction or not at all.
                recheck_kwargs["pending_effect_update"] = (
                    pending_effect_link.dispatch_update()
                )
            self._authority.recheck_effect_boundary(
                envelope.context,
                envelope.target_principal,
                envelope.lease,
                **recheck_kwargs,
            )
            # The final authority recheck may consume the remaining request
            # budget.  Prove the request is still live before the durable
            # dispatch markers so an expired or cancelled request terminates
            # unexecuted instead of running a provider side effect past its
            # deadline and reporting false ambiguity.
            inherit_parent_cancellation()
            if envelope.cancellation_requested.is_set():
                raise RequestCancellationRequestedError("request cancellation was requested")
            if monotonic_clock() >= deadline:
                raise TimeoutError("request deadline expired before provider dispatch")
            if audit_reservation is not None:
                self._audit.mark_dispatched(audit_reservation)
            if before_dispatch is not None:
                before_dispatch()
            # The dispatch markers themselves may consume the remaining
            # budget; never submit a work item whose deadline already passed.
            inherit_parent_cancellation()
            if envelope.cancellation_requested.is_set():
                raise RequestCancellationRequestedError("request cancellation was requested")
            if monotonic_clock() >= deadline:
                raise TimeoutError("request deadline expired before provider dispatch")
            if proof is not None:
                try:
                    child_id = (
                        (proof.reserve_independent_calendar_child(envelope)
                         if independent_branch_kind == "calendar"
                         else proof.reserve_independent_saved_child(envelope))
                        if independent_parent_cancellation is not None
                        else proof.reserve_child(envelope)
                    )
                except PermissionError as exc:
                    raise RequestCancellationRequestedError(
                        "nested cancellation scope is unavailable"
                    ) from exc
                inherit_parent_cancellation()
                if envelope.cancellation_requested.is_set():
                    proof.abandon_child(child_id)
                    child_id = None
                    raise RequestCancellationRequestedError(
                        "request cancellation was requested"
                    )
            operation_context = contextvars.copy_context()
            try:
                from .platform_backends import (
                    LinuxFirecrackerBackend,
                    LinuxQemuBackend,
                    MacOSVZBackend,
                    ProductionIsolationBackend,
                    WindowsWHPXBackend,
                )

                platform_backend_types = (
                    ProductionIsolationBackend,
                    MacOSVZBackend,
                    WindowsWHPXBackend,
                    LinuxFirecrackerBackend,
                    LinuxQemuBackend,
                )
                provider_call: Callable[..., object]
                provider_arguments: tuple[object, ...]
                if type(backend) in platform_backend_types:
                    platform_backend = cast(ProductionIsolationBackend, backend)
                    provider_call = (
                        platform_backend.invoke_with_nested_cancellation_proof
                    )
                    provider_arguments = (envelope, proof)
                else:
                    provider_call = backend.invoke
                    provider_arguments = (envelope,)

                def invoke_with_entry_gate() -> object:
                    """Recheck cancellation and the deadline at provider entry.

                    A queued or delayed worker must not turn budget overrun in
                    earlier gates into a real external side effect.  The
                    dispatching thread publishes
                    ``envelope.cancellation_requested`` before reading
                    ``provider_entry_claimed``, while this worker claims before
                    its second check, so a worker which starts or stalls past
                    the deadline can never slip a provider call past an
                    already-published unexecuted termination.
                    """

                    inherit_parent_cancellation()

                    if envelope.cancellation_requested.is_set():
                        raise RequestCancellationRequestedError(
                            "request cancellation was requested"
                        )
                    if monotonic_clock() >= deadline:
                        raise TimeoutError(
                            "request deadline expired before provider entry"
                        )
                    if execution_guard is not None:
                        execution_guard()
                    provider_entry_claimed.set()
                    if proof is not None and child_id is not None:
                        # Every registered child publishes its actual Future
                        # before entry; an inherited Calendar dispatch may
                        # consume this proof immediately inside the provider.
                        while not independent_entry_bound.is_set():
                            inherit_parent_cancellation()
                            if envelope.cancellation_requested.is_set():
                                raise RequestCancellationRequestedError(
                                    "request cancellation was requested"
                                )
                            remaining_entry = deadline - monotonic_clock()
                            if remaining_entry <= 0:
                                raise TimeoutError("saved branch expired before Future binding")
                            independent_entry_bound.wait(min(remaining_entry, 0.05))
                        if not registered_child_bound.is_set():
                            raise RequestCancellationRequestedError(
                                "registered child Future binding is unavailable"
                            )
                    inherit_parent_cancellation()
                    if envelope.cancellation_requested.is_set():
                        raise RequestCancellationRequestedError(
                            "request cancellation was requested"
                        )
                    if monotonic_clock() >= deadline:
                        raise TimeoutError(
                            "request deadline expired before provider entry"
                        )
                    if execution_guard is not None:
                        execution_guard()
                    inherit_parent_cancellation()
                    if envelope.cancellation_requested.is_set():
                        raise RequestCancellationRequestedError(
                            "request cancellation was requested"
                        )
                    if monotonic_clock() >= deadline:
                        raise TimeoutError(
                            "request deadline expired before provider entry"
                        )
                    if independent_parent_cancellation is not None:
                        if proof is None:
                            raise RequestCancellationRequestedError(
                                "independent saved execution proof is unavailable"
                            )
                        branch_scope = (proof.independent_calendar_execution_scope(envelope)
                            if independent_branch_kind == "calendar"
                            else proof.independent_saved_execution_scope(envelope))
                        with branch_scope:
                            inherit_parent_cancellation()
                            if envelope.cancellation_requested.is_set():
                                raise RequestCancellationRequestedError(
                                    "request cancellation was requested"
                                )
                            return provider_call(*provider_arguments)
                    return provider_call(*provider_arguments)

                from .finite_chat_dispatch import select_inline_chat_dispatch
                from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4
                inline = (
                    type(backend) is ExactHostProviderBackendV4
                    and select_inline_chat_dispatch(envelope, proof, inline_parent_scope)
                )
                if inline:
                    # Use an actual Future and the same registered proof tree.
                    # Bind it before provider entry so concurrent Stop can see
                    # and signal this child even before its inline call begins.
                    future = Future()
                    future.set_running_or_notify_cancel()
                    if proof is not None and child_id is not None:
                        try:
                            proof.bind_child(child_id, future)
                            registered_child_bound.set()
                        except BaseException as error:
                            # This real inline Future has already entered
                            # RUNNING. Publish terminal failure even when
                            # registration fails before provider entry.
                            future.set_exception(error)
                            raise
                        finally:
                            independent_entry_bound.set()
                    try:
                        future.set_result(operation_context.run(invoke_with_entry_gate))
                    except BaseException as error:
                        future.set_exception(error)
                else:
                    future = self._executor.submit(
                        operation_context.run,
                        invoke_with_entry_gate,
                    )
            except Exception:
                if proof is not None and child_id is not None:
                    proof.abandon_child(child_id)
                    child_id = None
                raise
            if proof is not None and child_id is not None and not inline:
                try:
                    proof.bind_child(child_id, future)
                    registered_child_bound.set()
                finally:
                    independent_entry_bound.set()
            receipt_port = self._acceptance_receipts
            if acceptance_request_id is not None and receipt_port is not None:
                receipt_request_id = acceptance_request_id
                future.add_done_callback(
                    lambda _future: receipt_port.record_invocation_reaped(
                        receipt_request_id
                    )
                )
            while True:
                inherit_parent_cancellation()
                if envelope.cancellation_requested.is_set():
                    raise RequestCancellationRequestedError("request cancellation was requested")
                remaining = max(0.0, deadline - monotonic_clock())
                try:
                    raw = future.result(timeout=min(remaining, 0.05))
                    break
                except TimeoutError:
                    if future.done() or monotonic_clock() >= deadline:
                        raise
                except Exception as exc:
                    # A provider can observe the shared Stop signal and fail
                    # while Future.result is waiting. It still needs the same
                    # authenticated cancellation and exact resource drain as
                    # a child whose result poll has not finished yet.
                    inherit_parent_cancellation()
                    if envelope.cancellation_requested.is_set():
                        raise RequestCancellationRequestedError(
                            "request cancellation was requested"
                        ) from exc
                    raise
            inherit_parent_cancellation()
            if envelope.cancellation_requested.is_set():
                raise RequestCancellationRequestedError("request cancellation was requested")
            # Future.result(timeout=0) still returns an already-completed
            # result. Host scheduling delay must not turn a late result into
            # successful execution beyond the original request deadline.
            if monotonic_clock() >= deadline:
                raise TimeoutError("provider result arrived after request deadline")
            if not isinstance(raw, ProviderOutcome):
                raise TypeError("provider did not return ProviderOutcome")
            if raw.disposition in {
                EffectDisposition.ACCEPTED,
                EffectDisposition.UNKNOWN,
            }:
                report_ambiguity(raw.receipt)
            payload = dict(raw.payload or {})
            self._catalog.validate_output(binding, payload)
            if audit_reservation is not None:
                outcome_digest = _digest(payload)
                commit_kwargs: dict[str, Any] = {}
                if pending_effect_link is not None:
                    # Fused commit: lease COMMITTED, Grant use, audit, and
                    # the pending-effect terminal CAS settle atomically.
                    commit_kwargs["pending_effect_update"] = (
                        pending_effect_link.commit_update(outcome_digest)
                    )
                self._audit.commit_effect(
                    audit_reservation,
                    outcome_digest,
                    **commit_kwargs,
                )
            if acceptance_request_id is not None and self._acceptance_receipts is not None:
                self._acceptance_receipts.record_completed(acceptance_request_id)
            return payload
        except (TimeoutError, RequestCancellationRequestedError) as exc:
            cancellation_error: Exception | None = None
            envelope.cancellation_requested.set()
            try:
                # Cancel the Host work item first.  A True result proves that
                # backend.invoke never started, so no backend can own this
                # request yet.  Once execution has started, authenticated
                # backend cancellation remains mandatory.
                queued_work_cancelled = future is not None and future.cancel()
                if future is not None:
                    if queued_work_cancelled:
                        if proof is not None and child_id is not None:
                            proof.record_queued_cancellation(child_id, future)
                    else:
                        backend.cancel(envelope.context.request_id)
                        if (
                            acceptance_request_id is not None
                            and self._acceptance_receipts is not None
                        ):
                            self._acceptance_receipts.record_authenticated_cancel(
                                acceptance_request_id,
                                deadline=not isinstance(
                                    exc, RequestCancellationRequestedError
                                ),
                            )
                        if proof is not None and child_id is not None:
                            proof.record_backend_cancellation(child_id, future)
            except Exception as cancel_exc:
                cancellation_error = cancel_exc
            # ``provider_entry_claimed`` is set inside the executor gate
            # between its two deadline/cancellation checks, immediately
            # before provider entry.  ``cancellation_requested`` is published
            # above before the flag is read, and the gate re-checks it after
            # claiming, so an unset flag proves ``backend.invoke`` was never
            # and will never be entered: queued-cancelled and gate-rejected
            # requests terminate unexecuted instead of reporting a false
            # ambiguity.
            may_leave_effect = getattr(backend, "cancellation_may_leave_effect", None)
            ambiguous = (
                future is not None
                and provider_entry_claimed.is_set()
                and (
                    binding.operation.effect_class is EffectClass.EXTERNAL_EFFECT
                    or (
                        may_leave_effect(envelope)
                        if callable(may_leave_effect)
                        else (envelope.contract_id, envelope.operation_id)
                        in getattr(
                            backend, "cancellation_may_leave_effect_operations", ()
                        )
                    )
                )
            )
            if ambiguous:
                report_ambiguity()
            self._record_audit_failure(
                audit_reservation,
                ambiguous=False,
                pending_effect_link=pending_effect_link,
            )
            if cancellation_error is not None:
                raise ProviderExecutionError(
                    "local execution stopped waiting and authenticated cancellation failed"
                ) from cancellation_error
            if isinstance(exc, RequestCancellationRequestedError):
                raise RequestCancellationRequestedError("request cancellation was requested") from exc
            raise RequestTimedOutError("local execution exceeded deadline") from exc
        except AmbiguousEffectError:
            raise
        except Exception as exc:
            if publication_may_have_occurred():
                confirm = getattr(backend, "confirmed_publication_rejection", None)
                if not callable(confirm) or not confirm(envelope, exc):
                    report_ambiguity()
            if acceptance_request_id is not None and self._acceptance_receipts is not None:
                if isinstance(exc, PackVMAcceptanceError):
                    if exc.termination == "abnormal_exit":
                        assert exc.exit_code is not None
                        self._acceptance_receipts.record_abnormal_exit(
                            acceptance_request_id,
                            exc.exit_code,
                        )
                    else:
                        self._acceptance_receipts.record_limit_rejected(
                            acceptance_request_id,
                            exc.termination,
                        )
                else:
                    exit_status = getattr(backend, "acceptance_exit_code", None)
                    if callable(exit_status):
                        self._acceptance_receipts.record_abnormal_exit(
                            acceptance_request_id,
                            exit_status(envelope.context.request_id),
                        )
            self._record_audit_failure(
                audit_reservation,
                ambiguous=False,
                pending_effect_link=pending_effect_link,
            )
            raise ProviderExecutionError("provider execution failed") from exc
        finally:
            # A completed Future retains the provider exception and traceback until
            # its last reference is released.  A timed-out Future may still be
            # queued even after authenticated backend cancellation.  Always drop
            # the broker-side work item promptly; ``cancel`` is harmless once the
            # invocation has completed or started running.
            if future is not None:
                future.cancel()
                # Resource release must be tied to this exact submitted child,
                # including already-completed and queued-cancelled Futures.
                # A completed Future drains inline at the invoke boundary.
                background_requests.append(future)

    def _record_audit_failure(
        self,
        reservation: OpaqueAuditReservation | None,
        *,
        ambiguous: bool,
        pending_effect_link: PendingEffectLeaseLink | None = None,
    ) -> None:
        if reservation is not None:
            failure_kwargs: dict[str, Any] = {}
            if pending_effect_link is not None:
                # Post-dispatch failures settle the pending effect
                # conservatively ambiguous inside the same transaction.
                failure_kwargs["pending_effect_update"] = (
                    pending_effect_link.failure_update(ambiguous=ambiguous)
                )
            self._audit.fail_effect(
                reservation,
                "ambiguous_effect" if ambiguous else "provider_failed",
                ambiguous,
                **failure_kwargs,
            )

    @staticmethod
    def _validate_evidence(
        binding: ResolvedOperationBinding,
        backend: ExecutionBackend,
        evidence: RuntimeEvidence,
        *,
        native_wasm: NativeWasmBinding | None = None,
        reservation_id: str | None = None,
    ) -> None:
        if native_wasm is None:
            mismatch = (
                evidence.executable_digest != binding.function.implementation_digest
                or evidence.backend_digest != backend.status.backend_digest
                or not evidence.authenticated_channel
                or not evidence.nonce_fresh
            )
        else:
            mismatch = (
                not native_wasm.matches_evidence(evidence)
                or evidence.resource_reservation_id != reservation_id
            )
        if backend.status.requires_platform_attestation:
            mismatch = mismatch or (
                evidence.platform != backend.status.platform
                or evidence.isolation_profile != binding.route.execution_domain_profile
                or evidence.attestation_digest is None
                or evidence.domain_lease_id is None
                or evidence.resource_reservation_id is None
            )
        if mismatch:
            backend.terminate(evidence.domain_ref.value)
            raise AuthorizationError("runtime evidence mismatch")

    def close(self) -> None:
        """Fence new work, cancel admitted work, and bound provider drain."""

        with self._lifecycle_lock:
            if not self._closed:
                self._closed = True
            active_requests = tuple(self._active_requests.values())
        for active_request in active_requests:
            active_request.cancellation_requested.set()
        deadline = time.monotonic() + 1.0
        for active_request in active_requests:
            active_request.completed.wait(max(0.0, deadline - time.monotonic()))
        self._executor.shutdown(wait=False, cancel_futures=True)

    def has_undrained_requests(self) -> bool:
        """Retain captured Authority while an entered Provider still owns it."""

        with self._lifecycle_lock:
            return bool(self._active_requests)

    def cancel_pending_requests(self, *, reads_only: bool = False) -> None:
        """Signal admitted requests, or only reads before an HTTP drain."""

        with self._lifecycle_lock:
            active_requests = tuple(self._active_requests.values())
        for active_request in active_requests:
            if not reads_only or (
                active_request.effect_class in {EffectClass.PURE, EffectClass.READ}
                or active_request.operation_key in _HOST_CONTROL_READS
            ):
                active_request.cancellation_requested.set()

    def __enter__(self) -> "RequestBroker":
        """Return this open Broker for explicit scoped ownership."""

        with self._lifecycle_lock:
            if self._closed:
                raise RuntimeError("request broker is closed")
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: object | None,
    ) -> None:
        """Close the Broker when its ownership scope exits."""

        del exc_type, exc_value, traceback
        self.close()


def _request_digest(
    *,
    context: RequestContext,
    binding: ResolvedOperationBinding,
    payload: Mapping[str, Any],
    idempotency_key: str | None,
) -> str:
    """Return the exact legacy request-digest binding for one normalized call."""

    return _digest(
        {
            "request_id": context.request_id,
            "profile_revision": context.profile_revision,
            "activation_digest": context.activation_digest,
            "plan_digest": context.plan_digest,
            "target": binding.principal_ref.value,
            "contract_id": binding.operation.contract_id,
            "contract_version": binding.operation.contract_version,
            "operation_id": binding.operation.operation_id,
            "payload": payload,
            "idempotency_key": idempotency_key,
        }
    )


def _binding_fingerprint(
    binding: ResolvedOperationBinding,
    adapter_plan: Sequence[Any],
    native_wasm: NativeWasmBinding | None = None,
) -> Mapping[str, Any]:
    """Capture every catalog identity a durable effect must revalidate."""

    route = binding.route
    return _snapshot_mapping(
        {
            "target_principal": binding.principal_ref.value,
            "artifact": {
                "pack_id": binding.artifact.pack_id,
                "version": binding.artifact.version,
                "digest": binding.artifact.digest,
                "publisher_lineage": binding.artifact.publisher_lineage,
                "catalog_digest": binding.artifact.catalog_digest,
            },
            "function": {
                "function_id": binding.function.function_id,
                "implementation_digest": binding.function.implementation_digest,
                "variant_id": binding.function.variant_id,
            },
            "operation": {
                "contract_id": binding.operation.contract_id,
                "contract_version": binding.operation.contract_version,
                "operation_id": binding.operation.operation_id,
                "revision_digest": binding.operation.revision_digest,
                "input_schema_digest": _digest(binding.operation.input_schema),
                "output_schema_digest": _digest(binding.operation.output_schema),
                "error_schema_digest": _digest(binding.operation.error_schema or {}),
                "progress_schema_digest": _digest(binding.operation.progress_schema or {}),
                "effect_class": binding.operation.effect_class.value,
                "timeout_default_ms": binding.operation.timeout_default_ms,
                "timeout_hard_max_ms": binding.operation.timeout_hard_max_ms,
                "idempotency": binding.operation.idempotency,
                "reconcile_operation": binding.operation.reconcile_operation,
            },
            "variant": {
                "variant_id": binding.variant.variant_id,
                "digest": binding.variant.digest,
                "execution_kind": binding.variant.execution_kind.value,
                "os": binding.variant.os,
                "architecture": binding.variant.architecture,
                "runtime_abi": binding.variant.runtime_abi,
                "backend": binding.variant.backend,
                "domain_kind": binding.variant.domain_kind,
            },
            "route": {
                "contract_id": route.contract_id,
                "operation_id": route.operation_id,
                "artifact_digest": route.artifact_digest,
                "function_id": route.function_id,
                "variant_id": route.variant_id,
                "execution_domain_profile": route.execution_domain_profile,
                "materialization_mode": route.materialization_mode,
                "target_principal": route.target_principal_ref.value,
                "adapter_ids": list(route.adapter_ids),
                "catalog_digest": route.catalog_digest,
                "platform": route.platform,
                "architecture": route.architecture,
                "runtime_abi": route.runtime_abi,
                "backend": route.backend,
                "execution_kind": route.execution_kind,
                "domain_kind": route.domain_kind,
            },
            "adapters": [
                {
                    "adapter_id": adapter.adapter_id,
                    "artifact_digest": adapter.artifact_digest,
                    "source_schema_digest": adapter.source_schema_digest,
                    "target_schema_digest": adapter.target_schema_digest,
                }
                for adapter in adapter_plan
            ],
            **(
                {
                    "native_wasm": {
                        "caller_principal": native_wasm.caller_principal.value,
                        "domain_id": native_wasm.domain_id,
                        "backend_digest": native_wasm.backend_digest,
                        "executable_digest": native_wasm.executable_digest,
                    },
                }
                if native_wasm is not None
                else {}
            ),
        },
        "binding fingerprint",
    )


def _context_fingerprint(context: RequestContext) -> Mapping[str, Any]:
    """Capture the full Host context needed to resume an exact effect safely."""

    return _snapshot_mapping(
        {
            "request_id": context.request_id,
            "trace_id": context.trace_id,
            "caller_principal": context.caller_principal.value,
            "profile_id": context.profile_id,
            "activation_id": context.activation_id,
            "activation_digest": context.activation_digest,
            "plan_digest": context.plan_digest,
            "profile_revision": context.profile_revision,
            "security_epoch": context.security_epoch,
            "caller_session_id": context.caller_session_id,
            "caller_domain_id": context.caller_domain_id,
            "caller_boot_epoch": context.caller_boot_epoch,
            "target_domain_id": context.target_domain_id,
            "target_boot_epoch": context.target_boot_epoch,
            "target_backend_digest": context.target_backend_digest,
            "profile_authority_digest": context.profile_authority_digest,
            "fencing_token": context.fencing_token,
            "handle_namespace": context.handle_namespace,
            "delegation_chain": [item.value for item in context.delegation_chain],
        },
        "context fingerprint",
    )


def _validate_parent_deadline(
    deadline: float | None, monotonic_clock: Callable[[], float]
) -> None:
    """Reject malformed or expired absolute Host parent deadlines."""

    if deadline is None:
        return
    if type(deadline) not in (int, float) or not math.isfinite(deadline):
        raise ValueError("parent request deadline is invalid")
    if deadline <= monotonic_clock():
        raise RequestTimedOutError("parent request deadline expired")


def _validate_parent_cancellation(
    cancellation_requested: threading.Event | None,
    nested_cancellation_proof: NestedCancellationProof | None,
) -> None:
    """Validate Host cancellation bindings before request preparation."""

    if cancellation_requested is not None:
        if type(cancellation_requested) is not threading.Event:
            raise ValueError("parent cancellation signal is invalid")
        if cancellation_requested.is_set():
            raise RequestCancellationRequestedError("parent cancellation was requested")
    elif nested_cancellation_proof is not None:
        raise ValueError("parent cancellation proof requires a cancellation signal")
    if nested_cancellation_proof is not None:
        from .operation_cancellation import _NestedCancellationProof

        if type(nested_cancellation_proof) is not _NestedCancellationProof:
            raise ValueError("parent cancellation proof is invalid")
        try:
            nested_cancellation_proof.validate_parent(
                cast(threading.Event, cancellation_requested)
            )
        except PermissionError as exc:
            raise ValueError("parent cancellation proof is invalid") from exc


def _fresh_prepared_deadline(
    *,
    timeout_ms: int,
    execute_not_after_wall: float,
    wall_clock: Callable[[], float],
    monotonic_clock: Callable[[], float],
) -> float:
    """Translate durable wall expiry into a fresh bounded monotonic deadline."""

    if (
        isinstance(execute_not_after_wall, bool)
        or not isinstance(execute_not_after_wall, (int, float))
        or not math.isfinite(float(execute_not_after_wall))
    ):
        raise ValueError("prepared invocation wall expiry is invalid")
    wall_now = float(wall_clock())
    monotonic_now = float(monotonic_clock())
    if not math.isfinite(wall_now) or not math.isfinite(monotonic_now):
        raise ValueError("Host clock is invalid")
    remaining_wall = float(execute_not_after_wall) - wall_now
    if remaining_wall <= 0:
        raise RequestTimedOutError("prepared invocation expired before execution")
    return monotonic_now + min(timeout_ms / 1000, remaining_wall)


def _snapshot_data_mapping(value: Any) -> Mapping[str, Any]:
    """Snapshot bounded finite data without interpreting user-shaped markers.

    The existing encrypted journal retains ordinary JSON floats. Its AEAD
    authenticates the whole record before from_dict; the v1 snapshot shape and
    Broker request digest remain unchanged. Authority fingerprints below keep
    their strict canonical JSON policy.
    """
    if not isinstance(value, Mapping):
        raise ValueError("snapshot payload must be an object")
    return _freeze_payload(clone_payload(
        _thaw_payload(value), limits=Limits(max_bytes=10 * 1024 * 1024),
    ))


def _snapshot_mapping(value: Any, label: str) -> Mapping[str, Any]:
    """Deep-copy and strict-JSON-validate one bounded durable object."""

    if not isinstance(value, Mapping):
        raise ValueError(f"{label} must be an object")
    try:
        encoded = json.dumps(
            _thaw_payload(value),
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
            allow_nan=False,
        ).encode("utf-8", errors="strict")
        parsed = strict_loads(encoded, max_bytes=10 * 1024 * 1024)
    except Exception as exc:
        raise ValueError(f"{label} must be bounded canonical JSON") from exc
    if not isinstance(parsed, Mapping):  # pragma: no cover - parsed object guard
        raise ValueError(f"{label} must be an object")
    return _freeze_payload(parsed)


def _snapshot_text(value: Any, label: str) -> str:
    """Validate one bounded text field in a Host-private snapshot."""

    if (
        not isinstance(value, str)
        or not value
        or "\x00" in value
        or len(value.encode("utf-8")) > 4_096
    ):
        raise ValueError(f"{label} is invalid")
    return value


def _snapshot_digest(value: Any, label: str) -> str:
    """Validate the exact SHA-256 digest syntax used by request snapshots."""

    text = _snapshot_text(value, label)
    if (
        len(text) != 71
        or not text.startswith("sha256:")
        or any(character not in "0123456789abcdef" for character in text[7:])
    ):
        raise ValueError(f"{label} is invalid")
    return text


def _freeze_payload(payload: Mapping[str, Any]) -> Mapping[str, Any]:
    """Freeze a JSON-shaped adapter result before retaining it past prepare."""

    frozen = _freeze_value(payload)
    if not isinstance(frozen, Mapping):  # pragma: no cover - protocol guard
        raise TypeError("adapter result must be a mapping")
    return frozen


def _freeze_value(value: Any) -> Any:
    """Recursively remove mutable container references from a JSON value."""

    if isinstance(value, Mapping):
        return MappingProxyType({key: _freeze_value(item) for key, item in value.items()})
    if isinstance(value, (list, tuple)):
        return tuple(_freeze_value(item) for item in value)
    return value


def _thaw_payload(payload: Mapping[str, Any]) -> dict[str, Any]:
    """Create the private mutable JSON copy supplied to an effect provider."""

    value = _thaw_value(payload)
    if not isinstance(value, dict):  # pragma: no cover - protocol guard
        raise TypeError("prepared payload must be a mapping")
    return value


def _thaw_value(value: Any) -> Any:
    """Copy a frozen JSON container without sharing caller-owned references."""

    if isinstance(value, Mapping):
        return {key: _thaw_value(item) for key, item in value.items()}
    if isinstance(value, tuple):
        return [_thaw_value(item) for item in value]
    return value


def _digest(value: object) -> str:
    encoded = json.dumps(
        value,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
        allow_nan=False,
    ).encode("utf-8")
    return f"sha256:{hashlib.sha256(encoded).hexdigest()}"

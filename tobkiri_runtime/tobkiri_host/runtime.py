"""Production Pack v4 runtime assembled from one active immutable snapshot."""

from __future__ import annotations

from functools import wraps
import inspect
import logging
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Callable, Mapping, Protocol, Sequence

from core_runtime.authority.v4 import AuthorityStore

from .artifact_compiler import CompiledPack, compile_pack_root, routes_for_plan
from .acceptance_receipts import AcceptanceReceipt, AcceptanceReceiptPort
from .backends import BackendRegistry, ExecutionBackend, NativeWasmBinding
from .broker import NestedCancellationProof, RequestAdmissionPort, RequestBroker
from .authority_v4 import AuthorityV4Adapter
from .composition import AuthorityCeilings, HostV4Composition
from .contracts import AdapterExecutor, AdapterPlanner, ResolvedOperationBinding
from .effects import ReconciliationStore
from .materialization import MaterializationCoordinator
from .models import ExecutionKind, InvocationFrame, PackArtifact, RequestContext

logger = logging.getLogger(__name__)

if TYPE_CHECKING:
    from core_runtime.captured_pack_ui_assets_v4 import CapturedPackUIAssets


def _scoped_profile_capture(
    operation: Callable[..., Mapping[str, Any]],
) -> Callable[..., Mapping[str, Any]]:
    """Share only one request's Profile snapshot across nested Broker workers."""
    @wraps(operation)
    def scoped(*args: Any, **kwargs: Any) -> Mapping[str, Any]:
        from core_runtime.bootstrap.profile_capture import profile_capture_scope

        with profile_capture_scope():
            return operation(*args, **kwargs)

    return scoped


def _selected_frontend_pack_closure(lock: Mapping[str, Any]) -> tuple[Mapping[str, Any], ...]:
    """Keep Normal Pack candidates, excluding the bundle-only Application."""
    application = lock.get("application")
    application_id = str(application.get("pack_id") or "") if isinstance(application, Mapping) else ""
    return tuple(
        dict(item)
        for item in lock["effective_set"]
        if item["role"] == "pack" and item["identity"] != application_id
    )


@dataclass(frozen=True)
class ProductionRuntimeV4:
    """One activation-scoped runtime; it has no mutable provider discovery."""

    composition: HostV4Composition

    @classmethod
    def capture(
        cls,
        *,
        profile: Mapping[str, Any],
        lock: Mapping[str, Any],
        plan: Mapping[str, Any],
        activation: Mapping[str, Any],
        pack_roots: Mapping[str, Path],
        supporting_artifacts: Sequence[PackArtifact],
        verified_effective_artifacts: Mapping[str, str],
        authority_ceilings: Mapping[tuple[str, ...], AuthorityCeilings],
        caller_function_declarations: (
            Mapping[str, Sequence[Mapping[str, Any]]] | None
        ) = None,
    ) -> "ProductionRuntimeV4":
        """Compile only exact plan Pack roots and capture the active graph."""
        binding_pack_ids = {item["pack_id"] for item in plan["bindings"]}
        if set(pack_roots) != binding_pack_ids:
            raise ValueError("Pack roots must exactly equal ResolvedPlan binding Packs")
        compiled: tuple[CompiledPack, ...] = tuple(
            compile_pack_root(pack_roots[pack_id]) for pack_id in sorted(binding_pack_ids)
        )
        artifacts = tuple(item.artifact for item in compiled) + tuple(supporting_artifacts)
        routes = routes_for_plan(plan, compiled)
        composition = HostV4Composition.capture(
            profile=profile,
            lock=lock,
            plan=plan,
            activation=activation,
            artifacts=artifacts,
            routes=routes,
            authority_ceilings=authority_ceilings,
            effective_artifacts=verified_effective_artifacts,
            caller_function_declarations=caller_function_declarations,
        )
        return cls(composition=composition)

    def broker(
        self,
        *,
        authority_store: AuthorityStore,
        adapters: AdapterPlanner,
        adapter_executor: AdapterExecutor,
        backends: BackendRegistry,
        materialization: MaterializationCoordinator,
        admission: RequestAdmissionPort,
        reconciliation: ReconciliationStore,
        terminate_domain: Callable[[str], None] | None = None,
        authority_adapter: AuthorityV4Adapter | None = None,
        acceptance_receipts: AcceptanceReceiptPort | None = None,
        native_wasm_binding_for: (
            Callable[[RequestContext, ResolvedOperationBinding], NativeWasmBinding | None]
            | None
        ) = None,
    ) -> RequestBroker:
        """Build the sole request Broker using this captured authority adapter."""
        authority = authority_adapter or self.composition.authority_adapter(
            authority_store, terminate_domain=terminate_domain
        )
        return RequestBroker(
            catalog=self.composition.catalog,
            adapters=adapters,
            adapter_executor=adapter_executor,
            backends=backends,
            materialization=materialization,
            admission=admission,
            authority=authority,
            audit=authority,
            reconciliation=reconciliation,
            acceptance_receipts=acceptance_receipts,
            native_wasm_binding_for=native_wasm_binding_for,
        )

    def dispatch_session(
        self,
        *,
        broker: RequestBroker,
        context_for: Callable[..., RequestContext],
        effect_scope_for: Callable[..., Mapping[str, Any]],
        providers: Mapping[str, tuple[Mapping[str, Any], ...]],
        authority_control: AuthorityV4Adapter | None = None,
        current_capture_check: Callable[[], None] | None = None,
        pack_ui_assets_for: (
            Callable[[str, str], CapturedPackUIAssets | None] | None
        ) = None,
        owned_authority_store: AuthorityStore | None = None,
        close_callbacks: tuple[Callable[[], None], ...] = (),
        stop_callbacks: tuple[Callable[[], None], ...] = (),
        before_close_callbacks: tuple[Callable[[], None], ...] = (),
        native_provider_runtime_publish: (
            Callable[[str, Callable[[], None]], None] | None
        ) = None,
        native_readiness_for: (
            Callable[[ResolvedOperationBinding], ExecutionBackend | None] | None
        ) = None,
    ) -> "V4DispatchSession":
        """Bind request ports to identities from this captured composition."""
        return V4DispatchSession(
            broker=broker,
            context_for=context_for,
            effect_scope_for=effect_scope_for,
            providers=providers,
            profile_id=str(self.composition.profile["profile_id"]),
            plan_digest=str(self.composition.plan["plan_digest"]),
            profile_revision=str(self.composition.plan["profile_revision"]),
            activation_id=str(self.composition.activation["activation_id"]),
            frontend_entry_id=str(self.composition.profile.get("frontend_entry_id") or ""),
            selected_pack_closure=_selected_frontend_pack_closure(self.composition.lock),
            security_epoch=int(self.composition.activation["security_epoch"]),
            authority_control=authority_control,
            current_capture_check=current_capture_check,
            pack_ui_assets_for=pack_ui_assets_for,
            owned_authority_store=owned_authority_store,
            close_callbacks=close_callbacks,
            stop_callbacks=stop_callbacks,
            before_close_callbacks=before_close_callbacks,
            native_provider_runtime_publish=native_provider_runtime_publish,
            native_readiness_for=native_readiness_for,
        )


@dataclass(frozen=True)
class V4DispatchSession:
    """Authenticated request adapter shared by worker, HTTP, and chat surfaces."""

    broker: RequestBroker
    context_for: Callable[..., RequestContext]
    effect_scope_for: Callable[..., Mapping[str, Any]]
    providers: Mapping[str, tuple[Mapping[str, Any], ...]]
    profile_id: str
    plan_digest: str
    profile_revision: str
    activation_id: str
    frontend_entry_id: str = ""
    selected_pack_closure: tuple[Mapping[str, Any], ...] = ()
    security_epoch: int = 0
    authority_control: AuthorityV4Adapter | None = None
    current_capture_check: Callable[[], None] | None = None
    pack_ui_assets_for: (
        Callable[[str, str], CapturedPackUIAssets | None] | None
    ) = None
    owned_authority_store: AuthorityStore | None = None
    close_callbacks: tuple[Callable[[], None], ...] = ()
    stop_callbacks: tuple[Callable[[], None], ...] = ()
    before_close_callbacks: tuple[Callable[[], None], ...] = ()
    native_provider_runtime_publish: (
        Callable[[str, Callable[[], None]], None] | None
    ) = field(
        default=None, repr=False, compare=False,
    )
    native_readiness_for: (
        Callable[[ResolvedOperationBinding], ExecutionBackend | None] | None
    ) = field(default=None, repr=False, compare=False)
    _close_lock: Any = field(default_factory=threading.RLock, init=False, repr=False, compare=False)
    _completed_closes: set[int] = field(default_factory=set, init=False, repr=False, compare=False)
    _completed_pre_closes: set[int] = field(default_factory=set, init=False, repr=False, compare=False)
    _closing: Any = field(default_factory=threading.Event, init=False, repr=False, compare=False)

    def cancel_pending_reads(self) -> None:
        """Fence server-owned reads at a reusable stop/restart boundary."""

        self.broker.cancel_pending_requests(reads_only=True)
        for callback in self.stop_callbacks:
            callback()

    def close(self) -> None:
        """Fence dispatch and retry failed cleanup without skipping other owners."""

        with self._close_lock:
            self._closing.set()
            failed = False
            for index, callback in enumerate(self.before_close_callbacks):
                if index in self._completed_pre_closes:
                    continue
                try:
                    callback()
                except Exception:
                    failed = True
                else:
                    self._completed_pre_closes.add(index)
            try:
                self.broker.close()
            except Exception:
                failed = True
            if isinstance(self.broker, RequestBroker) and self.broker.has_undrained_requests():
                raise RuntimeError("captured Provider is still draining")
            for index, callback in enumerate(self.close_callbacks):
                if index in self._completed_closes:
                    continue
                try:
                    callback()
                except Exception:
                    failed = True
                else:
                    self._completed_closes.add(index)
            if failed:
                # Keep Authority available for cleanup retries. A callback's
                # exception is not permission to abandon another live owner.
                raise RuntimeError("captured Provider cleanup is incomplete")
            authority_index = len(self.close_callbacks)
            if self.owned_authority_store is not None and authority_index not in self._completed_closes:
                self.owned_authority_store.close()
                self._completed_closes.add(authority_index)

    def __enter__(self) -> "V4DispatchSession":
        """Return this captured session for explicit scoped ownership."""

        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: object | None,
    ) -> None:
        """Release captured Broker and Authority resources."""

        del exc_type, exc_value, traceback
        self.close()

    def assert_current(self) -> None:
        """Fail closed when the persisted activation no longer matches."""

        self._assert_open()
        if self.current_capture_check is None:
            raise RuntimeError("v4 dispatch session has no current-capture verifier")
        self.current_capture_check()

    def _assert_open(self) -> None:
        if self._closing.is_set():
            raise RuntimeError("captured dispatch session is closing")

    def provider_metadata(self, contract_id: str) -> tuple[Mapping[str, Any], ...]:
        """Return metadata pinned when this session was constructed."""
        return self.providers.get(contract_id, ())

    def assert_operation_ready(self, contract_id: str, operation_id: str) -> ExecutionKind:
        """Return the execution kind of the exact production-ready backend."""

        self._assert_open()
        binding = self.broker._catalog.resolve_pinned(contract_id, operation_id)
        backend = self.native_readiness_for(binding) if self.native_readiness_for else None
        if backend is None:
            backend = self.broker._backends.select(binding)
        providers = tuple(
            item
            for item in self.provider_metadata(contract_id)
            if item.get("operation_id") == operation_id
        )
        if len(providers) != 1:
            raise RuntimeError("selected Provider metadata is unavailable")
        provider = providers[0]
        status = backend.status
        expected = {
            "provider_id": binding.function.function_id,
            "function_id": binding.function.function_id,
            "principal_id": binding.principal_ref.value,
            "implementation_digest": binding.function.implementation_digest,
            "backend_id": status.backend_id,
            "backend_digest": status.backend_digest,
            "profile_id": self.profile_id,
            "profile_revision": self.profile_revision,
            "activation_id": self.activation_id,
            "plan_digest": self.plan_digest,
        }
        if any(provider.get(key) != value for key, value in expected.items()):
            raise RuntimeError("selected Provider/backend metadata is stale or wrong")
        return status.execution_kind

    @_scoped_profile_capture
    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: Mapping[str, Any],
        *,
        version_range: str | None = None,
        parent_deadline_monotonic: float | None = None,
        parent_cancellation: threading.Event | None = None,
        parent_cancellation_proof: NestedCancellationProof | None = None,
        independent_saved_cancellation: threading.Event | None = None,
        calendar_dispatch_branch: Any = None,
        inline_parent_scope: Any = None,
        before_dispatch: Callable[[], None] | None = None,
        execution_guard: Callable[[], None] | None = None,
        idempotency_key: str | None = None,
        timeout_ms: int | None = None,
        expected_payload_digest: str | None = None,
    ) -> Mapping[str, Any]:
        """Dispatch through the captured Broker without identity from payload.

        An omitted compatibility requirement is bound to the exact Contract
        version in the immutable plan.  A caller-supplied range remains a
        strict additional constraint and can never select another Provider.
        The optional parent deadline is a Host-only absolute ceiling, never
        derived from application payload fields or renewed for nested work.

        ``idempotency_key``, ``timeout_ms`` and ``expected_payload_digest``
        form the narrow typed dispatch API used by Host-owned consumers
        (for example durable Workflow attempts).  The key reaches the real
        Broker envelope, the timeout only ever narrows the parent deadline,
        and the payload digest is verified against the normalized arguments
        before any dispatch so a pinned resolved input cannot be swapped.
        These fields are never exposed as arbitrary frame overrides.
        """
        self._assert_open()
        arguments = dict(payload)
        session_id = str(arguments.pop("_session_id", "")).strip()
        if idempotency_key is not None and (
            type(idempotency_key) is not str or not idempotency_key
        ):
            raise ValueError("dispatch idempotency key is invalid")
        if timeout_ms is not None and (
            type(timeout_ms) is not int or timeout_ms <= 0
        ):
            raise ValueError("dispatch timeout bound is invalid")
        if expected_payload_digest is not None:
            from tobkiri_protocol.data_codec import digest_payload

            if (
                type(expected_payload_digest) is not str
                or not expected_payload_digest
                or digest_payload(arguments) != expected_payload_digest
            ):
                raise ValueError("dispatch payload does not match its pinned digest")
        if timeout_ms is not None and parent_deadline_monotonic is not None:
            # A caller deadline may only ever tighten the authenticated parent
            # deadline; it can never extend it.
            remaining_ms = int(
                (parent_deadline_monotonic - time.monotonic()) * 1000
            )
            timeout_ms = min(timeout_ms, max(0, remaining_ms))
        parameter_count = len(inspect.signature(self.context_for).parameters)
        if parameter_count >= 3:
            if not session_id:
                raise ValueError("authenticated session binding is required")
            context = self.context_for(contract_id, operation_id, session_id)
        else:
            context = self.context_for(contract_id, operation_id)
        scope_parameter_count = len(inspect.signature(self.effect_scope_for).parameters)
        if scope_parameter_count >= 4:
            scope = self.effect_scope_for(
                contract_id,
                operation_id,
                arguments,
                context,
            )
        else:
            # Compatibility for the small conformance adapters that still
            # expose the original three-argument callback.  Production
            # capture always supplies the context-aware form above.
            scope = self.effect_scope_for(contract_id, operation_id, arguments)
        invocation = InvocationFrame(
            contract_id=contract_id,
            version_range=version_range,
            operation_id=operation_id,
            payload=arguments,
            timeout_ms=timeout_ms,
            idempotency_key=idempotency_key,
        )
        if (
            parent_deadline_monotonic is None
            and parent_cancellation is None
            and parent_cancellation_proof is None
            and independent_saved_cancellation is None
            and calendar_dispatch_branch is None
            and inline_parent_scope is None
            and before_dispatch is None
            and execution_guard is None
        ):
            return self.broker.invoke(invocation, context, effect_scope=scope)
        return self.broker.invoke(
            invocation,
            context,
            effect_scope=scope,
            parent_deadline_monotonic=parent_deadline_monotonic,
            parent_cancellation=parent_cancellation,
            parent_cancellation_proof=parent_cancellation_proof,
            independent_saved_cancellation=independent_saved_cancellation,
            calendar_dispatch_branch=calendar_dispatch_branch,
            inline_parent_scope=inline_parent_scope,
            before_dispatch=before_dispatch,
            execution_guard=execution_guard,
        )

    def run_packvm_acceptance(
        self,
        scenario: str,
        nonce: str,
        *,
        session_id: str,
    ) -> AcceptanceReceipt:
        """Run one finite CI/E2E scenario and consume its Broker-owned receipt."""

        self._assert_open()
        operation_scenario = {
            "original_deadline": "deadline_hold",
            "cancel": "cancel_hold",
            "resource_cleanup": "probe_isolation",
        }.get(scenario, scenario)
        allowed = {
            "probe_isolation",
            "stdin_overflow",
            "stdout_overflow",
            "stderr_overflow",
            "deadline_hold",
            "cancel_hold",
            "abnormal_exit",
        }
        if operation_scenario not in allowed:
            raise ValueError("PackVM acceptance scenario is invalid")
        if len(nonce) != 64 or any(
            character not in "0123456789abcdef" for character in nonce
        ):
            raise ValueError("PackVM acceptance nonce is invalid")
        if not session_id.strip() or len(session_id) > 512:
            raise ValueError("PackVM acceptance session binding is invalid")
        contract_id = "tobkiri.acceptance.packvm.sandbox.v1"
        operation_id = f"tobkiri_packvm_sandbox_qa_pack.{operation_scenario}"
        context = self.context_for(contract_id, operation_id, session_id)
        payload: dict[str, object] = {"nonce": nonce}
        if scenario == "stdin_overflow":
            payload["fill"] = "x" * (1024 * 1024 + 1)
        scope = self.effect_scope_for(contract_id, operation_id, payload, context)
        cancellation = threading.Event()
        timer: threading.Timer | None = None

        def schedule_cancel() -> None:
            nonlocal timer
            timer = threading.Timer(0.05, cancellation.set)
            timer.daemon = True
            timer.start()

        try:
            self.broker.invoke(
                InvocationFrame(
                    contract_id=contract_id,
                    version_range=None,
                    operation_id=operation_id,
                    payload=payload,
                ),
                context,
                effect_scope=scope,
                parent_cancellation=(cancellation if scenario == "cancel" else None),
                before_dispatch=(schedule_cancel if scenario == "cancel" else None),
            )
        except Exception as invoke_error:
            # Expected timeout, cancellation, overflow, and abnormal-exit paths
            # are accepted only if the typed receipt below proves their exact
            # terminal state and cleanup. No exception text crosses the route,
            # but the typed failure class must stay diagnosable in Host logs.
            logger.warning(
                "PackVM acceptance invoke failed closed: %s",
                type(invoke_error).__name__,
                exc_info=invoke_error,
            )
        finally:
            if timer is not None:
                timer.cancel()
        return self.broker.take_acceptance_receipt(context.request_id, nonce)


class DispatchContainer(Protocol):
    """Minimal composition-root port used to publish one captured session."""

    def set_instance(self, name: str, instance: Any) -> None:
        """Install an already-constructed immutable service instance."""


class CapturedDispatchSession(Protocol):
    """Common Host port for immutable runtime and Authority-control sessions."""

    @property
    def profile_id(self) -> str:
        """Return the exact captured Profile identity."""

    @property
    def plan_digest(self) -> str:
        """Return the exact captured ResolvedPlan digest."""

    @property
    def profile_revision(self) -> str:
        """Return the exact captured Profile revision."""

    @property
    def activation_id(self) -> str:
        """Return the exact captured activation identity."""


def install_dispatch_session(
    container: DispatchContainer, session: CapturedDispatchSession
) -> None:
    """Publish the exact captured activation to worker, HTTP, and chat code."""
    if not session.profile_id.strip():
        raise ValueError("v4 dispatch session profile_id must be non-empty")
    if not session.plan_digest.startswith("sha256:"):
        raise ValueError("v4 dispatch session plan_digest must be canonical")
    if not session.profile_revision.startswith("sha256:"):
        raise ValueError("v4 dispatch session profile_revision must be canonical")
    if not session.activation_id.strip():
        raise ValueError("v4 dispatch session activation_id must be non-empty")
    container.set_instance("v4_dispatch_session", session)


__all__ = [
    "CapturedDispatchSession",
    "DispatchContainer",
    "ProductionRuntimeV4",
    "V4DispatchSession",
    "install_dispatch_session",
]

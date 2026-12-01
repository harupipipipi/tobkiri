"""Finite localhost HTTP boundary for the captured Tobkiri Pack v4 runtime."""

from __future__ import annotations

import heapq
import logging
import os
import re
import threading
import time
import uuid
from contextlib import AbstractContextManager, ExitStack, nullcontext
from copy import deepcopy
from dataclasses import dataclass
from enum import Enum
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import MappingProxyType
from typing import (
    TYPE_CHECKING,
    Any,
    Callable,
    Mapping,
    Protocol,
    cast,
    runtime_checkable,
)
from urllib.parse import parse_qs, parse_qsl, quote, urlencode, urlparse

from .api.api_response import APIResponse
from .api.browser_access import BrowserAccessHTTPMixin, browser_access_document
from .api.auth_gate import (
    APPROVAL_SESSION_COOKIE,
    PANEL_SESSION_COOKIE,
    SESSION_COOKIE_NAMES,
    AuthGateMixin,
)
from .api.calendar_contract_alias import bundled_calendar_contract_alias
from .api.http_response import ResponseWriterMixin
from .api.packvm_capacity_errors import (
    PACKVM_HOST_CAPACITY_INSUFFICIENT,
    bounded_capacity_details,
    is_saved_turn_capacity_refusal,
    saved_turn_capacity_details,
)
from .api.request_body import RequestBodyMixin
from .api.setup_handlers import SetupHandlersMixin
from .api.web_mounts import WebMountMixin
from .api.web_mounts import WebMountEntry
from .control_reconciliation_v4 import (
    ControlReconciliationCapacityError,
    ControlReconciliationConflictError,
    ControlReconciliationError,
    ControlReconciliationNotFoundError,
    ControlReconciliationStore,
    ControlReconciliationUnavailableError,
)
from .conversation_list_native_v4 import (
    ConversationReadHTTPScope,
    bind_conversation_read_http_scope,
    conversation_presentation_route,
)
from .conversation_title_native_v4 import (
    ConversationTitleHTTPScope,
    bind_conversation_title_http_scope,
    is_conversation_title_route,
)
from .credential_transport import CredentialMaterialStoreFactory
from .global_contracts.http_contract_dispatch import (
    HTTPCapabilitySnapshot,
    HTTPContractBinding,
    HTTPContractRouteError,
    HTTPContractTarget,
    contract_binding_map,
    is_contract_route_path,
    resolve_contract_route,
)
from tobkiri_protocol.canonical import canonical_digest
from tobkiri_protocol.data_codec import digest_record
from tobkiri_host.acceptance_receipts import AcceptanceReceipt, AcceptanceReceiptPort
from tobkiri_host.backends import ExecutionBackend
from .host_contract import (
    ExecutionProfileIdentity,
    HostContractError,
    capture_host_contract,
    capture_host_contract_from_file,
    validate_host_contract,
)
from .model_settings_native_v4 import (
    ModelSaveHTTPScope,
    ModelSettingsHTTPScope,
    bind_model_save_http_scope,
    bind_model_settings_http_scope,
    is_model_settings_read,
    is_model_settings_save,
)
from .ui_settings_view_native_v4 import (
    UiSettingsViewHTTPScope,
    bind_ui_settings_view_http_scope,
    is_ui_settings_view,
)
from .ui_preferences_native_v4 import (
    UiPreferencesHTTPScope,
    bind_ui_preferences_http_scope,
    is_ui_preferences_write,
)
from .ui_model_state_native_v4 import (
    UiModelStateHTTPScope,
    bind_ui_model_state_http_scope,
    model_state_route_method,
)
from .panel_auth import PanelAuthBinding, PanelAuthManager, get_panel_auth_manager
from .pack_control_v4 import RuntimeSurfaceFactory
from .authority.v4_models import AuthorityDenied
from .authority.v4 import AuthorityStore
from tobkiri_host.errors import (
    AmbiguousEffectError,
    HostCoreError,
    SavedTurnNotStartedError,
)

if TYPE_CHECKING:
    from .native_generation_budget import NativeGenerationBudgetTemplate

logger = logging.getLogger(__name__)

# Leave the native Launcher enough of its five-second quit budget to reap the
# Pack shell and kernel after a bounded HTTP drain. Chat cancellation remains a
# separate acceptance path; a quit must not wait for that path indefinitely.
THREAD_JOIN_TIMEOUT_SECONDS = 3
MAX_CONCURRENT_REQUESTS = 32
_REQUEST_SOCKET_TIMEOUT_SECONDS = 30.0
_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
# Startup capture assertions can collide with a writer's packaged-artifact
# hash or a crash-recovery republish.  Each attempt keeps its bounded lock
# wait, so transient holds are retried inside a budget sized past the
# worst-case writer hold instead of exiting the surface before it serves.
_ASSERT_CURRENT_RETRY_BUDGET_SECONDS = 45.0
_ASSERT_CURRENT_RETRY_DELAY_SECONDS = 0.05
_ASSERT_CURRENT_RETRY_DELAY_MAX_SECONDS = 0.5

# A presenter-scoped session minted by the approval window's dedicated code
# exchange may only present the one interactive approval request it was
# issued for.  Contract dispatch performs the exact request-id check; this
# fixed allowlist fences the session away from every other operation.
_PRESENTER_SCOPED_CONTRACT_ID = "tobkiri.service.interactive-approval.v1"
_PRESENTER_SCOPED_OPERATIONS = frozenset(
    {
        "interactive_approval.get",
        "interactive_approval.approve",
        "interactive_approval.deny",
    }
)


def _is_activation_lock_timeout(error: BaseException) -> bool:
    """Classify a bounded cross-process activation-lock wait when resolvable."""

    try:
        from .profile_runtime_port import require_profile_runtime

        return bool(require_profile_runtime().is_activation_lock_timeout(error))
    except Exception:
        return False


class HTTPRuntimeErrorCode(str, Enum):
    """Stable Host error vocabulary for a captured HTTP operation."""

    PROFILE_NOT_ACTIVE = "PROFILE_NOT_ACTIVE"
    STALE_REVISION = "STALE_REVISION"
    DIGEST_MISMATCH = "DIGEST_MISMATCH"
    OPERATION_NOT_FOUND = "OPERATION_NOT_FOUND"
    UNAPPROVED = "UNAPPROVED"
    TIMEOUT = "TIMEOUT"
    UNSUPPORTED_PLATFORM = "UNSUPPORTED_PLATFORM"
    INVALID_REQUEST = "INVALID_REQUEST"
    SAVED_TURN_NOT_STARTED = "SAVED_TURN_NOT_STARTED"
    PACKVM_HOST_CAPACITY_INSUFFICIENT = PACKVM_HOST_CAPACITY_INSUFFICIENT
    WORKFLOW_RUN_OWNER_UNAVAILABLE = "WORKFLOW_RUN_OWNER_UNAVAILABLE"
    API_FAILURE = "API_FAILURE"


_PUBLIC_ERROR_MESSAGES: Mapping[str, str] = {
    HTTPRuntimeErrorCode.WORKFLOW_RUN_OWNER_UNAVAILABLE.value: (
        "The Workflow run owner cannot be verified. Return to its original "
        "signed-in window if available. Otherwise inspect its recorded outcomes "
        "before creating a new run; do not repeat unreconciled effects."
    ),
    HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value: (
        "The saved conversation changed or lacks a required model; execution did not start"
    ),
    HTTPRuntimeErrorCode.INVALID_REQUEST.value: "The request is invalid",
    HTTPRuntimeErrorCode.PROFILE_NOT_ACTIVE.value: "The active Profile is unavailable",
    HTTPRuntimeErrorCode.STALE_REVISION.value: "The Profile revision is stale",
    HTTPRuntimeErrorCode.DIGEST_MISMATCH.value: "The request binding does not match",
    HTTPRuntimeErrorCode.OPERATION_NOT_FOUND.value: (
        "The operation is absent from the current data root"
    ),
    HTTPRuntimeErrorCode.UNAPPROVED.value: "Host approval is required",
    HTTPRuntimeErrorCode.TIMEOUT.value: "The runtime operation timed out",
    HTTPRuntimeErrorCode.UNSUPPORTED_PLATFORM.value: (
        "PackVM provisioning is available only on macOS on Apple Silicon in this build."
    ),
    HTTPRuntimeErrorCode.API_FAILURE.value: "The runtime operation is unavailable",
    HTTPRuntimeErrorCode.PACKVM_HOST_CAPACITY_INSUFFICIENT.value: (
        "PackVM requires more free storage on this computer"
    ),
}

_PUBLIC_ERROR_STATUS: Mapping[str, int] = {
    HTTPRuntimeErrorCode.WORKFLOW_RUN_OWNER_UNAVAILABLE.value: 403,
    HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value: 409,
    HTTPRuntimeErrorCode.INVALID_REQUEST.value: 400,
    HTTPRuntimeErrorCode.PROFILE_NOT_ACTIVE.value: 409,
    HTTPRuntimeErrorCode.STALE_REVISION.value: 409,
    HTTPRuntimeErrorCode.DIGEST_MISMATCH.value: 409,
    HTTPRuntimeErrorCode.OPERATION_NOT_FOUND.value: 404,
    HTTPRuntimeErrorCode.UNAPPROVED.value: 403,
    HTTPRuntimeErrorCode.TIMEOUT.value: 504,
    HTTPRuntimeErrorCode.UNSUPPORTED_PLATFORM.value: 422,
    HTTPRuntimeErrorCode.API_FAILURE.value: 503,
    HTTPRuntimeErrorCode.PACKVM_HOST_CAPACITY_INSUFFICIENT.value: 503,
}

_HOST_CONTRACT_UNSET = object()

_ERROR_CODE_ALIASES: Mapping[str, str] = {
    "denied": HTTPRuntimeErrorCode.UNAPPROVED.value,
    "pack_control_denied": HTTPRuntimeErrorCode.UNAPPROVED.value,
    "pack_control_invalid_request": HTTPRuntimeErrorCode.INVALID_REQUEST.value,
    "pack_control_conflict": HTTPRuntimeErrorCode.STALE_REVISION.value,
    "pack_control_stale_revision": HTTPRuntimeErrorCode.STALE_REVISION.value,
    "pack_control_digest_mismatch": HTTPRuntimeErrorCode.DIGEST_MISMATCH.value,
    "pack_control_operation_not_found": HTTPRuntimeErrorCode.OPERATION_NOT_FOUND.value,
    "pack_control_unapproved": HTTPRuntimeErrorCode.UNAPPROVED.value,
    "pack_control_unavailable": HTTPRuntimeErrorCode.API_FAILURE.value,
    "pack_control_timeout": HTTPRuntimeErrorCode.TIMEOUT.value,
    "timed_out": HTTPRuntimeErrorCode.TIMEOUT.value,
    "backend_unavailable": HTTPRuntimeErrorCode.API_FAILURE.value,
    "provider_failed": HTTPRuntimeErrorCode.API_FAILURE.value,
    "audit_unavailable": HTTPRuntimeErrorCode.API_FAILURE.value,
    "busy": HTTPRuntimeErrorCode.API_FAILURE.value,
    "resource_exhausted": HTTPRuntimeErrorCode.API_FAILURE.value,
    "host_core_error": HTTPRuntimeErrorCode.API_FAILURE.value,
}


def _public_error_code(value: object) -> str:
    """Return one stable public code without reflecting provider-controlled text."""

    if isinstance(value, HTTPRuntimeErrorCode):
        return value.value
    candidate = str(value or "").strip()
    if candidate in _PUBLIC_ERROR_STATUS:
        return candidate
    return _ERROR_CODE_ALIASES.get(candidate.lower(), HTTPRuntimeErrorCode.API_FAILURE.value)


def _public_error_result(
    code: object, *, error: BaseException | None = None
) -> dict[str, object]:
    """Build the only error representation persisted or returned by PackAPI."""

    public_code = _public_error_code(code)
    result: dict[str, object] = {
        "host_operation_api_version": "io.tobkiri.host.operation.v1",
        "state": "error",
        "code": public_code,
        "message": _PUBLIC_ERROR_MESSAGES[public_code],
        "retryable": public_code
        in {
            HTTPRuntimeErrorCode.TIMEOUT.value,
            HTTPRuntimeErrorCode.API_FAILURE.value,
            HTTPRuntimeErrorCode.PACKVM_HOST_CAPACITY_INSUFFICIENT.value,
        },
        "write_set": [],
    }
    if public_code == PACKVM_HOST_CAPACITY_INSUFFICIENT and error is not None:
        result.update(saved_turn_capacity_details(error))
    return result


def _exception_error_code(error: BaseException) -> str:
    """Classify an internal exception without exposing its text or class name."""

    current: BaseException | None = error
    seen: set[int] = set()
    host_code: str | None = None
    while current is not None and id(current) not in seen:
        seen.add(id(current))
        if isinstance(current, SavedTurnNotStartedError):
            return HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value
        if is_saved_turn_capacity_refusal(current):
            return HTTPRuntimeErrorCode.PACKVM_HOST_CAPACITY_INSUFFICIENT.value
        captured_code = getattr(current, "code", None)
        if captured_code is not None:
            normalized = _public_error_code(captured_code)
            if normalized not in {
                HTTPRuntimeErrorCode.API_FAILURE.value,
                HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value,
                HTTPRuntimeErrorCode.PACKVM_HOST_CAPACITY_INSUFFICIENT.value,
            }:
                return normalized
        if isinstance(current, ControlReconciliationNotFoundError):
            return HTTPRuntimeErrorCode.OPERATION_NOT_FOUND.value
        if isinstance(current, ControlReconciliationConflictError):
            return HTTPRuntimeErrorCode.DIGEST_MISMATCH.value
        if isinstance(current, ControlReconciliationUnavailableError):
            return HTTPRuntimeErrorCode.API_FAILURE.value
        if isinstance(current, AuthorityDenied):
            authority_codes = {
                "authority_denied": HTTPRuntimeErrorCode.UNAPPROVED.value,
                "revoked": HTTPRuntimeErrorCode.UNAPPROVED.value,
                "stale_epoch": HTTPRuntimeErrorCode.STALE_REVISION.value,
                "stale_revision": HTTPRuntimeErrorCode.STALE_REVISION.value,
                "digest_mismatch": HTTPRuntimeErrorCode.DIGEST_MISMATCH.value,
                "backend_unavailable": HTTPRuntimeErrorCode.API_FAILURE.value,
                "timed_out": HTTPRuntimeErrorCode.TIMEOUT.value,
            }
            return authority_codes.get(str(current.code), HTTPRuntimeErrorCode.UNAPPROVED.value)
        if isinstance(current, HostCoreError):
            candidate = str(current.code)
            if candidate in _ERROR_CODE_ALIASES:
                mapped = _ERROR_CODE_ALIASES[candidate]
                if candidate.startswith("pack_control_"):
                    return mapped
                if mapped != HTTPRuntimeErrorCode.API_FAILURE.value:
                    return mapped
                host_code = mapped
        if isinstance(current, (KeyError, ValueError)):
            return HTTPRuntimeErrorCode.INVALID_REQUEST.value
        current = current.__cause__ or current.__context__
    if host_code is not None:
        return host_code
    return HTTPRuntimeErrorCode.API_FAILURE.value


def _result_record_refs(result: Mapping[str, Any]) -> list[Mapping[str, str]]:
    """Return stable non-secret record references from one mutation result."""

    references: list[Mapping[str, str]] = []
    for key, value in sorted(result.items()):
        if not key.endswith("_id") or not isinstance(value, str) or not value:
            continue
        digest_key = key.removesuffix("_id") + "_digest"
        digest = result.get(digest_key)
        reference: dict[str, str] = {"kind": key.removesuffix("_id"), "id": value}
        if isinstance(digest, str) and digest.startswith("sha256:"):
            reference["digest"] = digest
        references.append(reference)
    return references


_RETIRED_API_ROOTS = frozenset(
    {
        "auth",
        "authority",
        "blocks",
        "capabilities",
        "containers",
        "desktop",
        "flows",
        "executors",
        "functions",
        "graphs",
        "integrations",
        "mobile",
        "network",
        "nodes",
        "packs",
        "panel",
        "pip",
        "privileges",
        "profiles",
        "routes",
        "runtime",
        "secrets",
        "stores",
        "units",
        "viewer",
        "webhooks",
    }
)


class DispatchSession(Protocol):
    """Captured Broker session exposed to the HTTP adapter."""

    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: Mapping[str, object],
        *,
        version_range: str | None = None,
    ) -> Mapping[str, object]:
        """Invoke one exact qualified operation through RequestBroker."""

    def provider_metadata(self, contract_id: str) -> tuple[Mapping[str, object], ...]:
        """Return the providers pinned into the captured activation."""

    def assert_current(self) -> None:
        """Reject a stale, revoked, or replaced capture."""

    def assert_operation_ready(self, contract_id: str, operation_id: str) -> None:
        """Reject a selected operation without a production backend."""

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

    @property
    def security_epoch(self) -> int:
        """Return the exact captured Authority security epoch."""


@runtime_checkable
class PackVMAcceptanceSession(Protocol):
    """Dispatch session that can run finite PackVM QA acceptance scenarios."""

    def run_packvm_acceptance(
        self,
        scenario: str,
        nonce: str,
        *,
        session_id: str,
    ) -> AcceptanceReceipt:
        """Run one finite CI/E2E scenario and return its Broker-owned receipt."""


@dataclass(frozen=True)
class RuntimeCaptureInputs:
    """App-supplied immutable inputs needed to recapture a HTTP runtime."""

    bundle_root: Path
    ecosystem_root: Path
    contract_bindings: tuple[HTTPContractBinding, ...]
    activation_snapshot_loader: ActivationSnapshotLoader | None = None
    runtime_surface_factory: RuntimeSurfaceFactory | None = None
    capability_binding_snapshot_factory: CapabilityBindingSnapshotFactory | None = None
    capability_binding_selector: CapabilityBindingSelector | None = None
    packvm_backend_factory: Callable[[], ExecutionBackend | None] | None = None
    credential_store_factory: CredentialMaterialStoreFactory | None = None
    # Immutable application/Host policy; never supplied by HTTP or Pack input.
    generation_budget_template: NativeGenerationBudgetTemplate | None = None
    acceptance_receipts: AcceptanceReceiptPort | None = None
    chat_continuation_approve: Callable[..., Mapping[str, object]] | None = None
    chat_continuation_resume: Callable[..., Mapping[str, object]] | None = None
    authority_approval_window_open: (
        Callable[[str], Mapping[str, object]] | None
    ) = None
    model_search: (
        Callable[
            [
                Mapping[str, object],
                list[Mapping[str, object]],
                list[Mapping[str, object]],
                Mapping[str, object],
            ],
            Mapping[str, object],
        ]
        | None
    ) = None


class ActivationSnapshotLoader(Protocol):
    """Application verification of an already-selected activation envelope."""

    def __call__(
        self,
        *,
        active: object,
        workspace: Path,
        profile_id: str,
        authority_store: AuthorityStore,
        catalog: object,
    ) -> object:
        """Return the persisted active snapshot for this Profile."""


class CapabilityBindingSnapshotFactory(Protocol):
    """Application serialization of capability capture facts."""

    def __call__(
        self,
        binding: object,
        *,
        session: object,
        catalog: Mapping[str, object],
    ) -> Mapping[str, object]:
        """Return capability facts for the app surface."""


class CapabilityBindingSelector(Protocol):
    """Application selection of one capability binding from its route map."""

    def __call__(self, bindings: tuple[object, ...]) -> object | None:
        """Return the capability binding or ``None`` when unavailable."""


class RuntimeCaptureFactory(Protocol):
    """Composition root for application-owned map and artifact selection."""

    def __call__(self, active: object | None = None) -> RuntimeCaptureInputs:
        """Return the exact app-selected inputs for one capture boundary."""


def packvm_disabled_capture_factory(
    factory: RuntimeCaptureFactory | None,
) -> RuntimeCaptureFactory | None:
    """Reject capture inputs that could register PackVM in the probe build."""
    if factory is None:
        return None

    def capture(active: object | None = None) -> RuntimeCaptureInputs:
        inputs = factory(active)
        if (
            inputs.packvm_backend_factory is not None
            or inputs.acceptance_receipts is not None
        ):
            raise ValueError("PackVM capture inputs are unavailable in the probe build")
        return inputs

    return capture


class CapabilitySnapshotFactory(Protocol):
    """App-owned contribution capture injected into the generic HTTP Host."""

    def __call__(
        self,
        binding: HTTPContractBinding,
        *,
        session: DispatchSession,
        catalog: Mapping[str, object],
    ) -> HTTPCapabilitySnapshot:
        """Return targets admitted for this exact application capture."""


class CapabilitySnapshotReader(Protocol):
    """Read one captured capability snapshot for a selected HTTP map entry."""

    def __call__(
        self,
        binding: HTTPContractBinding,
        *,
        catalog: Mapping[str, object] | None = None,
    ) -> HTTPCapabilitySnapshot:
        """Return capture-verified static and dynamic targets."""


@dataclass(frozen=True)
class ApplicationHTTPContractRequest:
    """An application-decoded dynamic request, still subject to Host checks."""

    target: HTTPContractTarget
    payload: Mapping[str, object]


class HTTPApplicationPresentation(Protocol):
    """Application-owned HTTP payload and result presentation rules."""

    def decode_request(
        self,
        binding: HTTPContractBinding,
        *,
        body: Mapping[str, object],
        query: Mapping[str, object],
        session: DispatchSession,
        snapshot: HTTPCapabilitySnapshot,
    ) -> ApplicationHTTPContractRequest | None:
        """Decode an application-specific multi-target request."""

    def normalize_payload(
        self,
        target: HTTPContractTarget,
        payload: Mapping[str, object],
        *,
        session: DispatchSession,
        workspace_binding_resolver: WorkspaceBindingResolver | None,
    ) -> Mapping[str, object]:
        """Apply application-specific payload semantics after Host selection."""

    def requires_operation_ready(self, target: HTTPContractTarget) -> bool:
        """Return whether this UI target must be backend-ready at bind time."""

    def startup_operation_requirements(self) -> tuple[tuple[str, str], ...]:
        """Return exact additional operations required before chat opens."""

    def present_result(
        self,
        binding: HTTPContractBinding,
        result: Mapping[str, object],
        *,
        session: DispatchSession | None,
        routes: Mapping[tuple[str, str], HTTPContractBinding],
        capability_snapshot: CapabilitySnapshotReader,
    ) -> Mapping[str, object]:
        """Apply app UI projection to a Host-sanitized terminal result."""


class WorkspaceBindingResolver(Protocol):
    """Host-injected port for an immutable selected-workspace capture."""

    def __call__(self, profile_id: str) -> Mapping[str, object]:
        """Return canonical root and filesystem identity for the Profile."""


class LifecyclePort(Protocol):
    """Read-only lifecycle surface required by the HTTP shell."""

    def check_setup_status(self) -> dict[str, object]:
        """Return canonical setup and readiness state."""

    def get_health(self) -> dict[str, object]:
        """Return current process health."""


class PackVMLifecyclePort(Protocol):
    """Typed Host-owned lifecycle for the dedicated v4 PackVM."""

    def production_backend_registration(self) -> object | None: ...

    def prepare(self, *, session_id: str | None = None) -> Mapping[str, object]: ...

    def consent(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]: ...

    def provision(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]: ...

    def doctor(self) -> Mapping[str, object]: ...

    def readiness_snapshot(self) -> Mapping[str, object]: ...

    def presentation_readiness_reader(
        self,
    ) -> Callable[[], Mapping[str, object]] | None: ...

    def progress(
        self, operation_id: str, *, session_id: str | None = None
    ) -> Mapping[str, object]: ...

    def cancel(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]: ...

    def stop(self, payload: Mapping[str, object]) -> Mapping[str, object]: ...

    def cleanup(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]: ...


@dataclass(frozen=True)
class RuntimeHTTPConfig:
    """Verified local-only server coordinates."""

    host: str
    port: int

    @classmethod
    def verify(cls, host: str, port: int) -> "RuntimeHTTPConfig":
        """Canonicalize a loopback request and reject network exposure."""

        if host.strip().lower() not in _LOOPBACK_HOSTS:
            raise ValueError("Pack v4 HTTP server is loopback-only")
        if not isinstance(port, int) or not 0 <= port <= 65535:
            raise ValueError("Pack v4 HTTP port must be between 0 and 65535")
        return cls(host="127.0.0.1", port=port)


class _PackThreadingHTTPServer(ThreadingHTTPServer):
    """Thread-per-request local server with bounded lifecycle semantics."""

    allow_reuse_address = True
    daemon_threads = True
    block_on_close = False
    request_queue_size = 128

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        self._request_condition = threading.Condition()
        self._active_requests = 0
        self._accepting_requests = True
        self._request_slots = threading.BoundedSemaphore(MAX_CONCURRENT_REQUESTS)
        super().__init__(*args, **kwargs)

    def process_request(self, request: Any, client_address: Any) -> None:
        with self._request_condition:
            accepted = self._accepting_requests and self._request_slots.acquire(blocking=False)
            if accepted:
                self._active_requests += 1
        if not accepted:
            self._reject_overloaded_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            with self._request_condition:
                self._active_requests -= 1
                self._request_condition.notify_all()
            self._request_slots.release()
            raise

    def process_request_thread(self, request: Any, client_address: Any) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            with self._request_condition:
                self._active_requests -= 1
                self._request_condition.notify_all()
            self._request_slots.release()

    def _reject_overloaded_request(self, request: Any) -> None:
        """Apply backpressure without allocating another handler thread."""

        body = b'{"success":false,"error":"Pack API request capacity exhausted"}'
        response = (
            b"HTTP/1.1 503 Service Unavailable\r\n"
            b"Content-Type: application/json; charset=utf-8\r\n"
            b"Cache-Control: no-store\r\n"
            b"Connection: close\r\n" + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body
        )
        try:
            request.sendall(response)
        except OSError:
            pass
        finally:
            self.shutdown_request(request)

    def request_shutdown(self) -> None:
        """Request ``serve_forever`` exit without waiting for its thread."""

        # ``BaseServer.shutdown`` performs this assignment and then waits on
        # its private event.  Stop owns the bounded join below, so avoid that
        # unbounded wait while retaining the standard serve-forever signal.
        setattr(self, "_BaseServer__shutdown_request", True)

    def stop_accepting_requests(self) -> None:
        """Fence new handlers before lifecycle teardown begins."""

        with self._request_condition:
            self._accepting_requests = False

    def close_handler_slots(self) -> None:
        """Permanently fence this server instance after all handlers drain."""

        with self._request_condition:
            self._accepting_requests = False

    def wait_for_request_drain(self, timeout: float) -> bool:
        """Wait a bounded interval for accepted handlers to finish."""

        deadline = time.monotonic() + timeout
        with self._request_condition:
            while self._active_requests:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._request_condition.wait(remaining)
        return True

    def teardown_snapshot(self) -> dict[str, object]:
        """Return bounded, non-sensitive state for failed teardown diagnostics."""

        with self._request_condition:
            return {
                "active_requests": self._active_requests,
                "accepting_requests": self._accepting_requests,
            }


class _RequestReplayCapacityError(RuntimeError):
    """Raised when replay state is full of still-live session identities."""


@dataclass
class _ReplaySession:
    request_ids: dict[str, float]


class _RequestReplayGuard:
    """Consume browser request identities once per authenticated server."""

    _REQUEST_ID = re.compile(
        r"^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-" r"[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
    )

    DEFAULT_CAPACITY = 100_000

    def __init__(
        self,
        *,
        capacity: int = DEFAULT_CAPACITY,
        clock: Callable[[], float] = time.monotonic,
        max_session_ttl_seconds: float = PanelAuthManager.DEFAULT_SESSION_TTL_SECONDS,
    ) -> None:
        if capacity <= 0:
            raise ValueError("replay capacity must be positive")
        if max_session_ttl_seconds <= 0:
            raise ValueError("maximum session TTL must be positive")
        self._lock = threading.Lock()
        self._capacity = capacity
        self._clock = clock
        self._max_session_ttl_seconds = max_session_ttl_seconds
        self._sessions: dict[str, _ReplaySession] = {}
        self._expirations: list[tuple[float, str, str]] = []
        self._size = 0

    def consume(
        self,
        session_id: str,
        request_id: str,
        *,
        session_ttl_seconds: float | None = None,
    ) -> bool:
        """Return true only for a fresh canonical request identity."""

        if not session_id or self._REQUEST_ID.fullmatch(request_id) is None:
            return False
        requested_ttl = (
            self._max_session_ttl_seconds
            if session_ttl_seconds is None
            else float(session_ttl_seconds)
        )
        ttl = min(
            self._max_session_ttl_seconds,
            max(0.0, requested_ttl),
        )
        with self._lock:
            now = self._clock()
            self._purge_expired_locked(now)
            session = self._sessions.get(session_id)
            if session is None:
                session = _ReplaySession(request_ids={})
                self._sessions[session_id] = session
            if request_id in session.request_ids:
                return False
            if self._size >= self._capacity:
                if not session.request_ids:
                    del self._sessions[session_id]
                raise _RequestReplayCapacityError("request replay capacity exhausted")
            expires_at = now + ttl
            session.request_ids[request_id] = expires_at
            heapq.heappush(self._expirations, (expires_at, session_id, request_id))
            self._size += 1
        return True

    def _purge_expired_locked(self, now: float) -> None:
        while self._expirations and self._expirations[0][0] <= now:
            expires_at, session_id, request_id = heapq.heappop(self._expirations)
            session = self._sessions.get(session_id)
            if session is None or session.request_ids.get(request_id) != expires_at:
                continue
            del session.request_ids[request_id]
            self._size -= 1
            if not session.request_ids:
                del self._sessions[session_id]

    def renew_session(self, session_id: str, *, session_ttl_seconds: float) -> None:
        """Purge elapsed identities without extending their absolute horizons."""

        with self._lock:
            self._purge_expired_locked(self._clock())

    def snapshot(self) -> Mapping[str, int]:
        """Return non-sensitive bounded-state counters for tests and diagnostics."""

        with self._lock:
            self._purge_expired_locked(self._clock())
            return {
                "capacity": self._capacity,
                "entries": self._size,
                "sessions": len(self._sessions),
            }

    def valid(self, session_id: str, request_id: str) -> bool:
        """Return whether an identity is canonical without consuming it."""

        return bool(session_id and self._REQUEST_ID.fullmatch(request_id))


class PackAPIHandler(
    ResponseWriterMixin,
    AuthGateMixin,
    BrowserAccessHTTPMixin,
    RequestBodyMixin,
    SetupHandlersMixin,
    WebMountMixin,
    BaseHTTPRequestHandler,
):
    """Serve only health, setup, panel auth/static, and Pack v4 dispatch."""

    _CLIENT_DISCONNECT_EXCEPTIONS = (
        BrokenPipeError,
        ConnectionResetError,
        ConnectionAbortedError,
    )
    _panel_auth_manager: PanelAuthManager | None = None
    _dispatch_session: DispatchSession | None = None
    _contract_routes: Mapping[tuple[str, str], HTTPContractBinding] = {}
    _capability_snapshot_factory: CapabilitySnapshotFactory | None = None
    _application_presentation: HTTPApplicationPresentation | None = None
    _contract_replay_guard: _RequestReplayGuard | None = None
    _operation_journal: ControlReconciliationStore | None = None
    _runtime_refresh: Callable[[DispatchSession | None], None] | None = None
    _packvm_lifecycle: PackVMLifecyclePort | None = None
    _packvm_disabled = False
    _native_pack_key_ceremony: Any | None = None
    _native_pack_owner_binding: Any | None = None
    _native_pack_owner_composed = False
    _native_first_setup = False
    _native_setup_denial_binding: PanelAuthBinding | None = None
    _workspace_binding_resolver: WorkspaceBindingResolver | None = None
    _host_contract_snapshot: Mapping[str, Any] | None = None
    _instance_web_mounts: tuple[WebMountEntry, ...] | None = None
    app_lifecycle_manager: LifecyclePort | None = None
    _runtime_port = 8765
    _request_auth_mode: str | None = None
    _panel_session: Mapping[str, object] | None = None
    _panel_session_cookie: str | None = None
    _raw_body_bytes = b""
    _request_snapshot_source: Callable[[], type["PackAPIHandler"] | None] | None = None
    _request_snapshot_owner: object | None = None
    _request_snapshot_generation: int | None = None
    _request_contract_context: ExitStack | None = None

    @staticmethod
    def canonical_v4_server_handler(
        *,
        panel_auth_manager: PanelAuthManager,
        dispatch_session: DispatchSession | None,
        app_lifecycle_manager: LifecyclePort | None,
        contract_routes: (Mapping[tuple[str, str], HTTPContractBinding] | None) = None,
        capability_snapshot_factory: CapabilitySnapshotFactory | None = None,
        application_presentation: HTTPApplicationPresentation | None = None,
        replay_guard: _RequestReplayGuard | None = None,
        operation_journal: ControlReconciliationStore | None = None,
        web_mounts: tuple[WebMountEntry, ...] | None = None,
        runtime_refresh: Callable[[DispatchSession | None], None] | None = None,
        workspace_binding_resolver: WorkspaceBindingResolver | None = None,
        packvm_lifecycle: PackVMLifecyclePort | None = None,
        packvm_disabled: bool = False,
        host_contract: Mapping[str, Any] | None = None,
        request_snapshot_source: (
            Callable[[], type["PackAPIHandler"] | None] | None
        ) = None,
        request_snapshot_owner: object | None = None,
        request_snapshot_generation: int | None = None,
        native_pack_owner_binding: Any | None = None,
        native_first_setup: bool = False,
    ) -> type["PackAPIHandler"]:
        """Create an isolated handler bound to one captured runtime session."""

        if packvm_disabled and packvm_lifecycle is not None:
            raise ValueError("PackVM disabled mode cannot own a lifecycle")
        from .native_pack_key_authorization import NativePackKeyVersionCeremony

        bound_key_ceremony = NativePackKeyVersionCeremony()
        bound_panel_auth = panel_auth_manager
        bound_dispatch = dispatch_session
        native_setup_denial_binding = (
            PackAPIHandler._panel_binding_from_capture(bound_dispatch)
            if native_first_setup and bound_dispatch is not None
            else None
        )
        from .native_pack_owner_binding import capture_native_pack_owner_binding

        if native_pack_owner_binding is None:
            configured_policy = PackAPIHandler._native_pack_trust_store()
            bound_native_owner = capture_native_pack_owner_binding(
                bound_dispatch, trust_store_path=configured_policy,
            )
        else:
            # A refreshed generation must retain the server's original owner.
            capture_native_pack_owner_binding(
                bound_dispatch,
                owner_root=native_pack_owner_binding.owner_root,
                trust_store_path=native_pack_owner_binding.trust_store_path,
            )
            bound_native_owner = native_pack_owner_binding
        bound_lifecycle = app_lifecycle_manager
        bound_contract_routes = dict(contract_routes or {})
        bound_capability_snapshot_factory = capability_snapshot_factory
        bound_application_presentation = application_presentation
        bound_replay_guard = replay_guard
        bound_operation_journal = operation_journal
        from .captured_pack_ui_assets_v4 import bind_captured_pack_web_mounts

        bound_web_mounts = bind_captured_pack_web_mounts(
            web_mounts,
            getattr(bound_dispatch, "pack_ui_assets_for", None),
        )
        bound_runtime_refresh = runtime_refresh
        bound_panel_refresh_lock = threading.Lock()
        bound_workspace_binding_resolver = workspace_binding_resolver
        bound_packvm_lifecycle = packvm_lifecycle
        bound_host_contract = (
            validate_host_contract(
                host_contract,
                expected_identity=(
                    bound_dispatch
                    if bound_dispatch is not None
                    and getattr(bound_dispatch, "session_kind", None) != "host_profile_control"
                    else None
                ),
            )
            if host_contract is not None
            else None
        )

        class BoundPackAPIHandler(PackAPIHandler):
            _request_snapshot_source = (
                staticmethod(request_snapshot_source)
                if request_snapshot_source is not None
                else None
            )
            _request_snapshot_owner = request_snapshot_owner
            _request_snapshot_generation = request_snapshot_generation
            _panel_auth_manager = bound_panel_auth
            _dispatch_session = bound_dispatch
            app_lifecycle_manager = bound_lifecycle
            _contract_routes = bound_contract_routes
            _capability_snapshot_factory = (
                staticmethod(bound_capability_snapshot_factory)
                if bound_capability_snapshot_factory is not None
                else None
            )
            _application_presentation = bound_application_presentation
            _contract_replay_guard = bound_replay_guard
            _operation_journal = bound_operation_journal
            _packvm_lifecycle = bound_packvm_lifecycle
            _packvm_disabled = packvm_disabled
            _native_pack_key_ceremony = bound_key_ceremony
            _native_pack_owner_binding = bound_native_owner
            _native_pack_owner_composed = True
            _native_first_setup = native_first_setup
            _native_setup_denial_binding = native_setup_denial_binding
            _host_contract_snapshot = bound_host_contract
            _instance_web_mounts = bound_web_mounts
            _runtime_refresh = (
                staticmethod(bound_runtime_refresh) if bound_runtime_refresh is not None else None
            )
            _panel_refresh_lock = bound_panel_refresh_lock
            _workspace_binding_resolver = (
                staticmethod(bound_workspace_binding_resolver)
                if bound_workspace_binding_resolver is not None
                else None
            )

            def _setup_install_pack(self, body: dict[str, object]) -> dict[str, object]:
                from .bootstrap.profile_capture import profile_capture_scope

                with profile_capture_scope():
                    return super()._setup_install_pack(body)

            def _refresh_setup_runtime_after_response(
                self,
                result: Mapping[str, object],
            ) -> None:
                """Request a cold Host recapture after flushing activation success.

                A setup handler serves the HostProfileControl capture.  Once
                activation commits, that capture is intentionally stale and
                must not be replaced in-process from a mutable contract path.
                The Launcher publishes the matching active contract before it
                restarts the Host, which then captures one coherent pair.
                """

                if result.get("state") != "active" and not (
                    result.get("state") == "activation_committed"
                    and result.get("restart_required") is True
                ):
                    return
                from .restart_control import request_kernel_restart

                request_kernel_restart()

            @staticmethod
            def _fixed_web_mounts() -> tuple[WebMountEntry, ...]:
                if bound_web_mounts is not None:
                    return bound_web_mounts
                return WebMountMixin._fixed_web_mounts()

            @staticmethod
            def _native_pack_trust_store() -> Path | None:
                return (
                    bound_native_owner.trust_store_path
                    if bound_native_owner is not None else None
                )

        BoundPackAPIHandler.__name__ = "PackAPIHandlerV4Instance"
        return BoundPackAPIHandler

    def setup(self) -> None:
        super().setup()
        # A stalled client must not pin a worker thread forever; bound each
        # socket operation while leaving handler deadlines intact.
        self.connection.settimeout(_REQUEST_SOCKET_TIMEOUT_SECONDS)

    def handle_one_request(self) -> None:
        """Keep one parsed request in one coherent Host contract generation."""

        with ExitStack() as context:
            self._request_contract_context = context
            try:
                super().handle_one_request()
            finally:
                self._request_contract_context = None

    def parse_request(self) -> bool:
        """Acquire current server bindings after parsing, before authorization."""

        if not super().parse_request():
            return False
        source = self._request_snapshot_source
        if source is not None:
            try:
                current = source()
            except Exception:
                current = None
            if (
                current is None
                or not isinstance(current, type)
                or not issubclass(current, PackAPIHandler)
                or self._request_snapshot_owner is None
                or current._request_snapshot_owner is not self._request_snapshot_owner
                or current._request_snapshot_generation
                != self._request_snapshot_generation
            ):
                self._reset_request_state()
                self.close_connection = True
                self._send_response(
                    APIResponse(False, error="Captured runtime is unavailable"), 503
                )
                return False
            # Class methods and web-mount closures must move with the capture.
            # Both classes have the same factory-defined layout. This occurs
            # exactly once, before any auth or dispatch for this request.
            self.__class__ = current
        snapshot = self._host_contract_snapshot
        if snapshot is not None:
            from .host_contract import bind_host_contract

            context = self._request_contract_context
            if context is None:
                raise RuntimeError("request Host contract scope is unavailable")
            context.enter_context(bind_host_contract(snapshot))
        return True

    def log_message(self, format: str, *args: object) -> None:
        """Write request logs after removing bootstrap query material."""

        sanitized = tuple(self._redact_log_value(value) for value in args)
        try:
            message = format % sanitized if sanitized else format
        except (TypeError, ValueError):
            message = " ".join(sanitized) if sanitized else format
        logger.info("API: %s", message)

    def _check_auth(self, method: str, path: str) -> bool:
        authenticated = AuthGateMixin._check_auth(self, method, path)
        if not authenticated:
            return False
        panel_session = self._panel_session
        session_id = panel_session.get("session_id") if panel_session else None
        guard = self._contract_replay_guard
        if isinstance(session_id, str) and guard is not None:
            guard.renew_session(
                session_id,
                session_ttl_seconds=self._panel_session_ttl_seconds(panel_session),
            )
        request_scope = (
            panel_session.get("request_scope") if panel_session else None
        )
        if (
            isinstance(request_scope, str)
            and request_scope
            and not self._presenter_scope_request_allowed(method, path)
        ):
            return False
        return True

    def _presenter_scope_request_allowed(self, method: str, path: str) -> bool:
        """Confine a presenter-scoped session to its approval surface.

        Static mounts stay readable so the dedicated approval window can
        render its own shell.  Contract requests pass through here and are
        pinned to the exact approval operation and request id at dispatch;
        every other authenticated route denies.
        """

        if is_contract_route_path(path):
            return True
        return (
            method.upper() == "GET" and self._match_web_mount(path) is not None
        )

    @staticmethod
    def _redact_log_value(value: object) -> str:
        return re.sub(
            r"([?&](?:token|code)=)[^&\s\"]+",
            r"\1[REDACTED]",
            "" if value is None else str(value),
            flags=re.IGNORECASE,
        )

    @staticmethod
    def _is_loopback_client(client_address: object) -> bool:
        if not isinstance(client_address, tuple) or not client_address:
            return False
        return str(client_address[0]).lower() in _LOOPBACK_HOSTS | {"::ffff:127.0.0.1"}

    def _reset_request_state(self) -> None:
        self._request_auth_mode = None
        self._panel_session = None
        self._panel_session_cookie = None
        self._raw_body_bytes = b""

    @classmethod
    def _get_cors_origin(cls, request_origin: str) -> str:
        """Allow only the exact local runtime origin."""

        allowed = {
            f"http://127.0.0.1:{cls._runtime_port}",
            f"http://localhost:{cls._runtime_port}",
        }
        return request_origin if request_origin in allowed else ""

    @staticmethod
    def _retired_api_path(path: str) -> bool:
        parts = path.strip("/").split("/")
        return len(parts) >= 2 and parts[0] == "api" and parts[1] in _RETIRED_API_ROOTS

    def _send_retired_api(self, path: str) -> None:
        self._send_response(
            APIResponse(
                False,
                data={
                    "api_version": "io.tobkiri.pack-api.v4",
                    "state": "legacy_api_retired",
                    "retired_route": path,
                    "write_set": [],
                },
                error="Legacy API route is retired; use an exact Pack v4 operation",
            ),
            410,
        )

    def _send_not_found(self) -> None:
        self._send_response(APIResponse(False, error="Not found"), 404)

    def _handle_packvm_acceptance(self, method: str, path: str) -> bool:
        """Run one authenticated, non-publishable native PackVM QA scenario."""

        acceptance_path = "/api/internal/packvm-acceptance/run"
        if path != acceptance_path:
            return False
        session = self._dispatch_session
        if (
            method != "POST"
            or self._packvm_disabled
            or session is None
            or getattr(
                getattr(session, "broker", None), "acceptance_receipts_enabled", False
            ) is not True
        ):
            self._discard_request_body()
            self._send_not_found()
            return True
        if not self._check_auth("POST", path):
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return True
        body = self._parse_object_body()
        if body is None:
            return True
        if set(body) != {"scenario", "nonce"}:
            self._send_response(APIResponse(False, error="Invalid request"), 400)
            return True
        scenario = body.get("scenario")
        nonce = body.get("nonce")
        panel_session = self._panel_session or {}
        session_id = panel_session.get("session_id")
        if not (
            isinstance(scenario, str)
            and isinstance(nonce, str)
            and isinstance(session_id, str)
        ):
            self._send_response(APIResponse(False, error="Invalid request"), 400)
            return True
        if not isinstance(session, PackVMAcceptanceSession):
            self._send_response(
                APIResponse(False, error="PackVM acceptance evidence is unavailable"),
                503,
            )
            return True
        try:
            from tobkiri_host.acceptance_receipts import acceptance_receipt_mapping

            receipt = session.run_packvm_acceptance(
                scenario,
                nonce,
                session_id=session_id,
            )
            result = acceptance_receipt_mapping(receipt)
        except Exception as error:
            logger.warning("PackVM acceptance scenario failed closed", exc_info=error)
            self._send_response(
                APIResponse(False, error="PackVM acceptance evidence is unavailable"),
                503,
            )
            return True
        self._send_response(APIResponse(True, data=dict(result)))
        return True

    def _refresh_setup_runtime_after_response(
        self,
        result: Mapping[str, object],
    ) -> None:
        """No-op unless a canonical server handler binds runtime recapture."""

        del result

    def _send_contract_error(self, error: HTTPContractRouteError) -> None:
        self._send_response(
            APIResponse(
                False,
                data={"state": "contract_dispatch_denied", "code": error.code},
                error=str(error),
            ),
            error.status,
        )

    def _handle_contract_request(self, method: str) -> bool:
        """Dispatch one contract request with one explicit capture scope."""

        from .bootstrap.profile_capture import profile_capture_scope
        from .provider_prepare_native_v4 import bind_provider_prepare_http_scope

        with profile_capture_scope():
            instance = self._current_native_provider_prepare_instance()
            if instance is None:
                return self._handle_contract_request_scoped(method)

            def check() -> None:
                if self._current_native_provider_prepare_instance() != instance:
                    raise PermissionError("Provider preparation HTTP capture changed")

            with bind_provider_prepare_http_scope(instance, check):
                return self._handle_contract_request_scoped(method)

    def _current_native_provider_prepare_instance(self) -> str | None:
        """Return the nonce of the still-published original HTTP handler."""
        source = self._request_snapshot_source
        instance = getattr(self._request_snapshot_owner, "_native_provider_prepare_instance", None)
        if not isinstance(instance, str) or source is None or source() is not type(self):
            return None
        return instance

    def _handle_contract_request_scoped(self, method: str) -> bool:
        """Resolve, authenticate, and dispatch one exact frontend operation."""

        if not is_contract_route_path(urlparse(self.path).path):
            return False
        try:
            resolved = resolve_contract_route(
                self, method, self.path, path_alias=bundled_calendar_contract_alias,
            )
        except HTTPContractRouteError as error:
            self._discard_request_body()
            self._send_contract_error(error)
            return True
        if resolved is None:  # pragma: no cover - prefix was checked above
            return False
        route_binding = self._contract_routes.get((resolved.method, resolved.path))
        if route_binding is None:
            self._discard_request_body()
            self._send_contract_error(
                HTTPContractRouteError(
                    "CONTRACT_OPERATION_UNKNOWN",
                    "Unknown frontend contract operation",
                    404,
                )
            )
            return True
        if not self._check_auth(method, urlparse(self.path).path):
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return True
        panel_session = self._panel_session
        raw_session_id = panel_session.get("session_id") if panel_session else None
        session_id: str | None = raw_session_id if isinstance(raw_session_id, str) else None
        session_ttl_seconds = self._panel_session_ttl_seconds(panel_session)
        raw_scope = panel_session.get("request_scope") if panel_session else None
        request_scope = raw_scope if isinstance(raw_scope, str) else ""
        request_id = self.headers.get("X-Tobkiri-Request-ID", "").strip().lower()
        replay_guard = self._contract_replay_guard
        if (
            not isinstance(session_id, str)
            or replay_guard is None
            or not replay_guard.valid(session_id, request_id)
        ):
            self._discard_request_body()
            self._send_response(
                APIResponse(
                    False,
                    data={
                        "state": "contract_dispatch_denied",
                        "code": "invalid_request_identity",
                    },
                    error="Canonical request identity is missing or invalid",
                ),
                409,
            )
            return True
        session = self._dispatch_session
        if session is None:
            self._discard_request_body()
            self._send_response(
                APIResponse(False, error="Captured v4 dispatch session is unavailable"),
                503,
            )
            return True
        is_read = method.upper() == "GET"
        if is_read:
            self._discard_request_body()
            body = {}
        else:
            body = self._parse_object_body()
            if body is None:
                return True
        if any(
            key in supplied and supplied[key] != expected
            for key, expected in resolved.path_parameters.items()
            for supplied in (resolved.query, body)
        ):
            self._send_contract_error(
                HTTPContractRouteError(
                    "CONTRACT_PATH_PARAMETER_CONFLICT",
                    "Contract path parameter conflicts with the request payload",
                    400,
                )
            )
            return True
        if is_read:
            payload: dict[str, object] = {**resolved.query, **resolved.path_parameters}
            target = route_binding.targets[0] if len(route_binding.targets) == 1 else None
        else:
            if len(route_binding.targets) == 1:
                payload = {**resolved.query, **body, **resolved.path_parameters}
                target = route_binding.targets[0]
            else:
                presentation = self._application_presentation
                decoded = (
                    presentation.decode_request(
                        route_binding,
                        body=body,
                        query=resolved.query,
                        session=session,
                        snapshot=self._capability_snapshot(route_binding),
                    )
                    if presentation is not None
                    else None
                )
                if decoded is None:
                    target = None
                    payload = {}
                else:
                    target = decoded.target
                    payload = dict(decoded.payload)
        if target is None:
            self._send_response(
                APIResponse(
                    False,
                    data={
                        "state": "contract_dispatch_denied",
                        "code": "unselected_contract_contribution",
                    },
                    error="Contract contribution is not selected",
                ),
                404,
            )
            return True
        if set(payload) - target.allowed_payload_keys:
            self._send_response(
                APIResponse(
                    False,
                    data={
                        "state": "contract_dispatch_denied",
                        "code": "invalid_contract_payload",
                    },
                    error="Contract payload contains unknown fields",
                ),
                400,
            )
            return True
        if request_scope and (
            target.contract_id != _PRESENTER_SCOPED_CONTRACT_ID
            or target.operation_id not in _PRESENTER_SCOPED_OPERATIONS
            or payload.get("request_id") != request_scope
        ):
            # A presenter-scoped session may present only the one interactive
            # approval request its grant was issued for; every other
            # operation and every other request id denies.
            self._send_response(
                APIResponse(
                    False,
                    data={
                        "state": "contract_dispatch_denied",
                        "code": "session_request_scope",
                    },
                    error="Panel session is scoped to one approval request",
                ),
                403,
            )
            return True
        model_save_request = (
            MappingProxyType(dict(payload)) if is_model_settings_save(route_binding) else None
        )
        preferences_request = (
            MappingProxyType(deepcopy(payload))
            if is_ui_preferences_write(route_binding)
            else None
        )
        model_state_method = model_state_route_method(route_binding)
        model_state_request = (
            MappingProxyType(dict(payload)) if model_state_method is not None else None
        )
        try:
            presentation = self._application_presentation
            if presentation is not None:
                payload = dict(
                    presentation.normalize_payload(
                        target,
                        payload,
                        session=session,
                        workspace_binding_resolver=self._workspace_binding_resolver,
                    )
                )
        except (OSError, ValueError) as error:
            logger.warning("Contract payload normalization failed", exc_info=error)
            self._send_response(
                APIResponse(
                    False,
                    data={
                        "state": "contract_dispatch_denied",
                        "code": "invalid_contract_payload",
                    },
                    error="Contract payload is invalid",
                ),
                400,
            )
            return True
        normalized_model_save_payload = (
            MappingProxyType(deepcopy(payload)) if model_save_request is not None else None
        )
        normalized_preferences_payload = (
            MappingProxyType(deepcopy(payload))
            if preferences_request is not None
            else None
        )
        normalized_model_state_payload = (
            MappingProxyType(deepcopy(payload))
            if model_state_request is not None else None
        )
        normalized_conversation_title_payload = (
            MappingProxyType(deepcopy(payload))
            if is_conversation_title_route(route_binding) else None
        )
        payload["_session_id"] = session_id
        operation_record: Mapping[str, Any] | None = None
        operation_journal = self._operation_journal
        if method.upper() == "GET" and operation_journal is not None:
            try:
                operation_journal.renew_session(
                    session_id,
                    expires_at=time.time() + session_ttl_seconds,
                )
            except ControlReconciliationCapacityError:
                pass
            except (ControlReconciliationUnavailableError, ControlReconciliationError):
                pass
        if method.upper() == "GET":
            try:
                fresh_get = replay_guard.consume(
                    session_id,
                    request_id,
                    session_ttl_seconds=session_ttl_seconds,
                )
            except _RequestReplayCapacityError:
                self._send_replay_capacity_error()
                return True
            if not fresh_get:
                self._send_response(
                    APIResponse(False, error="Canonical request identity is replayed"),
                    409,
                )
                return True
        else:
            if operation_journal is None:
                self._send_response(
                    APIResponse(False, error="Control operation journal is unavailable"),
                    503,
                )
                return True
            try:
                request_digest = digest_record(
                    {
                        "method": resolved.method,
                        "path": resolved.path,
                        "contract_id": target.contract_id,
                        "operation_id": target.operation_id,
                        "payload": payload,
                    },
                    value_paths=(("payload",),),
                )
            except ValueError:
                self._send_response(
                    APIResponse(False, error="Contract payload is invalid"), 400,
                )
                return True
            try:
                operation_record = operation_journal.lookup_operation(
                    request_id=request_id,
                    session_id=session_id,
                    operation_id=target.operation_id,
                    contract_id=target.contract_id,
                    request_digest=request_digest,
                )
            except ControlReconciliationConflictError:
                self._send_response(
                    APIResponse(
                        False,
                        data={
                            "state": "contract_dispatch_denied",
                            "code": "operation_reconciliation_mismatch",
                        },
                        error="Control operation conflicts with durable state",
                    ),
                    409,
                )
                return True
            except (ControlReconciliationUnavailableError, ControlReconciliationError):
                self._send_response(
                    APIResponse(
                        False,
                        data={
                            "state": "contract_dispatch_denied",
                            "code": "operation_reconciliation_unavailable",
                        },
                        error="Control operation reconciliation is unavailable",
                    ),
                    503,
                )
                return True
            if operation_record is not None:
                state = str(operation_record["state"])
                prior_result = operation_record.get("result")
                if state in {"succeeded", "failed"} and isinstance(prior_result, Mapping):
                    self._send_contract_outcome(
                        route_binding, prior_result, owner_error=True
                    )
                    return True
            try:
                # Only an exact durable terminal result may bypass freshness.
                # Unknown and pending requests must prove the capture current
                # before any replay admission, renewal, or journal write.
                session.assert_current()
            except (
                HostCoreError,
                KeyError,
                OSError,
                RuntimeError,
                ValueError,
            ) as error:
                public_result = _public_error_result(
                    _exception_error_code(error), error=error
                )
                self._send_contract_outcome(
                    route_binding, public_result, owner_error=True
                )
                if public_result["code"] == HTTPRuntimeErrorCode.UNAPPROVED.value:
                    self._defer_response_log(
                        logger,
                        logging.INFO,
                        "Contract dispatch denied for %s/%s: %s",
                        target.contract_id,
                        target.operation_id,
                        public_result["code"],
                    )
                else:
                    self._defer_response_log(
                        logger,
                        logging.WARNING,
                        "Contract dispatch failed for %s/%s",
                        target.contract_id,
                        target.operation_id,
                        exc_info=error,
                    )
                return True
            if operation_record is not None:
                self._send_response(
                    APIResponse(
                        str(operation_record["state"]) == "pending",
                        data=dict(operation_record),
                    ),
                    200 if str(operation_record["state"]) == "pending" else 409,
                )
                return True
            replay_capacity_exhausted = False
            try:
                fresh = replay_guard.consume(
                    session_id,
                    request_id,
                    session_ttl_seconds=session_ttl_seconds,
                )
            except _RequestReplayCapacityError:
                fresh = False
                replay_capacity_exhausted = True
            if not fresh:
                if replay_capacity_exhausted:
                    self._send_replay_capacity_error()
                else:
                    self._send_response(
                        APIResponse(
                            False,
                            error="Canonical request identity is replayed",
                        ),
                        409,
                    )
                return True
            try:
                operation_journal.renew_session(
                    session_id,
                    expires_at=time.time() + session_ttl_seconds,
                )
                operation_record, created = operation_journal.begin_operation(
                    request_id=request_id,
                    session_id=session_id,
                    operation_id=target.operation_id,
                    contract_id=target.contract_id,
                    request_digest=request_digest,
                    session_expires_at=time.time() + session_ttl_seconds,
                )
            except ControlReconciliationCapacityError:
                self._send_reconciliation_capacity_error()
                return True
            except ControlReconciliationConflictError:
                self._send_response(
                    APIResponse(
                        False,
                        data={
                            "state": "contract_dispatch_denied",
                            "code": "operation_reconciliation_mismatch",
                        },
                        error="Control operation conflicts with durable state",
                    ),
                    409,
                )
                return True
            except (ControlReconciliationUnavailableError, ControlReconciliationError):
                self._send_response(
                    APIResponse(
                        False,
                        data={
                            "state": "contract_dispatch_denied",
                            "code": "operation_reconciliation_unavailable",
                        },
                        error="Control operation reconciliation is unavailable",
                    ),
                    503,
                )
                return True
            if not created:
                state = str(operation_record["state"])
                prior_result = operation_record.get("result")
                if state in {"succeeded", "failed"} and isinstance(prior_result, Mapping):
                    self._send_contract_outcome(
                        route_binding, prior_result, owner_error=True
                    )
                else:
                    self._send_response(
                        APIResponse(state == "pending", data=dict(operation_record)),
                        200 if state == "pending" else 409,
                    )
                return True
        model_save_scope: ModelSaveHTTPScope | None = None
        preferences_scope: UiPreferencesHTTPScope | None = None
        ui_preferences_context: AbstractContextManager[None] = nullcontext()
        model_state_scope: UiModelStateHTTPScope | None = None
        conversation_read_scope: ConversationReadHTTPScope | None = None
        conversation_title_scope: ConversationTitleHTTPScope | None = None
        ui_model_state_context: AbstractContextManager[None] = nullcontext()
        finishing_native_publication = False
        try:
            session.assert_current()
            model_settings_scope: AbstractContextManager[None] = nullcontext()
            model_settings_read = is_model_settings_read(route_binding)
            if model_settings_read or model_save_request is not None:
                instance = self._current_native_provider_prepare_instance()

                def check_model_settings_capture() -> None:
                    if (
                        instance is None
                        or self._current_native_provider_prepare_instance() != instance
                    ):
                        raise PermissionError("Model Settings HTTP capture changed")

                if model_settings_read:
                    model_settings_scope = bind_model_settings_http_scope(
                        ModelSettingsHTTPScope(
                            session_id, session, instance, check_model_settings_capture,
                        ),
                    )
                elif (
                    instance is not None
                    and operation_record is not None
                    and model_save_request is not None
                    and normalized_model_save_payload is not None
                ):
                    model_save_scope = ModelSaveHTTPScope(
                        session_id, session, instance, check_model_settings_capture,
                        model_save_request, normalized_model_save_payload,
                    )
                    model_settings_scope = bind_model_save_http_scope(model_save_scope)
            if (
                model_state_method is not None
                and model_state_request is not None
                and normalized_model_state_payload is not None
            ):
                ui_state_instance = self._current_native_provider_prepare_instance()
                if ui_state_instance is not None:
                    def check_model_state_capture() -> None:
                        session.assert_current()
                        if (
                            self._current_native_provider_prepare_instance()
                            != ui_state_instance
                        ):
                            raise PermissionError("UI Model State HTTP capture changed")

                    model_state_scope = UiModelStateHTTPScope(
                        session_id,
                        session,
                        ui_state_instance,
                        check_model_state_capture,
                        model_state_method,
                        model_state_request,
                        normalized_model_state_payload,
                    )
                    ui_model_state_context = bind_ui_model_state_http_scope(
                        model_state_scope,
                    )
            if (
                operation_record is not None
                and preferences_request is not None
                and normalized_preferences_payload is not None
            ):
                preferences_instance = self._current_native_provider_prepare_instance()
                if preferences_instance is not None:
                    def check_preferences_capture() -> None:
                        session.assert_current()
                        if (
                            self._current_native_provider_prepare_instance()
                            != preferences_instance
                        ):
                            raise PermissionError("UI preferences HTTP capture changed")

                    preferences_scope = UiPreferencesHTTPScope(
                        session_id,
                        session,
                        preferences_instance,
                        check_preferences_capture,
                        preferences_request,
                        normalized_preferences_payload,
                    )
                    ui_preferences_context = bind_ui_preferences_http_scope(
                        preferences_scope,
                    )
            settings_view_scope: UiSettingsViewHTTPScope | None = None
            settings_view_role = is_ui_settings_view(route_binding)
            if settings_view_role is not None:
                settings_view_instance = self._current_native_provider_prepare_instance()
                if settings_view_instance is not None:
                    def check_settings_view_capture() -> None:
                        session.assert_current()
                        if (
                            self._current_native_provider_prepare_instance()
                            != settings_view_instance
                        ):
                            raise PermissionError("UI settings view HTTP capture changed")

                    settings_view_scope = UiSettingsViewHTTPScope(
                        session_id, session, settings_view_instance,
                        check_settings_view_capture, settings_view_role,
                    )
            conversation_read = conversation_presentation_route(route_binding)
            if self._application_presentation is not None and conversation_read is not None:
                conversation_instance = self._current_native_provider_prepare_instance()
                if conversation_instance is not None:
                    def check_conversation_capture() -> None:
                        session.assert_current()
                        if (
                            self._current_native_provider_prepare_instance()
                            != conversation_instance
                        ):
                            raise PermissionError("Conversation read HTTP capture changed")

                    conversation_read_scope = ConversationReadHTTPScope(
                        conversation_read, check_conversation_capture,
                    )
            if (
                operation_record is not None
                and normalized_conversation_title_payload is not None
            ):
                title_instance = self._current_native_provider_prepare_instance()
                if title_instance is not None:
                    def check_title_capture() -> None:
                        session.assert_current()
                        if (
                            self._current_native_provider_prepare_instance()
                            != title_instance
                        ):
                            raise PermissionError(
                                "Conversation title HTTP capture changed",
                            )

                    conversation_title_scope = ConversationTitleHTTPScope(
                        session_id, session, title_instance, check_title_capture,
                        normalized_conversation_title_payload,
                    )
            with (
                bind_conversation_title_http_scope(conversation_title_scope),
                model_settings_scope,
                ui_preferences_context,
                ui_model_state_context,
                bind_ui_settings_view_http_scope(settings_view_scope),
                bind_conversation_read_http_scope(conversation_read_scope),
            ):
                result = session.invoke(
                    target.contract_id,
                    target.operation_id,
                    payload,
                )
            if result.get("code") == HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value:
                # No-start proof is emitted only from the owner exception
                # path. A provider-controlled result cannot mint this proof.
                result = _public_error_result(HTTPRuntimeErrorCode.API_FAILURE)
            safe_result = self._safe_contract_result(result)
            if operation_journal is not None and operation_record is not None:
                finishing_native_publication = (
                    (conversation_title_scope is not None
                     and conversation_title_scope.publication_was_possible())
                    or (model_save_scope is not None
                     and model_save_scope.publication_was_possible())
                    or (preferences_scope is not None
                        and preferences_scope.publication_was_possible())
                    or (model_state_scope is not None
                        and model_state_scope.publication_was_possible())
                )
                operation_journal.finish_operation(
                    request_id,
                    session_id=session_id,
                    state=("failed" if safe_result.get("state") == "error" else "succeeded"),
                    result=safe_result,
                    record_refs=_result_record_refs(safe_result),
                    safe_error_code=(
                        str(safe_result.get("code"))
                        if safe_result.get("state") == "error"
                        else None
                    ),
                )
        except (
            HostCoreError,
            KeyError,
            OSError,
            RuntimeError,
            TypeError,
            ValueError,
        ) as error:
            native_publication_possible = (
                (conversation_title_scope is not None
                 and conversation_title_scope.publication_was_possible()
                 and not conversation_title_scope.replacement_reported(error))
                or (model_save_scope is not None
                 and model_save_scope.publication_was_possible())
                or (preferences_scope is not None
                    and preferences_scope.publication_was_possible())
                or (model_state_scope is not None
                    and model_state_scope.publication_was_possible()
                    and not model_state_scope.recovered_rejection(error=error))
            )
            if isinstance(error, TypeError) and not native_publication_possible:
                raise
            if finishing_native_publication and operation_journal is not None:
                # The journal may have committed before reporting an error.
                try:
                    durable = operation_journal.operation_status(
                        request_id, session_id=session_id,
                    )
                except ControlReconciliationError:
                    durable = None
                if (
                    durable is not None
                    and durable["state"] == "succeeded"
                    and isinstance(durable["result"], Mapping)
                ):
                    self._send_contract_outcome(
                        route_binding, durable["result"], owner_error=True,
                    )
                    return True
            public_result = _public_error_result(
                _exception_error_code(error), error=error
            )
            if public_result["code"] == HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value:
                # This ID is the immutable authenticated HTTP request, not the
                # caller's turn ID. Its journal can prove a lost refusal reply.
                if (
                    target.contract_id == "tobkiri.action.turn.saved.v1"
                    and target.operation_id == "rumi_turn_runtime_pack.turn-saved"
                ):
                    public_result["request_id"] = request_id
                else:
                    public_result = _public_error_result(HTTPRuntimeErrorCode.API_FAILURE)
            journal_error: BaseException | None = None
            uncertain_effect = (
                isinstance(error, AmbiguousEffectError) or native_publication_possible
            )
            if operation_journal is not None and operation_record is not None:
                try:
                    operation_journal.finish_operation(
                        request_id,
                        session_id=session_id,
                        state="indeterminate" if uncertain_effect else "failed",
                        result=None if uncertain_effect else public_result,
                        safe_error_code=(
                            "AMBIGUOUS_EFFECT" if uncertain_effect else str(public_result["code"])
                        ),
                    )
                except ControlReconciliationError as reconciliation_error:
                    journal_error = reconciliation_error
                    public_result = _public_error_result(HTTPRuntimeErrorCode.API_FAILURE)
            if uncertain_effect:
                # The Provider may still commit after Broker cancellation.
                # Preserve an explicit non-retryable unknown outcome; the
                # authenticated caller can read this request's journal status.
                self._send_response(
                    APIResponse(
                        False,
                        data={
                            "state": "indeterminate",
                            "code": "operation_reconciliation_required",
                            "request_id": request_id,
                            "retryable": False,
                            "write_set": [],
                        },
                        error="Control operation outcome requires reconciliation",
                    ),
                    409,
                )
            else:
                self._send_contract_outcome(
                    route_binding, public_result, owner_error=True
                )
            # Write the bounded, sanitized response before diagnostic logging.
            # Logging a provider traceback can contend with suite-wide capture or
            # a slow sink and must never extend the frontend response deadline.
            if journal_error is not None:
                self._defer_response_log(
                    logger,
                    logging.WARNING,
                    "Contract rejection reconciliation failed for %s/%s",
                    target.contract_id,
                    target.operation_id,
                    exc_info=journal_error,
                )
            elif public_result["code"] == HTTPRuntimeErrorCode.UNAPPROVED.value:
                self._defer_response_log(
                    logger,
                    logging.INFO,
                    "Contract dispatch denied for %s/%s: %s",
                    target.contract_id,
                    target.operation_id,
                    public_result["code"],
                )
            else:
                self._defer_response_log(
                    logger,
                    logging.WARNING,
                    "Contract dispatch failed for %s/%s",
                    target.contract_id,
                    target.operation_id,
                    exc_info=error,
                )
            return True
        activation_response_sent = target.operation_id == "profile.change.activate"
        if activation_response_sent:
            # The exact result is already durable. A fresh production capture
            # can wait on activation locks or Launcher contract renewal; it
            # must not hold the activation response past the client deadline.
            self._send_contract_outcome(route_binding, safe_result)
        try:
            self._refresh_after_operation(target.operation_id, safe_result)
        except Exception as error:
            # Activation has already committed. A stale Host contract must not
            # change its durable outcome or cause the client to replay it.
            self._defer_response_log(
                logger,
                logging.WARNING,
                "Runtime capture refresh pending after %s/%s",
                target.contract_id,
                target.operation_id,
                exc_info=error,
            )
        if not activation_response_sent:
            self._send_contract_outcome(
                route_binding,
                safe_result,
                conversation_read_scope=conversation_read_scope,
            )
        return True

    @staticmethod
    def _panel_session_ttl_seconds(session: Mapping[str, object] | None) -> float:
        value = session.get("expires_in") if session else None
        if isinstance(value, (int, float)) and not isinstance(value, bool) and value > 0:
            return min(float(value), PanelAuthManager.DEFAULT_SESSION_TTL_SECONDS)
        return float(PanelAuthManager.DEFAULT_SESSION_TTL_SECONDS)

    def _send_replay_capacity_error(self) -> None:
        self._send_response(
            APIResponse(
                False,
                data={
                    "state": "contract_dispatch_denied",
                    "code": "request_replay_capacity_exhausted",
                },
                error="Request replay protection is temporarily unavailable",
            ),
            503,
        )

    def _send_reconciliation_capacity_error(self) -> None:
        self._send_response(
            APIResponse(
                False,
                data={
                    "state": "contract_dispatch_denied",
                    "code": "operation_reconciliation_capacity_exhausted",
                },
                error="Control operation reconciliation capacity is exhausted",
            ),
            503,
        )

    @staticmethod
    def _contract_result_status(result: Mapping[str, object]) -> int:
        """Map one public typed result to its semantic HTTP status."""

        if result.get("state") == "error":
            return _PUBLIC_ERROR_STATUS[_public_error_code(result.get("code"))]
        return 200

    @staticmethod
    def _safe_contract_result(
        result: Mapping[str, object], *, owner_error: bool = False
    ) -> dict[str, object]:
        """Sanitize failures, retaining owner counters only at trusted call sites.

        ``owner_error`` is used only for Host exception output and exact
        terminal results already read from the authenticated operation journal.
        Ordinary Provider outcomes are sanitized before they enter that journal.
        """

        if result.get("state") == "error":
            code = _public_error_code(result.get("code"))
            if code == PACKVM_HOST_CAPACITY_INSUFFICIENT and not owner_error:
                code = HTTPRuntimeErrorCode.API_FAILURE
            safe = _public_error_result(code)
            if safe["code"] == PACKVM_HOST_CAPACITY_INSUFFICIENT and owner_error:
                safe.update(
                    bounded_capacity_details(
                        {
                            key: result[key]
                            for key in ("required_bytes", "available_bytes")
                            if key in result
                        }
                    )
                )
            request_id = result.get("request_id")
            if (
                safe["code"] == HTTPRuntimeErrorCode.SAVED_TURN_NOT_STARTED.value
                and isinstance(request_id, str)
                and _RequestReplayGuard._REQUEST_ID.fullmatch(request_id)
            ):
                safe["request_id"] = request_id
            return safe
        return dict(result)

    def _send_contract_outcome(
        self,
        binding: HTTPContractBinding,
        result: Mapping[str, object],
        *,
        owner_error: bool = False,
        conversation_read_scope: ConversationReadHTTPScope | None = None,
    ) -> None:
        """Send initial and replayed terminal outcomes through one mapping."""

        safe_result = self._safe_contract_result(result, owner_error=owner_error)
        status = self._contract_result_status(safe_result)
        if status != 200:
            # Typed error results already carry the bounded public shape.
            # Application presentations project successful payloads and must
            # never run over a sanitized error result.
            self._send_response(
                APIResponse(
                    False,
                    data=safe_result,
                    error=_PUBLIC_ERROR_MESSAGES[str(safe_result["code"])],
                ),
                status,
            )
            return
        try:
            native_presentation = (
                conversation_read_scope.for_successful_result(safe_result)
                if conversation_read_scope is not None else None
            )
            presented = (
                native_presentation if native_presentation is not None
                else self._present_contract_result(binding, safe_result)
            )
        except (
            HostCoreError,
            KeyError,
            OSError,
            RuntimeError,
            TypeError,
            ValueError,
        ) as error:
            # A projection that rejects a success-typed owner result must
            # degrade to the bounded public error envelope like every other
            # dispatch failure. Letting it escape drops the client response
            # and surfaces a traceback in the request handler.
            #
            # The projection runs over an owner-produced result, not client
            # input: a malformed success outcome is an upstream failure, so a
            # bare INVALID_REQUEST classification is promoted to API_FAILURE.
            public_code = _exception_error_code(error)
            if public_code == HTTPRuntimeErrorCode.INVALID_REQUEST.value:
                public_code = HTTPRuntimeErrorCode.API_FAILURE.value
            public_result = _public_error_result(public_code, error=error)
            self._send_response(
                APIResponse(
                    False,
                    data=public_result,
                    error=_PUBLIC_ERROR_MESSAGES[str(public_result["code"])],
                ),
                self._contract_result_status(public_result),
            )
            self._defer_response_log(
                logger,
                logging.WARNING,
                "Contract result presentation failed for %s %s",
                binding.method,
                binding.path,
                exc_info=error,
            )
            return
        self._send_response(APIResponse(True, data=presented), status)

    def _handle_packvm_lifecycle(self, method: str, path: str) -> bool:
        """Serve the finite authenticated v4 PackVM lifecycle contract."""

        prefix = "/api/v4/packvm/"
        if not path.startswith(prefix):
            return False
        operation = path.removeprefix(prefix)
        allowed = {
            ("POST", "prepare"),
            ("POST", "consent"),
            ("POST", "provision"),
            ("GET", "doctor"),
            ("GET", "progress"),
            ("POST", "cancel"),
            ("POST", "stop"),
            ("POST", "cleanup"),
        }
        if (method, operation) not in allowed:
            self._discard_request_body()
            self._send_not_found()
            return True
        if not self._check_auth(method, path):
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return True
        panel_session = self._panel_session
        raw_packvm_session_id = panel_session.get("session_id") if panel_session else None
        packvm_session_id: str | None = (
            raw_packvm_session_id if isinstance(raw_packvm_session_id, str) else None
        )
        if method == "POST":
            request_id = self.headers.get("X-Tobkiri-Request-ID", "").strip().lower()
            guard = self._contract_replay_guard
            try:
                fresh_request = bool(
                    packvm_session_id is not None
                    and guard is not None
                    and guard.consume(
                        packvm_session_id,
                        request_id,
                        session_ttl_seconds=self._panel_session_ttl_seconds(panel_session),
                    )
                )
            except _RequestReplayCapacityError:
                self._discard_request_body()
                self._send_replay_capacity_error()
                return True
            if not fresh_request:
                self._discard_request_body()
                self._send_response(
                    APIResponse(False, error="Canonical request identity is missing or replayed"),
                    409,
                )
                return True
            payload = self._parse_object_body()
            if payload is None:
                return True
        else:
            self._discard_request_body()
            payload = {}
        lifecycle = self._packvm_lifecycle
        if lifecycle is None:
            self._send_response(
                APIResponse(False, error="PackVM lifecycle is unavailable"), 503
            )
            return True
        refresh_after_response = False
        try:
            if operation == "prepare":
                if payload:
                    raise ValueError("PackVM prepare payload must be empty")
                result = lifecycle.prepare(session_id=packvm_session_id)
            elif operation == "consent":
                result = lifecycle.consent(payload, session_id=packvm_session_id)
            elif operation == "provision":
                result = lifecycle.provision(payload, session_id=packvm_session_id)
            elif operation == "doctor":
                result = lifecycle.doctor()
            elif operation == "progress":
                operation_values = parse_qs(urlparse(self.path).query).get("operation_id", [])
                if len(operation_values) != 1:
                    raise ValueError("PackVM progress requires one operation_id")
                result = lifecycle.progress(operation_values[0], session_id=packvm_session_id)
            elif operation == "cancel":
                result = lifecycle.cancel(payload, session_id=packvm_session_id)
            elif operation == "stop":
                result = lifecycle.stop(payload)
                refresh_after_response = self._runtime_refresh is not None
            else:
                result = lifecycle.cleanup(payload, session_id=packvm_session_id)
            if (
                operation == "doctor"
                and result.get("ready") is True
                and self._runtime_refresh is not None
            ):
                refresh_after_response = True
            elif (
                operation == "progress"
                and result.get("state") == "succeeded"
                and (
                    result.get("operation_kind") == "cleanup"
                    or (
                        result.get("operation_kind") == "provision"
                        and isinstance(doctor := result.get("doctor"), dict)
                        and doctor.get("ready") is True
                    )
                )
                and self._runtime_refresh is not None
            ):
                refresh_after_response = True
        except (OSError, RuntimeError, ValueError) as error:
            public_result = _public_error_result(
                _exception_error_code(error), error=error
            )
            logger.warning(
                "PackVM lifecycle operation failed: %s",
                operation,
                exc_info=error,
            )
            self._send_response(
                APIResponse(
                    False,
                    data=public_result,
                    error=_PUBLIC_ERROR_MESSAGES[str(public_result["code"])],
                ),
                _PUBLIC_ERROR_STATUS[str(public_result["code"])],
            )
            return True
        self._send_response(APIResponse(True, data=dict(result)))
        if refresh_after_response:
            refresh = self._runtime_refresh

            def refresh_after_committed_result() -> None:
                if refresh is None:
                    return
                try:
                    refresh(None)
                except Exception:
                    # The lifecycle response is already committed. A refresh
                    # failure must not turn a successful, audited operation
                    # into an HTTP timeout or an unhandled daemon-thread
                    # exception.
                    logger.warning(
                        "PackVM lifecycle runtime refresh failed",
                        exc_info=True,
                    )

            threading.Thread(
                target=refresh_after_committed_result,
                name="packvm-lifecycle-runtime-refresh",
                daemon=True,
            ).start()
        return True

    def _refresh_after_operation(
        self,
        operation_id: str,
        result: Mapping[str, Any],
    ) -> None:
        """Publish a fresh runtime capture after an activation boundary."""

        refresh = self._runtime_refresh
        if operation_id == "profile.change.activate" and (
            result.get("state") != "active" or not result.get("activation_id")
        ):
            return
        if operation_id in {"pack.enable", "pack.disable"}:
            # These operations commit a new execution identity. Only the
            # Launcher can publish its matching Host contract. Answer the
            # durable operation first; the authenticated panel bootstrap
            # recaptures after Launcher renewal publishes that contract.
            return
        if refresh is not None and operation_id in {
            "approval.revoke",
            "profile.change.activate",
            "runtime.restart",
        }:
            refresh(None)

    def _capability_snapshot(
        self,
        binding: HTTPContractBinding,
        catalog: Mapping[str, object] | None = None,
    ) -> HTTPCapabilitySnapshot:
        """Capture the exact targets and hash used by selection and presentation."""

        session = self._dispatch_session
        if session is None:
            return HTTPCapabilitySnapshot(
                catalog_hash=canonical_digest(
                    {
                        "profile_id": "",
                        "profile_revision": "",
                        "activation_id": "",
                        "plan_digest": "",
                        "contributions": [],
                    }
                ),
                targets=(),
            )
        if catalog is None:
            catalog = getattr(self, "_capability_catalog_cache", None)
            if catalog is None:
                try:
                    from .pack_control_v4 import capture_pack_catalog_reader

                    catalog = capture_pack_catalog_reader().read()
                    # A handler serves one request, so this cache cannot span a
                    # lifecycle mutation while avoiding duplicate authority
                    # database scans for hash and target selection.
                    self._capability_catalog_cache = catalog
                except Exception:
                    catalog = {"packs": []}
        if not isinstance(catalog, Mapping):
            catalog = {"packs": []}
        factory = self._capability_snapshot_factory
        if factory is None:
            return HTTPCapabilitySnapshot(
                catalog_hash=canonical_digest(
                    {
                        "profile_id": session.profile_id,
                        "profile_revision": session.profile_revision,
                        "activation_id": session.activation_id,
                        "plan_digest": session.plan_digest,
                        "contributions": [],
                    }
                ),
                targets=(),
            )
        return factory(binding, session=session, catalog=catalog)

    def _present_contract_result(
        self,
        binding: HTTPContractBinding,
        result: Mapping[str, object],
    ) -> dict[str, object]:
        """Apply an injected application projection to a sanitized result."""

        presentation = self._application_presentation
        if presentation is None:
            return dict(result)
        return dict(
            presentation.present_result(
                binding,
                result,
                session=self._dispatch_session,
                routes=self._contract_routes,
                capability_snapshot=self._capability_snapshot,
            )
        )

    def _parse_object_body(self) -> dict[str, object] | None:
        """Parse one JSON object and reject every other JSON root type."""

        parsed: object = self._parse_body()
        if parsed is None:
            return None
        if not isinstance(parsed, dict) or any(not isinstance(key, str) for key in parsed):
            self._send_response(
                APIResponse(False, error="Request body must be a JSON object"),
                400,
            )
            return None
        return {key: value for key, value in parsed.items() if isinstance(key, str)}

    def _send_mapping_result(self, result: Mapping[str, object]) -> None:
        response, status_code = self._mapping_response(result)
        self._send_response(response, status_code)

    @staticmethod
    def _mapping_response(
        result: Mapping[str, object],
    ) -> tuple[APIResponse, int]:
        """Convert one typed handler result into its HTTP envelope and status."""

        error = result.get("error")
        status = result.get("status_code", 500 if error is not None else 200)
        status_code = status if isinstance(status, int) else 500
        if error is None:
            return APIResponse(True, data=dict(result)), status_code
        return (
            APIResponse(
                False,
                data={
                    key: value
                    for key, value in result.items()
                    if key not in {"error", "status_code"}
                },
                error=str(error),
            ),
            status_code,
        )

    def _is_retired_setup_complete_path(self) -> bool:
        """Match only the canonical retired path, with any query string."""

        return urlparse(self.path).path == "/api/setup/complete"

    def _handle_retired_setup_complete(self, *, head_only: bool = False) -> None:
        """Return the method-independent no-write retirement contract."""

        self._discard_request_body()
        result = self._retired_setup_complete_state()
        if not head_only:
            self._send_mapping_result(result)
            return
        response, status = self._mapping_response(result)
        data = response.to_json().encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
        except self._CLIENT_DISCONNECT_EXCEPTIONS:
            self.close_connection = True

    def _handle_health(self) -> None:
        lifecycle = self.__class__.app_lifecycle_manager
        health: dict[str, object] = (
            lifecycle.get_health()
            if lifecycle is not None
            else {
                "status": "ok",
                "needs_setup": True,
                "runtime_status": "starting",
            }
        )
        # This is sealed deployment metadata. Do not inherit a value from the
        # lifecycle payload or from request data in the legacy/default mode.
        health.pop("packvm_disabled", None)
        health.pop("desktop_packvm_disabled_response", None)
        if self._packvm_disabled:
            health["packvm_disabled"] = True
        challenge = (
            self.headers.get("X-Rumi-Desktop-Health-Challenge", "")
            if hasattr(self, "headers")
            else ""
        )
        # Pending probes deliberately skipped capture (activation or another
        # health probe owns it). Do not re-enter capture through assert_current.
        # Verified Profiles still require the current execution identity fence.
        identity = (
            self._current_health_execution_identity()
            if health.get("active_profile_ready") is not False
            else None
        )
        if identity is not None:
            health.update(identity.as_mapping())
            journal = self.__class__._operation_journal
            if journal is not None:
                # The journal already captures the canonical Host data root.
                # Hash only cache provenance; never expose the filesystem path
                # or initialize execution state during a health read.
                store_path = (
                    journal.path.parent.parent / "packs"
                    / "rumi_turn_runtime_pack" / "profiles"
                    / identity.profile_id / "turns.sqlite3"
                )
                health["saved_turn_store_id"] = canonical_digest(
                    ["tobkiri.saved-turn-store.v1", str(store_path.resolve())]
                )
        manager = self.__class__._panel_auth_manager
        challenge_response = (
            manager.desktop_challenge_response(challenge) if manager is not None else ""
        )
        if manager is not None and challenge_response:
            health["desktop_challenge_response"] = challenge_response
            if self._packvm_disabled:
                health["desktop_packvm_disabled_response"] = (
                    manager.desktop_challenge_response(challenge, packvm_disabled=True)
                )
            instance = self._current_native_provider_prepare_instance()
            if identity is not None and instance is not None:
                health["native_provider_prepare_instance"] = instance
        self._send_response(APIResponse(True, data=health))

    @classmethod
    def _current_health_execution_identity(cls) -> ExecutionProfileIdentity | None:
        """Project only a current non-bootstrap execution capture on health."""

        session = cls._dispatch_session
        if (
            session is None
            or getattr(session, "session_kind", None) == "host_profile_control"
        ):
            return None
        try:
            session.assert_current()
            return ExecutionProfileIdentity.from_source(session)
        except (
            AttributeError,
            HostContractError,
            HostCoreError,
            KeyError,
            OSError,
            RuntimeError,
            TypeError,
            ValueError,
        ):
            return None

    @classmethod
    def _current_panel_auth_binding(cls) -> PanelAuthBinding | None:
        """Capture the current host-owned identity for panel authentication."""

        session = cls._dispatch_session
        if session is None:
            return None
        try:
            session.assert_current()
        except (
            AttributeError,
            HostCoreError,
            KeyError,
            OSError,
            RuntimeError,
            TypeError,
            ValueError,
        ):
            return None
        return cls._panel_binding_from_capture(session)

    @staticmethod
    def _panel_binding_from_capture(session: DispatchSession) -> PanelAuthBinding | None:
        """Project the credential binding already carried by a captured session."""

        try:
            security_epoch = int(getattr(session, "security_epoch"))
            if security_epoch < 1:
                return None
            return PanelAuthBinding(
                profile_id=str(session.profile_id),
                profile_revision=str(session.profile_revision),
                activation_id=str(session.activation_id),
                plan_digest=str(session.plan_digest),
                security_epoch=security_epoch,
            )
        except (
            AttributeError,
            HostCoreError,
            KeyError,
            OSError,
            RuntimeError,
            TypeError,
            ValueError,
        ):
            return None

    def _handle_panel_bootstrap(self) -> None:
        manager = self._panel_auth_manager
        secret = self.headers.get("X-Rumi-Desktop-Bootstrap", "")
        if (
            manager is None
            or not self._is_loopback_client(self.client_address)
            or not manager.validate_bootstrap_secret(secret)
        ):
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        body = self._parse_object_body()
        if body is None:
            return
        # The approval-window bootstrap names the request it is for so the
        # issued code can be dedicated to that request's pending presenter
        # grant.  The value only selects a live grant; it never creates one.
        presenter_request = body.get("request_id")
        presenter_request_id = (
            presenter_request.strip() if isinstance(presenter_request, str) else ""
        )
        refresh_lock = getattr(self.__class__, "_panel_refresh_lock", None)
        if refresh_lock is not None and refresh_lock.locked():
            self._send_response(APIResponse(False, error="Panel recovery in progress"), 503)
            return
        binding = self._current_panel_auth_binding()
        if binding is None:
            # Only the authenticated Launcher may trigger this recovery. It
            # republishes a verified contract before requesting a fresh code.
            # This request still belongs to the old capture; the Launcher's
            # bootstrap retry will reach the newly published handler.
            if self._runtime_refresh is not None and (
                refresh_lock is None or refresh_lock.acquire(blocking=False)
            ):
                try:
                    # Flush the complete recovery response before expensive
                    # recapture. This admitted request still owns the work,
                    # so normal request/capture drain fences remain in force.
                    self._send_response(APIResponse(False, error="Unauthorized"), 401)
                    self._runtime_refresh(None)
                except Exception as error:
                    self._defer_response_log(
                        logger,
                        logging.WARNING,
                        "Authenticated panel runtime refresh failed",
                        exc_info=error,
                    )
                finally:
                    if refresh_lock is not None:
                        refresh_lock.release()
                return
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        self._send_response(
            APIResponse(
                True,
                data=manager.issue_login_code(
                    binding,
                    presenter_request_id=presenter_request_id,
                ),
            )
        )

    def _native_pack_launcher_authenticated(self) -> bool:
        manager = self._panel_auth_manager
        secret = self.headers.get("X-Rumi-Desktop-Bootstrap", "")
        return bool(
            manager is not None
            and self._is_loopback_client(self.client_address)
            and manager.validate_bootstrap_secret(secret)
        )

    @staticmethod
    def _native_pack_trust_store() -> Path | None:
        value = os.environ.get("RUMI_PACK_PUBLISHER_TRUST_STORE", "")
        path = Path(value) if value else None
        return path if path is not None and path.is_absolute() else None

    def _handle_native_external_pack_status(self) -> None:
        if not self._native_pack_launcher_authenticated():
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        trust_store = self._native_pack_trust_store()
        ready = False
        if trust_store is not None and trust_store.is_file():
            try:
                from .pack_artifact_integrity import read_host_policy_snapshot

                policy = read_host_policy_snapshot(trust_store)
                ready = bool(policy.get("publishers")) and bool(
                    policy.get("install_records")
                )
            except Exception as error:
                logger.warning("Native Pack trust status failed closed", exc_info=error)
        self._send_response(APIResponse(True, data={
            "ready": ready,
            "onboarding_supported": os.name != "nt",
        }))

    def _handle_native_external_pack_admission(self) -> None:
        """Admit a folder selected by the native Launcher, outside Pack-control.

        The renderer supplies no path.  The native Launcher owns the folder
        picker and authenticates this loopback call with its private bootstrap
        secret.  The existing Host policy still pins publisher, key, artifact,
        and the authorized install location before the Pack enters the catalog.
        """

        if not self._native_pack_launcher_authenticated():
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        body = self._parse_object_body()
        if body is None:
            return
        source_value = body.get("source_root")
        if (
            set(body) != {"source_root"}
            or not isinstance(source_value, str)
            or not source_value
            or "\x00" in source_value
            or not Path(source_value).is_absolute()
        ):
            self._send_response(APIResponse(False, error="Invalid Pack folder"), 400)
            return
        from .external_pack_catalog_v4 import admit_signed_external_pack

        trust_store = self._native_pack_trust_store()
        if trust_store is None or not trust_store.is_file():
            self._send_response(
                APIResponse(False, error="Publisher trust policy is unavailable"), 409
            )
            return
        try:
            entry = admit_signed_external_pack(
                Path(source_value), trust_store_path=trust_store
            )
        except Exception as error:
            logger.warning("Native external Pack admission failed closed", exc_info=error)
            self._send_response(
                APIResponse(False, error="Signed Pack admission was denied"), 409
            )
            return
        refreshed = False
        refresh = self._runtime_refresh
        if refresh is not None:
            try:
                refresh(None)
                refreshed = True
            except Exception as error:
                # The catalog commit cannot be rolled back.  Report that exact
                # outcome and let the UI retry its read instead of claiming
                # the signature or Host policy was denied.
                logger.warning("Admitted Pack catalog refresh failed", exc_info=error)
        self._send_response(
            APIResponse(
                True,
                data={
                    "pack_id": str(entry["pack_id"]),
                    "artifact_digest": str(entry["artifact_digest"]),
                    "publisher_id": str(entry["publisher_id"]),
                    "catalog_refreshed": refreshed,
                },
            )
        )

    def _handle_native_pack_onboarding(self, *, commit: bool) -> None:
        """Delegate private, fresh Native signed-Pack reviews."""
        from .native_pack_onboarding_http import handle_native_pack_onboarding

        if (self.headers.get("Origin") is not None
                or not self._native_pack_launcher_authenticated()):
            handle_native_pack_onboarding(self, commit=commit)
            return
        binding = self._native_pack_owner_binding
        if binding is None:
            if self._native_pack_owner_composed:
                self._discard_request_body()
                self._send_response(
                    APIResponse(False, error="Native Pack owner is unavailable"), 503,
                )
                return
            handle_native_pack_onboarding(self, commit=commit)
            return
        try:
            with binding.scope():
                handle_native_pack_onboarding(self, commit=commit)
        except (OSError, ValueError):
            self._send_response(
                APIResponse(False, error="Native Pack owner is unavailable"), 503,
            )

    def _handle_panel_exchange(self, body: Mapping[str, object]) -> None:
        manager = self._panel_auth_manager
        if not self._is_loopback_client(self.client_address) or not self._check_panel_origin():
            self._send_response(APIResponse(False, error="Forbidden origin"), 403)
            return
        code_value = body.get("code")
        code = code_value.strip() if isinstance(code_value, str) else ""
        request_id_value = body.get("request_id")
        presenter_request_id = (
            request_id_value.strip() if isinstance(request_id_value, str) else ""
        )
        binding = self._current_panel_auth_binding()
        # ``previous_session`` resolves through every surface cookie with the
        # same panel-first precedence the auth gate applies: a panel session
        # always wins in a shared jar, while an isolated approval window —
        # whose jar carries only the confined ``rumi_approval_session``
        # cookie — still names its own session.  Without this a confined
        # re-exchange would miss the carryover and mint an unconfined
        # session under the panel name.  The raw value is passed through:
        # ``exchange_code`` itself decides whether the named session may
        # carry ownership across the capture refresh.
        jar = self._parse_cookie_header()
        previous_session = next(
            (jar[name] for name in SESSION_COOKIE_NAMES if jar.get(name)),
            "",
        )
        exchange = (
            manager.exchange_code(
                code,
                binding,
                previous_session=previous_session,
                presenter_request_id=presenter_request_id,
            )
            if manager is not None and binding is not None
            else None
        )
        if exchange is None:
            self._send_response(APIResponse(False, error="Invalid or expired code"), 401)
            return
        # Presenter-scoped sessions mint under the approval surface's own
        # cookie name so an approval exchange never overwrites the main
        # window's ``rumi_panel_session`` in a shared cookie store.  The
        # minted scope — not the client-supplied request id — selects the
        # name: a foreign ``request_id`` on an unmarked code still mints an
        # ordinary session and keeps the panel cookie.
        request_scope = exchange.get("request_scope")
        cookie_name = (
            APPROVAL_SESSION_COOKIE
            if isinstance(request_scope, str) and request_scope
            else PANEL_SESSION_COOKIE
        )
        cookie = self._build_set_cookie(
            cookie_name,
            str(exchange["session_id"]),
            path="/",
            max_age=int(exchange["expires_in"]),
            http_only=True,
        )
        self._send_response(
            APIResponse(
                True,
                data={
                    "csrf_token": exchange["csrf_token"],
                    "expires_in": exchange["expires_in"],
                    "journal_scope": exchange["journal_scope"],
                },
            ),
            extra_headers=[("Set-Cookie", cookie)],
        )

    def _setup_pre_auth_allowed(self) -> bool:
        lifecycle = self.__class__.app_lifecycle_manager
        if lifecycle is None:
            return False
        try:
            return lifecycle.check_setup_status().get("needs_setup") is True
        except (OSError, RuntimeError, ValueError):
            logger.exception("Canonical setup state could not be verified")
            return False

    def _reject_native_first_setup_install(self) -> None:
        """Reject a legacy POST without recapturing Profile or Authority state."""

        binding = self._native_setup_denial_binding
        credential = (
            self._verify_panel_request_credential("POST", binding, renew=False)
            if binding is not None
            else None
        )
        if credential is None or credential[0].get("request_scope"):
            self._discard_request_body()
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        if self._parse_object_body() is not None:
            self._send_mapping_result({
                "error": "Complete Setup through Tobkiri Launcher",
                "status_code": 409,
                "state": "activation_denied",
                "write_set": [],
            })

    def _handle_setup_status(self) -> None:
        lifecycle = self.__class__.app_lifecycle_manager
        state: dict[str, object] = (
            lifecycle.check_setup_status()
            if lifecycle is not None
            else {
                "needs_setup": True,
                "reason": "lifecycle_manager_unavailable",
            }
        )
        self._send_response(APIResponse(True, data=state))

    def _serve_mount_bootstrap_page(
        self,
        target: str,
        mount: WebMountEntry,
    ) -> None:
        """Exchange a one-time desktop code before serving an authenticated mount."""

        prefix = mount["path_prefix"]
        index_path = f"{prefix}/{mount['index_file']}"
        safe_target = target
        if safe_target == index_path:
            safe_target = f"{prefix}/"
        kept_query = self._bootstrap_query_without_code()
        if kept_query:
            safe_target = f"{safe_target}?{kept_query}"
        binding = self._current_panel_auth_binding()
        document = browser_access_document(
            safe_target,
            request_allowed=(
                binding is not None
                and self._browser_access_target(safe_target, binding) is not None
            ),
        )
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'none'; script-src 'unsafe-inline'; "
                "style-src 'unsafe-inline'; connect-src 'self'; "
                "frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            )
            self.send_header("Content-Length", str(len(document)))
            self.end_headers()
            self.wfile.write(document)
        except self._CLIENT_DISCONNECT_EXCEPTIONS:
            self.close_connection = True

    def _bootstrap_query_without_code(self) -> str | None:
        """Return the request query minus the consumed one-time `code` param."""
        pairs = parse_qsl(urlparse(self.path).query, keep_blank_values=True)
        if not any(key == "code" for key, _ in pairs):
            return None
        return urlencode([(key, value) for key, value in pairs if key != "code"])

    @classmethod
    def _mount_bootstrap_target(
        cls,
        target: str,
        mount: WebMountEntry,
    ) -> str | None:
        """Return an exact route that may exchange a one-time panel code."""

        prefix = mount["path_prefix"]
        index_path = f"{prefix}/{mount['index_file']}"
        if target in {prefix, f"{prefix}/", index_path}:
            # A bare /p has no Profile identity and must not choose one.
            return None if prefix == "/p" else target
        if prefix != "/p":
            return None
        binding = cls._current_panel_auth_binding()
        if binding is None:
            return None
        encoded_profile = quote(binding.profile_id, safe="-._~")
        profile_root = f"/p/{encoded_profile}"
        if target == profile_root or target.startswith(f"{profile_root}/"):
            return target
        return None

    @classmethod
    def _profile_registry_store(cls) -> Any:
        """Return the Host-owned Named Profile registry for this process.

        An active handler is created only after the Host has loaded the sealed
        catalog, applied Profile migrations, and captured one exact activation.
        Repeating that work for every registry projection delays the first
        authenticated panel reads and can race the same cold-start checks.
        Keep first-run/control handlers on the full preparation path, while an
        active handler reuses only a capture that still passes its freshness
        fence.  The registry and active pointer are independently verified by
        the callers below.
        """

        from .bootstrap.profile_capture import (
            host_profile_catalog,
            runtime_user_data_root,
        )
        from .profile_definition_store_v4 import ProfileDefinitionStore

        session = cls._dispatch_session
        if session is None or getattr(session, "session_kind", None) == "host_profile_control":
            host_profile_catalog()
        else:
            session.assert_current()
        return ProfileDefinitionStore(runtime_user_data_root())

    def _profile_registry_payload(self) -> dict[str, object]:
        """Project all Named Profiles and the separate active execution pointer."""

        from .active_profile_store_v4 import ActiveProfileStore
        from .bootstrap.profile_capture import (
            repair_legacy_active_profile_pointer,
            runtime_user_data_root,
        )

        store = self._profile_registry_store()
        state = store.snapshot()
        repair_legacy_active_profile_pointer()
        active_store = ActiveProfileStore(runtime_user_data_root())
        active = active_store.load(verify_snapshot=True)
        definition_revision = None
        if active is not None:
            snapshot = active_store.verify_activation_snapshot(active)
            envelope = snapshot.get("envelope", snapshot)
            definition_revision = envelope["plan"]["profile_definition_digest"]
        return {
            "profile_registry_api_version": "io.tobkiri.profile-registry.v4",
            "generation": int(state["generation"]),
            "active_profile_definition_revision": definition_revision,
            "active_profile_id": active.profile_id if active is not None else None,
            "active_profile_revision": (active.profile_revision if active is not None else None),
            "profiles": store.list_profile_payloads(),
        }

    def _handle_profile_registry_read(self, path: str) -> None:
        if not self._check_auth("GET", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        try:
            if path == "/api/v4/profiles/catalog":
                from .bootstrap.profile_capture import host_profile_catalog
                from .profile_composition_v4 import project_composition_catalog

                self._send_mapping_result(project_composition_catalog(host_profile_catalog()))
            else:
                self._send_mapping_result(self._profile_registry_payload())
        except Exception:
            logger.exception("Named Profile registry read failed")
            self._send_mapping_result(
                {"error": "Named Profile registry is unavailable", "status_code": 503}
            )

    def _handle_profile_registry_mutation(
        self,
        path: str,
        action: str,
        body: Mapping[str, object],
    ) -> None:
        if not self._check_auth("POST", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        allowed: dict[str, frozenset[str]] = {
            "create": frozenset(
                {
                    "profile_id",
                    "display_name",
                    "source_profile_id",
                    "expected_store_generation",
                }
            ),
            "update": frozenset(
                {
                    "profile_id",
                    "display_name",
                    "composition",
                    "expected_profile_revision",
                    "expected_store_generation",
                }
            ),
            "duplicate": frozenset(
                {
                    "profile_id",
                    "new_profile_id",
                    "display_name",
                    "expected_profile_revision",
                    "expected_store_generation",
                }
            ),
            "delete": frozenset(
                {
                    "profile_id",
                    "expected_profile_revision",
                    "expected_store_generation",
                }
            ),
        }
        if action not in allowed or set(body) - allowed[action]:
            self._send_mapping_result(
                {"error": "Named Profile mutation shape is invalid", "status_code": 400}
            )
            return
        from .active_profile_store_v4 import ActiveProfileStore
        from .bootstrap.profile_capture import runtime_user_data_root
        from .profile_definition_store_v4 import (
            ProfileDefinitionNotFound,
            ProfileDefinitionStoreConflict,
        )

        try:
            store = self._profile_registry_store()
            generation = body.get("expected_store_generation")
            expected_generation = generation if isinstance(generation, int) else None
            profile_id = str(body.get("profile_id") or "")
            expected_revision = str(body.get("expected_profile_revision") or "") or None
            display_name = str(body.get("display_name") or "").strip() or None
            if action == "create":
                source_id = str(body.get("source_profile_id") or "")
                if not source_id:
                    raise ValueError("source_profile_id is required")
                source = store.get_profile(source_id)
                if source is None:
                    raise ProfileDefinitionNotFound(source_id)
                changed = store.create_profile(
                    source.profile,
                    profile_id=profile_id,
                    display_name=display_name,
                    expected_store_generation=expected_generation,
                )
            elif action == "update":
                if "composition" in body:
                    from .bootstrap.profile_capture import host_profile_catalog
                    from .profile_composition_v4 import build_profile_composition

                    if type(generation) is not int or generation < 0 or not expected_revision:
                        raise ValueError("Profile composition requires exact revision fences")
                    successor = build_profile_composition(
                        host_profile_catalog(), profile_id, expected_revision,
                        body["composition"],
                    )
                    changed = store.update_profile(
                        profile_id,
                        profile=successor,
                        display_name=display_name,
                        expected_profile_revision=expected_revision,
                        expected_store_generation=expected_generation,
                    )
                else:
                    changed = store.update_profile(
                        profile_id,
                        patch={"display_name": display_name or profile_id},
                        expected_profile_revision=expected_revision,
                        expected_store_generation=expected_generation,
                    )
            elif action == "duplicate":
                changed = store.duplicate_profile(
                    profile_id,
                    new_profile_id=str(body.get("new_profile_id") or "") or None,
                    display_name=display_name,
                    expected_profile_revision=expected_revision,
                    expected_store_generation=expected_generation,
                )
            else:
                active = ActiveProfileStore(runtime_user_data_root()).load(verify_snapshot=True)
                if active is not None and active.profile_id == profile_id:
                    self._send_mapping_result(
                        {
                            "error": "The active execution Profile cannot be deleted",
                            "status_code": 409,
                        }
                    )
                    return
                changed = store.delete_profile(
                    profile_id,
                    expected_profile_revision=expected_revision,
                    expected_store_generation=expected_generation,
                )
            result = self._profile_registry_payload()
            result["changed_profile"] = changed.to_dict()
            result["action"] = action
            self._send_mapping_result(result)
        except ProfileDefinitionNotFound:
            self._send_mapping_result({"error": "Named Profile was not found", "status_code": 404})
        except ProfileDefinitionStoreConflict:
            self._send_mapping_result(
                {"error": "Named Profile revision is stale", "status_code": 409}
            )
        except (OSError, RuntimeError, ValueError):
            logger.exception("Named Profile registry mutation failed")
            self._send_mapping_result(
                {"error": "Named Profile mutation was rejected", "status_code": 400}
            )

    # ------------------------------------------------------------------
    # Runtime update management (host-registered update targets)
    # ------------------------------------------------------------------

    _UPDATE_SETTINGS_BODY_FIELDS = frozenset({"auto_update"})
    _UPDATE_APPLY_BODY_FIELDS = frozenset({"target", "force"})

    def _v4_check_updates(self) -> dict[str, object]:
        """Return per-target update status from the GitHub update manager."""

        from .github_update_manager import (
            GitHubUpdateError,
            UpdateTarget,
            get_github_update_manager,
        )

        manager = get_github_update_manager()
        targets: list[UpdateTarget] = list(manager.update_target_ids) or ["tobkiri"]
        try:
            checks = manager.check_many(targets)
        except GitHubUpdateError as error:
            logger.warning("v4 updates check unavailable: %s", error)
            fallback_updates = []
            for target in targets:
                try:
                    current_version = manager.current_version(target)
                except GitHubUpdateError:
                    # An unregistered fallback target must degrade to a
                    # version-less entry, not abort the whole read with 503.
                    current_version = "0.0.0"
                fallback_updates.append(
                    {
                        "target": target,
                        "current_version": current_version,
                        "latest_version": current_version,
                        "update_available": False,
                        "release_url": "",
                        "repo": manager.repo,
                    }
                )
            return {"updates": fallback_updates, "check_error": str(error)}
        return {"updates": [check.to_dict() for check in checks]}

    def _v4_update_settings(self) -> dict[str, object]:
        """Return the persisted per-target auto-update settings."""

        from .github_update_manager import get_github_update_manager

        return dict(get_github_update_manager().read_auto_update_settings())

    def _handle_v4_updates_read(self, path: str) -> None:
        if not self._check_auth("GET", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        try:
            self._send_mapping_result(self._v4_check_updates())
        except Exception:
            logger.exception("Runtime update check failed")
            self._send_mapping_result(
                {"error": "Runtime update check is unavailable", "status_code": 503}
            )

    def _handle_v4_update_settings_read(self, path: str) -> None:
        if not self._check_auth("GET", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        try:
            self._send_mapping_result(self._v4_update_settings())
        except Exception:
            logger.exception("Runtime update settings read failed")
            self._send_mapping_result(
                {"error": "Runtime update settings are unavailable", "status_code": 503}
            )

    def _handle_v4_update_settings_mutation(
        self,
        path: str,
        body: Mapping[str, object],
    ) -> None:
        if not self._check_auth("POST", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        if set(body) - self._UPDATE_SETTINGS_BODY_FIELDS:
            self._send_mapping_result(
                {"error": "Update settings mutation shape is invalid", "status_code": 400}
            )
            return
        auto_update = body.get("auto_update")
        if not isinstance(auto_update, dict):
            self._send_mapping_result(
                {"error": "auto_update must be an object", "status_code": 400}
            )
            return
        # Fail closed on coercible shapes: only real booleans may toggle a
        # persisted auto-update flag (a truthy string must never enable it).
        if any(not isinstance(value, bool) for value in auto_update.values()):
            self._send_mapping_result(
                {"error": "auto_update values must be booleans", "status_code": 400}
            )
            return
        from .github_update_manager import get_github_update_manager

        manager = get_github_update_manager()
        unknown = set(auto_update) - set(manager.update_target_ids) - {
            "tobkiri",
            "rumiai",
        }
        if unknown:
            self._send_mapping_result(
                {
                    "error": f"Unknown update target: {sorted(unknown)[0]}",
                    "status_code": 400,
                }
            )
            return
        try:
            normalized = dict(auto_update)
            if "tobkiri" not in normalized and "rumiai" in normalized:
                normalized["tobkiri"] = normalized["rumiai"]
            normalized.pop("rumiai", None)
            self._send_mapping_result(
                manager.set_auto_update_settings(normalized)
            )
        except Exception:
            logger.exception("Runtime update settings mutation failed")
            self._send_mapping_result(
                {"error": "Runtime update settings mutation was rejected", "status_code": 400}
            )

    def _handle_v4_apply_update(self, path: str, body: Mapping[str, object]) -> None:
        if not self._check_auth("POST", path):
            self._send_response(APIResponse(False, error="Unauthorized"), 401)
            return
        if set(body) - self._UPDATE_APPLY_BODY_FIELDS:
            self._send_mapping_result(
                {"error": "Update apply mutation shape is invalid", "status_code": 400}
            )
            return
        target = body.get("target")
        if not isinstance(target, str):
            self._send_mapping_result(
                {"error": "Unknown update target", "status_code": 400}
            )
            return
        from .github_update_manager import (
            GitHubUpdateError,
            get_github_update_manager,
            normalize_update_target,
        )

        try:
            manager = get_github_update_manager()
            allowed_targets = {"tobkiri", "rumiai"} | set(manager.update_target_ids)
            if target not in allowed_targets:
                self._send_mapping_result(
                    {"error": "Unknown update target", "status_code": 400}
                )
                return
            force = body.get("force") is True
            canonical_target = normalize_update_target(target)
            result = manager.apply(canonical_target, force=force)
            payload = result.to_dict()
            if canonical_target == "tobkiri":
                payload["restart_required"] = True
            else:
                payload["routes_reload_recommended"] = True
            self._send_mapping_result(payload)
        except GitHubUpdateError as error:
            self._send_mapping_result({"error": str(error), "status_code": 400})
        except Exception:
            logger.exception("Runtime update apply failed")
            self._send_mapping_result(
                {"error": "Runtime update apply failed", "status_code": 500}
            )

    def do_OPTIONS(self) -> None:
        """Answer local panel preflight without widening the origin set."""

        self._reset_request_state()
        if self._is_retired_setup_complete_path():
            self._handle_retired_setup_complete()
            return
        origin = self._get_cors_origin(self.headers.get("Origin", ""))
        if not origin:
            self._send_response(APIResponse(False, error="Forbidden origin"), 403)
            return
        try:
            self.send_response(204)
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Vary", "Origin")
            self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            self.send_header(
                "Access-Control-Allow-Headers",
                "Content-Type, X-Rumi-CSRF, X-Rumi-Desktop-Bootstrap, X-Tobkiri-Request-ID",
            )
            self.send_header("Content-Length", "0")
            self.end_headers()
        except self._CLIENT_DISCONNECT_EXCEPTIONS:
            self.close_connection = True

    def do_GET(self) -> None:
        """Dispatch the finite read-only route set."""

        self._reset_request_state()
        path = urlparse(self.path).path
        if path == "/api/internal/native-pack/status":
            self._handle_native_external_pack_status()
            return
        if self._handle_packvm_lifecycle("GET", path):
            return
        if self._handle_contract_request("GET"):
            return
        if self._is_retired_setup_complete_path():
            self._handle_retired_setup_complete()
            return
        if path == "/health":
            from .bootstrap.profile_capture import profile_capture_scope

            # Readiness and the authenticated session identity must use the
            # same request-local capture, just like canonical Contract reads.
            with profile_capture_scope():
                self._handle_health()
            return
        if path == "/":
            self.send_response(302)
            self.send_header("Location", "/panel/")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path == "/api/setup/status":
            self._handle_setup_status()
            return
        if path == "/api/setup/packs":
            if not self._setup_pre_auth_allowed() and not self._check_auth("GET", path):
                self._send_response(APIResponse(False, error="Unauthorized"), 401)
                return
            self._send_mapping_result(self._setup_list_packs())
            return
        if path == "/api/setup/migration/status":
            self._send_mapping_result(self._setup_get_migration_status())
            return
        if path == "/api/v4/profiles/pack-versions":
            from .profile_pack_version_http import handle_profile_pack_versions
            from .bootstrap.profile_capture import profile_capture_scope

            with profile_capture_scope():
                handle_profile_pack_versions(self, "GET", path)
            return
        if path in {"/api/v4/profiles", "/api/v4/profiles/catalog"}:
            from .bootstrap.profile_capture import profile_capture_scope

            # Authentication and the registry projection both fence the same
            # active session.  Share only this request's verified capture so a
            # cold panel read does not repeat sealed catalog preparation.
            with profile_capture_scope():
                self._handle_profile_registry_read(path)
            return
        if path == "/api/v4/updates":
            self._handle_v4_updates_read(path)
            return
        if path == "/api/v4/updates/settings":
            self._handle_v4_update_settings_read(path)
            return
        mount = self._match_web_mount(path)
        if mount is not None:
            bootstrap_target = self._mount_bootstrap_target(path, mount)
            kept_query = (
                self._bootstrap_query_without_code()
                if mount.get("auth_bootstrap", False)
                else None
            )
            # A code-bearing navigation is an authentication transition even
            # when this reused webview still carries a valid cookie.  Exchange
            # the new code before static admission so an approval window can
            # move from request A's confined session to request B's confined
            # session.  Only exact bootstrap targets reach the exchange page.
            if bootstrap_target is not None and kept_query is not None:
                self._serve_mount_bootstrap_page(bootstrap_target, mount)
                return
            if mount["auth_required"] and not self._check_auth("GET", path):
                if mount.get("auth_bootstrap", False) and bootstrap_target is not None:
                    self._serve_mount_bootstrap_page(bootstrap_target, mount)
                else:
                    self._send_response(APIResponse(False, error="Unauthorized"), 401)
                return
            if mount.get("auth_bootstrap", False):
                if kept_query is not None:
                    cleaned = f"{path}?{kept_query}" if kept_query else path
                    self.send_response(302)
                    self.send_header("Location", cleaned)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
            self._serve_static_file(path, mount)
            return
        if self._retired_api_path(path):
            self._send_retired_api(path)
            return
        self._send_not_found()

    def do_POST(self) -> None:
        """Dispatch canonical setup/auth and exact Broker operations."""

        self._reset_request_state()
        path = urlparse(self.path).path
        if path == "/api/setup/packs/install" and self._native_first_setup:
            self._reject_native_first_setup_install()
            return
        from .native_host_handover_http import handle_native_host_handover

        if handle_native_host_handover(self, "POST", path):
            return
        if self._handle_packvm_acceptance("POST", path):
            return
        if self._handle_packvm_lifecycle("POST", path):
            return
        if self._handle_contract_request("POST"):
            return
        if self._is_retired_setup_complete_path():
            self._handle_retired_setup_complete()
            return
        if path == "/api/panel/auth/bootstrap":
            self._handle_panel_bootstrap()
            return
        if self._handle_browser_access(path):
            return
        if path == "/api/internal/native-pack/admit":
            self._handle_native_external_pack_admission()
            return
        if path == "/api/internal/native-pack/preview":
            self._handle_native_pack_onboarding(commit=False)
            return
        if path == "/api/internal/native-pack/commit":
            self._handle_native_pack_onboarding(commit=True)
            return
        if path == "/api/panel/auth/exchange":
            body = self._parse_object_body()
            if body is not None:
                self._handle_panel_exchange(body)
            return
        if path == "/api/setup/runtime/reconcile":
            if not self._check_auth("POST", path):
                self._discard_request_body()
                self._send_response(APIResponse(False, error="Unauthorized"), 401)
                return
            self._discard_request_body()
            refresh = self.__class__._runtime_refresh
            lifecycle = self.__class__.app_lifecycle_manager
            if refresh is None or lifecycle is None:
                self._send_mapping_result({
                    "error": "Canonical runtime reconciliation is unavailable",
                    "status_code": 503,
                    "state": "runtime_unavailable",
                })
                return
            try:
                health = lifecycle.get_health()
                # A cold Host restart may already have published the exact
                # active capture. Rebuilding it again on every Setup recovery
                # request is expensive and can outlive the desktop request.
                if not (
                    health.get("runtime_ready") is True
                    and health.get("needs_setup") is False
                ):
                    refresh(None)
                    health = lifecycle.get_health()
            except Exception as error:
                from .app_lifecycle_manager import mark_runtime_failed

                mark_runtime_failed("canonical runtime capture failed")
                logger.warning(
                    "Canonical runtime reconciliation failed",
                    exc_info=error,
                )
                self._send_mapping_result({
                    "error": "Canonical runtime reconciliation failed",
                    "status_code": 503,
                    "state": "runtime_unavailable",
                })
                return
            self._send_mapping_result({
                "state": health.get("runtime_status", "starting"),
                "runtime_ready": health.get("runtime_ready", False),
            })
            return
        if path == "/api/setup/packs/install":
            if not self._setup_pre_auth_allowed() and not self._check_auth("POST", path):
                self._discard_request_body()
                self._send_response(APIResponse(False, error="Unauthorized"), 401)
                return
            body = self._parse_object_body()
            if body is not None:
                result = self._setup_install_pack(body)
                try:
                    self._send_mapping_result(result)
                finally:
                    # ``_send_response`` flushes its complete envelope. Once
                    # activation committed, a later disconnect must not keep
                    # this stale HostProfileControl process alive.
                    self._refresh_setup_runtime_after_response(result)
            return
        if path == "/api/v4/profiles/select-pack-version":
            from .profile_pack_version_http import handle_profile_pack_versions
            from .bootstrap.profile_capture import profile_capture_scope

            with profile_capture_scope():
                handle_profile_pack_versions(self, "POST", path)
            return
        profile_action = {
            "/api/v4/profiles/create": "create",
            "/api/v4/profiles/update": "update",
            "/api/v4/profiles/duplicate": "duplicate",
            "/api/v4/profiles/delete": "delete",
        }.get(path)
        if profile_action is not None:
            body = self._parse_object_body()
            if body is not None:
                from .bootstrap.profile_capture import profile_capture_scope

                with profile_capture_scope():
                    self._handle_profile_registry_mutation(path, profile_action, body)
            return
        if path == "/api/v4/updates/settings":
            body = self._parse_object_body()
            if body is not None:
                self._handle_v4_update_settings_mutation(path, body)
            return
        if path == "/api/v4/updates/apply":
            body = self._parse_object_body()
            if body is not None:
                self._handle_v4_apply_update(path, body)
            return
        if path == "/api/v4/dispatch":
            self._discard_request_body()
            self._send_retired_api(path)
            return
        if self._retired_api_path(path):
            self._discard_request_body()
            self._send_retired_api(path)
            return
        self._discard_request_body()
        self._send_not_found()

    def do_PUT(self) -> None:
        """Retire historical mutation routes without parsing their payloads."""

        self._reset_request_state()
        path = urlparse(self.path).path
        if self._handle_contract_request("PUT"):
            return
        if self._is_retired_setup_complete_path():
            self._handle_retired_setup_complete()
            return
        self._discard_request_body()
        if self._retired_api_path(path):
            self._send_retired_api(path)
        else:
            self._send_not_found()

    def do_DELETE(self) -> None:
        """Retire historical deletion routes without manager access."""
        self._reset_request_state()
        if self._handle_contract_request("DELETE"):
            return
        self.do_PUT()

    def do_PATCH(self) -> None:
        """Retire historical partial mutations without manager access."""
        self._reset_request_state()
        if self._handle_contract_request("PATCH"):
            return
        self.do_PUT()

    def do_HEAD(self) -> None:
        """Expose standard header-only semantics for the retired exact path."""

        self._reset_request_state()
        if self._is_retired_setup_complete_path():
            self._handle_retired_setup_complete(head_only=True)
            return
        self._send_not_found()


class PackAPIServer:
    """Own one verified loopback HTTP server and captured v4 handler."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 8765,
        *,
        panel_auth_manager: PanelAuthManager | None = None,
        dispatch_session: DispatchSession | None = None,
        app_lifecycle_manager: LifecyclePort | None = None,
        contract_bindings: tuple[HTTPContractBinding, ...] = (),
        runtime_capture_factory: RuntimeCaptureFactory | None = None,
        capability_snapshot_factory: CapabilitySnapshotFactory | None = None,
        application_presentation: HTTPApplicationPresentation | None = None,
        web_mounts: tuple[WebMountEntry, ...] | None = None,
        workspace_binding_resolver: WorkspaceBindingResolver | None = None,
        packvm_lifecycle: PackVMLifecyclePort | None = None,
        packvm_disabled: bool = False,
        host_contract: Mapping[str, Any] | None = None,
        native_pack_owner_root: Path | None = None,
        native_pack_trust_store_path: Path | None = None,
        native_first_setup: bool = False,
    ) -> None:
        if packvm_disabled and packvm_lifecycle is not None:
            raise ValueError("PackVM disabled mode cannot own a lifecycle")
        self.config = RuntimeHTTPConfig.verify(host, port)
        self.host = self.config.host
        self.port = self.config.port
        self._panel_auth_manager = panel_auth_manager or get_panel_auth_manager()
        self._dispatch_session = dispatch_session
        self._native_first_setup = native_first_setup
        from .native_pack_owner_binding import capture_native_pack_owner_binding

        self._native_pack_owner_binding = capture_native_pack_owner_binding(
            dispatch_session,
            owner_root=native_pack_owner_root,
            trust_store_path=(
                native_pack_trust_store_path
                if native_pack_trust_store_path is not None
                else PackAPIHandler._native_pack_trust_store()
            ),
        )
        # A caller-provided session remains caller-owned.  Refreshes that the
        # server captures itself become server-owned so their Broker,
        # authority store, and provider close callbacks have a bounded owner.
        self._dispatch_session_owned_by_server = False
        self._retired_dispatch_sessions: list[DispatchSession] = []
        self._dispatch_cleanup_lock = threading.RLock()
        self.app_lifecycle_manager = app_lifecycle_manager
        self._contract_routes = contract_binding_map(contract_bindings)
        self._runtime_capture_factory = (
            packvm_disabled_capture_factory(runtime_capture_factory)
            if packvm_disabled
            else runtime_capture_factory
        )
        self._capability_snapshot_factory = capability_snapshot_factory
        self._application_presentation = application_presentation
        self._web_mounts = web_mounts
        self._workspace_binding_resolver = workspace_binding_resolver
        self._host_contract_snapshot = (
            validate_host_contract(host_contract) if host_contract is not None else None
        )
        self._packvm_lifecycle = packvm_lifecycle
        self._packvm_disabled = packvm_disabled
        self._replay_guard = _RequestReplayGuard()
        from .bootstrap.profile_capture import runtime_user_data_root

        self._operation_journal = ControlReconciliationStore(
            runtime_user_data_root() / "control" / "reconciliation-v4.sqlite3",
            instance_id=str(uuid.uuid4()),
        )
        self.server: _PackThreadingHTTPServer | None = None
        self.thread: threading.Thread | None = None
        self.handler_class: type[PackAPIHandler] | None = None
        self._lifecycle_lock = threading.RLock()
        self._runtime_capture_condition = threading.Condition(self._lifecycle_lock)
        self._active_runtime_captures = 0
        self._lifecycle_generation = 0
        self._native_provider_prepare_instance = None
        self._runtime_refresh_sequence = 0
        self._lifecycle_state = "stopped"
        self._stop_complete = threading.Event()
        self._stop_complete.set()
        self._stop_failed = False

    def start(self) -> None:
        """Start a fresh finite handler with no inherited route state."""

        with self._lifecycle_lock:
            if self._lifecycle_state == "stopping":
                raise RuntimeError("Pack v4 API server is stopping")
            if self._lifecycle_state == "drain_failed" or (
                self._retired_dispatch_sessions and not self.is_running()
            ):
                raise RuntimeError("Pack v4 API server teardown is incomplete")
            if self.is_running():
                return
            self._lifecycle_generation += 1
            lifecycle_generation = self._lifecycle_generation
            self._native_provider_prepare_instance = (
                uuid.uuid4().hex if os.environ.get("TOBKIRI_NATIVE_PROVIDER_PREPARE_SOCKET") else None
            )
            self._lifecycle_state = "starting"
            self._stop_complete.clear()
            self._stop_failed = False
            try:
                self._validate_contract_runtime()
                handler = PackAPIHandler.canonical_v4_server_handler(
                    panel_auth_manager=self._panel_auth_manager,
                    dispatch_session=self._dispatch_session,
                    app_lifecycle_manager=self.app_lifecycle_manager,
                    contract_routes=self._contract_routes,
                    capability_snapshot_factory=self._capability_snapshot_factory,
                    application_presentation=self._application_presentation,
                    replay_guard=self._replay_guard,
                    operation_journal=self._operation_journal,
                    web_mounts=self._web_mounts,
                    runtime_refresh=self._runtime_refresh_callback(lifecycle_generation),
                    workspace_binding_resolver=self._workspace_binding_resolver,
                    packvm_lifecycle=self._packvm_lifecycle,
                    packvm_disabled=self._packvm_disabled,
                    host_contract=self._host_contract_snapshot,
                    request_snapshot_source=self._request_snapshot_callback(
                        lifecycle_generation
                    ),
                    request_snapshot_owner=self,
                    request_snapshot_generation=lifecycle_generation,
                    native_pack_owner_binding=self._native_pack_owner_binding,
                    native_first_setup=self._native_first_setup,
                )
                server = _PackThreadingHTTPServer((self.host, self.port), handler)
            except Exception:
                self._lifecycle_state = "stopped"
                self._stop_complete.set()
                raise
            actual_port = int(server.server_address[1])
            handler._runtime_port = actual_port
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            self.port = actual_port
            self.handler_class = handler
            self.server = server
            self.thread = thread
            self._lifecycle_state = "running"
            self._publish_native_provider_runtime(handler, lifecycle_generation)
            thread.start()
        logger.info("Pack v4 API server started on http://%s:%s", self.host, self.port)

    def issue_panel_login_code(self) -> Mapping[str, object]:
        """Issue a desktop handoff code bound to the current server capture."""

        with self._lifecycle_lock:
            handler = self.handler_class
            if self._lifecycle_state != "running" or handler is None:
                raise RuntimeError("Pack v4 API server is not running")
            binding = handler._current_panel_auth_binding()
            if binding is None:
                raise RuntimeError("current panel authentication capture is unavailable")
            return self._panel_auth_manager.issue_login_code(binding)

    def _request_snapshot_callback(
        self, lifecycle_generation: int
    ) -> Callable[[], type[PackAPIHandler] | None]:
        """Supply one published handler only to this running server generation."""

        def current() -> type[PackAPIHandler] | None:
            with self._lifecycle_lock:
                handler = self.handler_class
                if (
                    self._lifecycle_state != "running"
                    or self._lifecycle_generation != lifecycle_generation
                    or self.server is None
                    or handler is None
                    or self.server.RequestHandlerClass is not handler
                    or handler._dispatch_session is not self._dispatch_session
                ):
                    return None
                return handler

        return current

    def _publish_native_provider_runtime(
        self, handler: type[PackAPIHandler], lifecycle_generation: int,
    ) -> None:
        """Pin an exact server publication for detached approved Provider execution."""
        from weakref import ref

        instance = self._native_provider_prepare_instance
        publish = getattr(
            self._dispatch_session, "native_provider_runtime_publish", None,
        )
        if instance is None or publish is None:
            return
        server = ref(self)
        expected_handler = ref(handler)

        def check() -> None:
            owner, expected = server(), expected_handler()
            if owner is None or expected is None:
                raise PermissionError("native Provider runtime publication expired")
            with owner._lifecycle_lock:
                published = owner._request_snapshot_callback(lifecycle_generation)()
                if (
                    owner._native_provider_prepare_instance != instance
                    or published is not expected
                ):
                    raise PermissionError("native Provider runtime publication changed")

        publish(instance, check)

    def _runtime_refresh_callback(
        self,
        lifecycle_generation: int,
    ) -> Callable[[DispatchSession | None], None]:
        """Bind handler publication to the lifecycle generation that created it."""

        refresh_method = self._refresh_runtime_capture

        def refresh(session: DispatchSession | None = None) -> None:
            if getattr(refresh_method, "__func__", None) is PackAPIServer._refresh_runtime_capture:
                refresh_method(
                    session,
                    lifecycle_generation=lifecycle_generation,
                )
                return
            with self._lifecycle_lock:
                if (
                    self._lifecycle_state != "running"
                    or lifecycle_generation != self._lifecycle_generation
                ):
                    return
            override_refresh = cast(Callable[[DispatchSession | None], None], refresh_method)
            override_refresh(session)

        return refresh

    def _validate_contract_runtime(self) -> None:
        """Verify the exact capture and route ownership before binding a socket."""

        self._host_contract_snapshot = self._validate_contract_capture(
            self._dispatch_session,
            self._contract_routes,
        )

    def assert_runtime_startup_ready(self) -> None:
        """Require all captured runtime dependencies before declaring chat ready.

        Application presentations may deliberately leave a route bindable while
        its backend is unavailable, so its UI can render a recovery state. A
        full runtime-ready transition is stricter: it must also prove the
        presentation's declared route targets and finite exact requirements
        can select their production backend. ``assert_operation_ready`` is a
        read-only selection check; it neither invokes an operation nor
        requests, grants, or provisions authority.
        """

        with self._lifecycle_lock:
            session = self._dispatch_session
            routes = dict(self._contract_routes)
        self._validate_contract_capture(session, routes)
        self._validate_startup_operations(session)

    def _validate_startup_operations(
        self,
        session: DispatchSession | None,
    ) -> None:
        """Validate finite application startup dependencies without side effects."""

        presentation = self._application_presentation
        exact_requirements = getattr(
            presentation,
            "startup_operation_requirements",
            None,
        )
        if not callable(exact_requirements):
            return
        if session is None:
            raise RuntimeError("frontend contracts require a captured v4 session")
        self._assert_session_current(session)
        requirements = exact_requirements()
        if not isinstance(requirements, tuple) or len(set(requirements)) != len(
            requirements
        ):
            raise RuntimeError("startup operation requirements are invalid")
        for requirement in requirements:
            if (
                not isinstance(requirement, tuple)
                or len(requirement) != 2
                or not all(isinstance(value, str) and value for value in requirement)
            ):
                raise RuntimeError("startup operation requirement is invalid")
        for contract_id, operation_id in requirements:
            session.assert_operation_ready(contract_id, operation_id)

    def _assert_session_current(self, session: DispatchSession) -> None:
        """Assert capture freshness through a transient activation-lock hold.

        An activation commit or recovery republish can overlap startup
        validation.  The per-attempt lock wait stays bounded, so a transient
        ``ActivationLockTimeout`` is retried inside a budget sized past the
        worst-case writer hold rather than exiting the surface before it can
        serve.
        """

        deadline = time.monotonic() + _ASSERT_CURRENT_RETRY_BUDGET_SECONDS
        delay = _ASSERT_CURRENT_RETRY_DELAY_SECONDS
        while True:
            try:
                session.assert_current()
                return
            except Exception as error:
                if not _is_activation_lock_timeout(error):
                    raise
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise
                time.sleep(min(delay, remaining))
                delay = min(delay * 2.0, _ASSERT_CURRENT_RETRY_DELAY_MAX_SECONDS)

    def _validate_contract_capture(
        self,
        session: DispatchSession | None,
        routes: Mapping[tuple[str, str], HTTPContractBinding],
        *,
        host_contract: object = _HOST_CONTRACT_UNSET,
    ) -> Mapping[str, Any] | None:
        """Validate a complete session/map pair before publishing either value."""

        snapshot = (
            getattr(self, "_host_contract_snapshot", None)
            if host_contract is _HOST_CONTRACT_UNSET
            else host_contract
        )
        if snapshot is not None and not isinstance(snapshot, Mapping):
            raise RuntimeError("Host contract snapshot is invalid")
        if not routes:
            if snapshot is None:
                return None
            expected_session_identity: DispatchSession | None = None
            if session is not None:
                self._assert_session_current(session)
                if getattr(session, "session_kind", None) != "host_profile_control":
                    expected_session_identity = session
            try:
                return validate_host_contract(
                    snapshot,
                    expected_identity=expected_session_identity,
                )
            except HostContractError as error:
                raise RuntimeError("Host contract snapshot is invalid") from error
        if session is None:
            raise RuntimeError("frontend contracts require a captured v4 session")
        self._assert_session_current(session)
        host_profile_control = getattr(session, "session_kind", None) == "host_profile_control"
        expected_identity: DispatchSession | None = None if host_profile_control else session
        try:
            if snapshot is None and not host_profile_control:
                snapshot = capture_host_contract(expected_identity=expected_identity)
            elif snapshot is not None:
                snapshot = validate_host_contract(
                    snapshot,
                    expected_identity=expected_identity,
                )
        except HostContractError as error:
            raise RuntimeError(
                "the captured execution requires a Host contract bound to the capture"
            ) from error
        if host_profile_control:
            if (
                getattr(session, "execution_profile_id", object()) is not None
                or not str(getattr(session, "principal_id", ""))
                or not session.plan_digest.startswith("sha256:")
            ):
                raise RuntimeError("Host Profile control identity is invalid")
        elif (
            not session.profile_id
            or not session.profile_revision.startswith("sha256:")
            or not session.activation_id.strip()
            or not session.plan_digest.startswith("sha256:")
        ):
            raise RuntimeError("frontend contracts require an exact active Profile")
        for binding in routes.values():
            for target in binding.targets:
                providers = session.provider_metadata(target.contract_id)
                exact = tuple(
                    provider
                    for provider in providers
                    if provider.get("provider_id") == target.provider_id
                    and provider.get("operation_id") == target.operation_id
                    and (
                        (
                            host_profile_control
                            and provider.get("principal_id")
                            == getattr(session, "principal_id", None)
                            and provider.get("execution_profile_id") is None
                            and provider.get("catalog_digest") == session.plan_digest
                        )
                        or (
                            not host_profile_control
                            and provider.get("profile_id") == session.profile_id
                            and provider.get("profile_revision") == session.profile_revision
                            and provider.get("activation_id") == session.activation_id
                            and provider.get("plan_digest") == session.plan_digest
                        )
                    )
                )
                if len(exact) != 1 or target.function_id != target.provider_id:
                    raise RuntimeError("frontend contract Provider identity is unavailable")
                presentation = self._application_presentation
                if presentation is None or presentation.requires_operation_ready(target):
                    session.assert_operation_ready(
                        target.contract_id,
                        target.operation_id,
                    )
        if self._web_mounts is not None:
            for mount in self._web_mounts:
                root = mount["web_root"]
                if not root.is_dir() or not (root / mount["index_file"]).is_file():
                    raise RuntimeError("frontend contract web mount is unavailable")
        return snapshot

    def _refresh_runtime_capture(
        self,
        activated_session: DispatchSession | None = None,
        *,
        lifecycle_generation: int,
    ) -> None:
        """Atomically publish a current Broker session and canonical route map."""

        with self._lifecycle_lock:
            if (
                self._lifecycle_state != "running"
                or lifecycle_generation != self._lifecycle_generation
            ):
                return
            self._runtime_refresh_sequence += 1
            refresh_sequence = self._runtime_refresh_sequence
            base_session = self._dispatch_session
            self._active_runtime_captures += 1

        try:
            self._build_runtime_capture(
                activated_session,
                lifecycle_generation=lifecycle_generation,
                refresh_sequence=refresh_sequence,
                base_session=base_session,
            )
        finally:
            with self._runtime_capture_condition:
                self._active_runtime_captures -= 1
                self._runtime_capture_condition.notify_all()

    def _build_runtime_capture(
        self,
        activated_session: DispatchSession | None,
        *,
        lifecycle_generation: int,
        refresh_sequence: int,
        base_session: DispatchSession | None,
    ) -> None:
        """Build, publish or close one candidate before releasing its drain slot."""

        from tobkiri_host.runtime import install_dispatch_session

        from .authority.v4 import AuthorityStore
        from .bootstrap.production_v4 import capture_production_dispatch
        from .bootstrap.profile_capture import (
            capture_active_profile,
            runtime_user_data_root,
        )
        from .di_container import get_container

        session = activated_session
        server_captured_session = session is None
        host_contract = getattr(self, "_host_contract_snapshot", None)
        try:
            factory = self._runtime_capture_factory
            if factory is None:
                raise RuntimeError("application runtime capture composition is unavailable")
            if session is None:
                active = capture_active_profile()
                inputs = factory(active)
                authority = AuthorityStore(runtime_user_data_root() / "authority" / "v4.sqlite3")
                try:
                    session = capture_production_dispatch(
                        active,
                        bundle_root=inputs.bundle_root,
                        ecosystem_root=inputs.ecosystem_root,
                        authority_store=authority,
                        packvm_provisioner=inputs.packvm_backend_factory,
                        packvm_readiness_reader=(
                            self._packvm_lifecycle.presentation_readiness_reader()
                            if self._packvm_lifecycle is not None
                            else None
                        ),
                        http_contract_bindings=inputs.contract_bindings,
                        activation_snapshot_loader=inputs.activation_snapshot_loader,
                        runtime_surface_factory=inputs.runtime_surface_factory,
                        capability_binding_snapshot_factory=(
                            inputs.capability_binding_snapshot_factory
                        ),
                        capability_binding_selector=inputs.capability_binding_selector,
                        credential_store_factory=inputs.credential_store_factory,
                        generation_budget_template=inputs.generation_budget_template,
                        acceptance_receipts=inputs.acceptance_receipts,
                        chat_continuation_approve=inputs.chat_continuation_approve,
                        chat_continuation_resume=inputs.chat_continuation_resume,
                        authority_approval_window_open=(
                            inputs.authority_approval_window_open
                        ),
                        model_search=inputs.model_search,
                    )
                except Exception:
                    authority.close()
                    raise
            else:
                inputs = factory()
            routes = contract_binding_map(inputs.contract_bindings)
            if routes:
                host_profile_control = (
                    getattr(session, "session_kind", None) == "host_profile_control"
                )
                expected_identity = None if host_profile_control else session
                if not host_profile_control and os.getenv("TOBKIRI_HOST_CONTRACT_PATH", "").strip():
                    # A lifecycle refresh is an explicit authority boundary:
                    # capture the Launcher-published replacement once, then
                    # bind the resulting snapshot to the new handler.
                    host_contract = capture_host_contract_from_file(
                        expected_identity=expected_identity
                    )
                elif not host_profile_control and host_contract is None:
                    host_contract = capture_host_contract_from_file(
                        expected_identity=expected_identity
                    )
                elif host_contract is not None:
                    host_contract = validate_host_contract(
                        host_contract,
                        expected_identity=expected_identity,
                    )
            host_contract = self._validate_contract_capture(
                session,
                routes,
                host_contract=host_contract,
            )
        except Exception:
            self._close_unpublished_session(session, base_session=base_session)
            raise

        previous: DispatchSession | None = None
        with self._lifecycle_lock:
            stale_refresh = (
                self._lifecycle_state != "running"
                or lifecycle_generation != self._lifecycle_generation
                or refresh_sequence != self._runtime_refresh_sequence
            )
            if not stale_refresh:
                previous = self._dispatch_session
                published_generation = self._lifecycle_generation
                handler = PackAPIHandler.canonical_v4_server_handler(
                    panel_auth_manager=self._panel_auth_manager,
                    dispatch_session=session,
                    app_lifecycle_manager=self.app_lifecycle_manager,
                    contract_routes=routes,
                    capability_snapshot_factory=self._capability_snapshot_factory,
                    application_presentation=self._application_presentation,
                    replay_guard=self._replay_guard,
                    operation_journal=self._operation_journal,
                    web_mounts=self._web_mounts,
                    runtime_refresh=self._runtime_refresh_callback(published_generation),
                    workspace_binding_resolver=self._workspace_binding_resolver,
                    packvm_lifecycle=self._packvm_lifecycle,
                    packvm_disabled=self._packvm_disabled,
                    host_contract=host_contract,
                    request_snapshot_source=self._request_snapshot_callback(
                        published_generation
                    ),
                    request_snapshot_owner=self,
                    request_snapshot_generation=published_generation,
                    native_pack_owner_binding=self._native_pack_owner_binding,
                    native_first_setup=self._native_first_setup,
                )
                handler._runtime_port = self.port
                self._dispatch_session = session
                self._dispatch_session_owned_by_server = server_captured_session
                self._contract_routes = routes
                self._host_contract_snapshot = host_contract
                self.handler_class = handler
                if self.server is not None:
                    self.server.RequestHandlerClass = handler
                self._publish_native_provider_runtime(handler, published_generation)
                install_dispatch_session(get_container(), session)
                if previous is not None and previous is not session:
                    self._retired_dispatch_sessions.append(previous)
        if stale_refresh:
            self._close_unpublished_session(session, base_session=base_session)
            return
        if previous is not None and previous is not session:
            self._close_retired_session(previous)
        from .app_lifecycle_manager import mark_runtime_ready

        with self._lifecycle_lock:
            if (
                self._lifecycle_state == "running"
                and lifecycle_generation == self._lifecycle_generation
                and refresh_sequence == self._runtime_refresh_sequence
            ):
                mark_runtime_ready()

    def _close_retired_session(self, session: DispatchSession) -> None:
        """Release a retired capture, retaining ownership until close succeeds."""

        with self._dispatch_cleanup_lock:
            with self._lifecycle_lock:
                if not any(item is session for item in self._retired_dispatch_sessions):
                    return
            close = getattr(session, "close", None)
            try:
                if callable(close):
                    close()
            except Exception:
                with self._lifecycle_lock:
                    if self._lifecycle_state == "stopped":
                        self._lifecycle_state = "drain_failed"
                        self._stop_failed = True
                raise
            with self._lifecycle_lock:
                self._retired_dispatch_sessions = [
                    item for item in self._retired_dispatch_sessions if item is not session
                ]

    def _close_unpublished_session(
        self,
        session: DispatchSession | None,
        *,
        base_session: DispatchSession | None,
    ) -> None:
        """Close a discarded candidate without touching the captured base session."""

        if session is None or session is base_session:
            return
        with self._lifecycle_lock:
            if session is self._dispatch_session:
                return
            if not any(item is session for item in self._retired_dispatch_sessions):
                self._retired_dispatch_sessions.append(session)
        try:
            self._close_retired_session(session)
        except Exception:
            logger.exception("failed to close an unpublished dispatch session")

    def stop(self) -> None:
        """Stop the server and discard its captured handler bindings."""

        owned_dispatch_session: DispatchSession | None = None

        with self._lifecycle_lock:
            if self._lifecycle_state == "stopped" and not self._retired_dispatch_sessions:
                return
            if self._lifecycle_state == "stopping":
                stop_complete = self._stop_complete
                owns_stop = False
                server = None
                thread = None
            else:
                self._lifecycle_state = "stopping"
                self._lifecycle_generation += 1
                self._stop_complete.clear()
                self._stop_failed = False
                stop_complete = self._stop_complete
                owns_stop = True
                server = self.server
                thread = self.thread
                if server is not None:
                    server.stop_accepting_requests()
                dispatch_session = self._dispatch_session
                cancel_pending_reads = getattr(
                    dispatch_session,
                    "cancel_pending_reads",
                    None,
                )
                if callable(cancel_pending_reads):
                    cancel_pending_reads()

        if not owns_stop:
            if not stop_complete.wait(timeout=THREAD_JOIN_TIMEOUT_SECONDS):
                raise RuntimeError("Pack v4 API server stop timed out")
            if self._stop_failed:
                raise RuntimeError("Pack v4 API server teardown incomplete")
            return

        deadline = time.monotonic() + THREAD_JOIN_TIMEOUT_SECONDS
        if server is not None:
            server.request_shutdown()
        if thread is not None:
            thread.join(timeout=max(0.0, deadline - time.monotonic()))
        serving_thread_alive = thread is not None and thread.is_alive()
        drained = True
        diagnostics: dict[str, object] = {
            "serving_thread_alive": serving_thread_alive,
        }
        if server is not None:
            drained = server.wait_for_request_drain(max(0.0, deadline - time.monotonic()))
            diagnostics.update(server.teardown_snapshot())
        with self._runtime_capture_condition:
            while self._active_runtime_captures:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._runtime_capture_condition.wait(remaining)
            drained = drained and self._active_runtime_captures == 0
            diagnostics["active_runtime_captures"] = self._active_runtime_captures

        with self._lifecycle_lock:
            if drained and not serving_thread_alive:
                if server is not None:
                    server.close_handler_slots()
                    server.server_close()
                self._operation_journal.close()
                if self.server is server:
                    self.server = None
                if self.thread is thread:
                    self.thread = None
                self.handler_class = None
                if self._dispatch_session_owned_by_server:
                    owned_dispatch_session = self._dispatch_session
            else:
                self._lifecycle_state = "drain_failed"
                self._stop_failed = True
                self._stop_complete.set()

        if not drained or serving_thread_alive:
            logger.error("Pack v4 API server teardown incomplete: %s", diagnostics)
            raise RuntimeError(f"Pack v4 API server teardown incomplete: {diagnostics}")
        with self._lifecycle_lock:
            retired_sessions = tuple(self._retired_dispatch_sessions)
        for retired in retired_sessions:
            try:
                self._close_retired_session(retired)
            except Exception:
                logger.exception("failed to close a retired dispatch session")
        if owned_dispatch_session is not None:
            close = getattr(owned_dispatch_session, "close", None)
            if callable(close):
                try:
                    close()
                except Exception:
                    logger.exception("failed to close server-owned dispatch session")
                    with self._lifecycle_lock:
                        self._lifecycle_state = "drain_failed"
                        self._stop_failed = True
                        self._stop_complete.set()
                    raise RuntimeError(
                        "Pack v4 API server teardown incomplete"
                    ) from None
        with self._lifecycle_lock:
            if owned_dispatch_session is not None:
                self._dispatch_session = None
                self._dispatch_session_owned_by_server = False
            if self._retired_dispatch_sessions:
                self._lifecycle_state = "drain_failed"
                self._stop_failed = True
                self._stop_complete.set()
                raise RuntimeError("Pack v4 API server teardown incomplete")
            self._lifecycle_state = "stopped"
            self._stop_failed = False
            self._stop_complete.set()
        logger.info("Pack v4 API server stopped")

    def is_running(self) -> bool:
        """Return whether the serving thread is alive."""

        return self.server is not None and self.thread is not None and self.thread.is_alive()


_api_server: PackAPIServer | None = None


def get_pack_api_server() -> PackAPIServer | None:
    """Return the process-local Pack v4 HTTP server, if started."""

    return _api_server


def initialize_pack_api_server(
    host: str = "127.0.0.1",
    port: int = 8765,
    *,
    panel_auth_manager: PanelAuthManager | None = None,
    dispatch_session: DispatchSession | None = None,
    app_lifecycle_manager: LifecyclePort | None = None,
    contract_bindings: tuple[HTTPContractBinding, ...] = (),
    runtime_capture_factory: RuntimeCaptureFactory | None = None,
    capability_snapshot_factory: CapabilitySnapshotFactory | None = None,
    application_presentation: HTTPApplicationPresentation | None = None,
    web_mounts: tuple[WebMountEntry, ...] | None = None,
    workspace_binding_resolver: WorkspaceBindingResolver | None = None,
    packvm_lifecycle: PackVMLifecyclePort | None = None,
    packvm_disabled: bool = False,
    host_contract: Mapping[str, Any] | None = None,
    native_first_setup: bool = False,
) -> PackAPIServer:
    """Replace the process-local server with one verified v4 instance."""

    if packvm_disabled and packvm_lifecycle is not None:
        raise ValueError("PackVM disabled mode cannot own a lifecycle")
    global _api_server
    if _api_server is not None:
        _api_server.stop()
    server = PackAPIServer(
        host=host,
        port=port,
        panel_auth_manager=panel_auth_manager,
        dispatch_session=dispatch_session,
        app_lifecycle_manager=app_lifecycle_manager,
        contract_bindings=contract_bindings,
        runtime_capture_factory=runtime_capture_factory,
        capability_snapshot_factory=capability_snapshot_factory,
        application_presentation=application_presentation,
        web_mounts=web_mounts,
        workspace_binding_resolver=workspace_binding_resolver,
        packvm_lifecycle=packvm_lifecycle,
        packvm_disabled=packvm_disabled,
        host_contract=host_contract,
        native_first_setup=native_first_setup,
    )
    server.start()
    _api_server = server
    return server


def shutdown_pack_api_server() -> None:
    """Stop and forget the process-local Pack v4 HTTP server."""

    global _api_server
    if _api_server is not None:
        _api_server.stop()
        _api_server = None


__all__ = [
    "PackAPIHandler",
    "PackAPIServer",
    "RuntimeHTTPConfig",
    "get_pack_api_server",
    "initialize_pack_api_server",
    "packvm_disabled_capture_factory",
    "shutdown_pack_api_server",
]

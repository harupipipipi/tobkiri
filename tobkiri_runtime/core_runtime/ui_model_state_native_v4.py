"""Bind the signed UI Model State routes to an optional native transport."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from threading import Lock
from time import monotonic
from typing import TYPE_CHECKING, Any, Literal
from weakref import ReferenceType, ref

from tobkiri_host.errors import ProviderExecutionError

from .global_contracts.http_contract_dispatch import HTTPContractBinding

if TYPE_CHECKING:
    from tobkiri_host.broker import RequestEnvelope
    from tobkiri_host.models import RequestContext


PACK = "tobkiri_ui_settings_pack"
READ_FUNCTION = "tobkiri.ui.model-state.read"
WRITE_FUNCTION = "tobkiri.ui.model-state.write"
READ_CONTRACT = "tobkiri.resource.ui.model-state.v1"
WRITE_CONTRACT = "tobkiri.action.ui.model-state.v1"
READ_OPERATION = f"{PACK}.model-state-read"
WRITE_OPERATION = f"{PACK}.model-state-write"
STRATEGY_CATALOG_CONTRACT = "tobkiri.resource.ai.strategy.catalog.v1"
STRATEGY_CATALOG_OPERATION = "rumi_ai_strategy_runtime_pack.ai-strategy.catalog"
MINIMUM_MEMORY = 10 * 1024 * 1024

_WRITE_PAYLOAD_KEYS = frozenset({
    "kind", "value", "expected_revision", "mutation_id",
})


class NativeUiModelStateUnsupported(RuntimeError):
    """The native path declined before a Model State operation was offered."""


class NativeUiModelStateFailure(RuntimeError):
    """A typed Model State rejection returned by the authenticated owner."""

    def __init__(self, code: str) -> None:
        super().__init__(f"native Model State operation failed ({code})")
        if code not in {
            "invalid", "denied", "conflict", "settings-corrupt",
            "recovered-conflict", "recovered-invalid",
        }:
            raise ValueError("native Model State failure code is invalid")
        self.code = code


class NativeUiModelStateRecoveredConflict(RuntimeError):
    """The owner restored backup state and rejected a conflicting mutation."""


class NativeUiModelStateRecoveredInvalid(ValueError):
    """The owner restored backup state and rejected a corrupt receipt."""


class NativeUiModelStatePublicationUnconfirmed(RuntimeError):
    """A permitted Model State write has no confirmed owner result."""


@dataclass(frozen=True)
class NativeUiModelStateRequest:
    """Borrow one authenticated UI Model State request and its live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    method: Literal["read", "write"]
    request: Mapping[str, Any] | None = None
    strategy_catalog: Mapping[str, Any] | None = None
    mark_publication_possible: Callable[[], None] | None = None


NativeUiModelStateTransport = Callable[
    [NativeUiModelStateRequest], Mapping[str, Any]
]


def is_model_state_read(binding: HTTPContractBinding) -> bool:
    """Recognize the one signed HTTP route for model-state reads."""

    if (
        binding.method != "GET"
        or binding.path != "/api/ui/model-state"
        or binding.presentation != "broker_result"
        or binding.application_id != "runtime.tauri.application.default"
        or len(binding.targets) != 1
    ):
        return False
    target = binding.targets[0]
    return (
        target.contribution_id == "defaults.ui.model-state.read"
        and target.contract_id == READ_CONTRACT
        and target.operation_id == READ_OPERATION
        and target.provider_id == target.function_id == READ_FUNCTION
        and not target.allowed_payload_keys
    )


def is_model_state_write(binding: HTTPContractBinding) -> bool:
    """Recognize the one signed HTTP route for model-state writes."""

    if (
        binding.method != "PUT"
        or binding.path != "/api/ui/model-state"
        or binding.presentation != "broker_result"
        or binding.application_id != "runtime.tauri.application.default"
        or len(binding.targets) != 1
    ):
        return False
    target = binding.targets[0]
    return (
        target.contribution_id == "defaults.ui.model-state.write"
        and target.contract_id == WRITE_CONTRACT
        and target.operation_id == WRITE_OPERATION
        and target.provider_id == target.function_id == WRITE_FUNCTION
        and target.allowed_payload_keys == _WRITE_PAYLOAD_KEYS
    )


def model_state_route_method(
    binding: HTTPContractBinding,
) -> Literal["read", "write"] | None:
    """Return the exact UI Model State route operation, if selected."""

    if is_model_state_read(binding):
        return "read"
    if is_model_state_write(binding):
        return "write"
    return None


@dataclass(frozen=True)
class UiModelStateHTTPScope:
    """Retain one authenticated HTTP session and exact serving generation."""

    panel_session_id: str
    session: object
    runtime_instance: str
    assert_current: Callable[[], None]
    method: Literal["read", "write"]
    request: Mapping[str, object]
    normalized_payload: Mapping[str, object]
    _publication_lock: Lock = field(
        default_factory=Lock, init=False, repr=False, compare=False,
    )
    _publication_envelopes: list[RequestEnvelope] = field(
        default_factory=list, init=False, repr=False, compare=False,
    )

    _recovered_rejections: list[
        tuple[RequestEnvelope, ReferenceType[BaseException]]
    ] = field(
        default_factory=list, init=False, repr=False, compare=False,
    )

    def record_recovered_rejection(
        self, envelope: RequestEnvelope, error: BaseException,
    ) -> None:
        """Bind a validated terminal owner rejection to its exact permitted write."""

        self.assert_current()
        with self._publication_lock:
            if (
                not isinstance(error, (
                    NativeUiModelStateRecoveredConflict,
                    NativeUiModelStateRecoveredInvalid,
                ))
                or self.method != "write"
                or not self._publication_envelopes
                or self._publication_envelopes[0] is not envelope
                or envelope.cancellation_requested.is_set()
                or self._recovered_rejections
            ):
                raise PermissionError("UI Model State rejection is no longer available")
            self._recovered_rejections.append((envelope, ref(error)))

    def recovered_rejection(
        self, error: BaseException, *, envelope: RequestEnvelope | None = None,
    ) -> bool:
        """Recognize only this live request's typed terminal exception lineage."""

        try:
            self.assert_current()
        except Exception:
            return False
        with self._publication_lock:
            if not self._recovered_rejections:
                return False
            recorded_envelope, rejection_ref = self._recovered_rejections[0]
            rejection = rejection_ref()
            if (
                rejection is None
                or recorded_envelope.cancellation_requested.is_set()
                or monotonic() >= recorded_envelope.deadline_monotonic
                or (envelope is not None and recorded_envelope is not envelope)
            ):
                return False
            seen: set[int] = set()
            current: BaseException | None = error
            while current is not None and id(current) not in seen:
                if current is rejection:
                    return True
                if type(current) is not ProviderExecutionError:
                    return False
                seen.add(id(current))
                current = current.__cause__
            return False

    def mark_publication_possible(self, envelope: RequestEnvelope) -> None:
        """Mark only this exact write before its native publication permit."""

        with self._publication_lock:
            if (
                self.method != "write"
                or self._publication_envelopes
                or envelope.cancellation_requested.is_set()
            ):
                raise PermissionError("UI Model State publication is no longer permitted")
            self._publication_envelopes.append(envelope)

    def publication_possible(self, envelope: RequestEnvelope) -> bool:
        """Check uncertainty for this exact authenticated Broker envelope."""

        with self._publication_lock:
            return bool(
                self._publication_envelopes
                and self._publication_envelopes[0] is envelope
            )

    def publication_was_possible(self) -> bool:
        """Report whether this request ever offered a write permit."""

        with self._publication_lock:
            return bool(self._publication_envelopes)

    def record_uncertain_publication(self, envelope: RequestEnvelope) -> None:
        """Prevent retries when the native transport lost a write outcome."""

        with self._publication_lock:
            if self.method != "write" or (
                self._publication_envelopes
                and self._publication_envelopes[0] is not envelope
            ):
                raise PermissionError("UI Model State outcome is no longer available")
            if not self._publication_envelopes:
                self._publication_envelopes.append(envelope)


_scope: ContextVar[UiModelStateHTTPScope | None] = ContextVar(
    "native_ui_model_state_http_scope", default=None,
)


@contextmanager
def bind_ui_model_state_http_scope(
    scope: UiModelStateHTTPScope,
) -> Iterator[None]:
    """Bind the request proof only while the ordinary Broker call runs."""

    token = _scope.set(scope)
    try:
        yield
    finally:
        _scope.reset(token)


def current_ui_model_state_http_scope() -> UiModelStateHTTPScope | None:
    """Return the private HTTP proof inherited by a Broker worker."""

    return _scope.get()


def publication_possible(envelope: RequestEnvelope) -> bool:
    """Check whether this exact UI Model State write may have published."""

    scope = current_ui_model_state_http_scope()
    return scope is not None and scope.publication_possible(envelope)


def confirmed_publication_rejection(
    envelope: RequestEnvelope, error: BaseException,
) -> bool:
    """Confirm only this exact permitted write's terminal rejection exception."""

    scope = current_ui_model_state_http_scope()
    return scope is not None and scope.recovered_rejection(
        envelope=envelope, error=error,
    )

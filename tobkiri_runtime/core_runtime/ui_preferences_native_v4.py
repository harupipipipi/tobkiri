"""Bind the signed UI Preferences write to an optional native transport."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from threading import Lock
from typing import TYPE_CHECKING, Any

from .global_contracts.http_contract_dispatch import HTTPContractBinding

if TYPE_CHECKING:
    from tobkiri_host.broker import RequestEnvelope
    from tobkiri_host.models import RequestContext


PACK = "tobkiri_ui_settings_pack"
FUNCTION = "tobkiri.ui.preferences.write"
CONTRACT = "tobkiri.action.ui.preferences.v1"
OPERATION = f"{PACK}.preferences-write"
MINIMUM_MEMORY = 10 * 1024 * 1024
_WRITE_PAYLOAD_KEYS = frozenset({"changes", "expected_revision"})


class NativeUiPreferencesUnsupported(RuntimeError):
    """The native path declined before a Preferences write could be offered."""


class NativeUiPreferencesFailure(RuntimeError):
    """A typed prepublication rejection from the Preferences owner."""

    def __init__(self, code: str) -> None:
        if code not in {"invalid", "denied", "conflict", "settings-corrupt"}:
            raise ValueError("native UI Preferences failure code is invalid")
        super().__init__(f"native UI Preferences write failed ({code})")
        self.code = code


class NativeUiPreferencesPublicationUnconfirmed(RuntimeError):
    """A permitted Preferences write has no confirmed owner result."""


@dataclass(frozen=True)
class NativeUiPreferencesRequest:
    """Borrow one signed Preferences write and its exact live guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    request: Mapping[str, Any]
    confirm_publication: Callable[[], None]


NativeUiPreferencesTransport = Callable[
    [NativeUiPreferencesRequest], Mapping[str, Any]
]


def is_ui_preferences_write(binding: HTTPContractBinding) -> bool:
    """Recognize only the signed UI Preferences write route."""

    if (
        binding.method != "PUT"
        or binding.path != "/api/ui/settings"
        or binding.presentation != "broker_result"
        or binding.application_id != "runtime.tauri.application.default"
        or len(binding.targets) != 1
    ):
        return False
    target = binding.targets[0]
    return (
        target.contribution_id == "defaults.ui.preferences.write"
        and target.contract_id == CONTRACT
        and target.operation_id == OPERATION
        and target.provider_id == target.function_id == FUNCTION
        and target.allowed_payload_keys == _WRITE_PAYLOAD_KEYS
    )


@dataclass(frozen=True)
class UiPreferencesHTTPScope:
    """Retain the authenticated panel session and exact write envelope."""

    panel_session_id: str
    session: object
    runtime_instance: str
    assert_current: Callable[[], None]
    request: Mapping[str, object]
    normalized_payload: Mapping[str, object]
    _publication_lock: Lock = field(
        default_factory=Lock, init=False, repr=False, compare=False,
    )
    _publication_envelopes: list[RequestEnvelope] = field(
        default_factory=list, init=False, repr=False, compare=False,
    )

    def confirm_publication(self, envelope: RequestEnvelope) -> None:
        """Mark this exact live HTTP write before its native permit is sent."""

        self.assert_current()
        with self._publication_lock:
            if (
                self._publication_envelopes
                or envelope.cancellation_requested.is_set()
            ):
                raise PermissionError(
                    "UI Preferences publication is no longer permitted",
                )
            self._publication_envelopes.append(envelope)

    def publication_possible(self, envelope: RequestEnvelope) -> bool:
        """Check publication for this exact authenticated Broker envelope."""

        with self._publication_lock:
            return bool(
                self._publication_envelopes
                and self._publication_envelopes[0] is envelope
            )

    def publication_was_possible(self) -> bool:
        """Report whether this request ever offered a publication permit."""

        with self._publication_lock:
            return bool(self._publication_envelopes)

    def record_uncertain_publication(self, envelope: RequestEnvelope) -> None:
        """Keep the exact Broker envelope uncertain after a lost owner result."""

        with self._publication_lock:
            if (
                self._publication_envelopes
                and self._publication_envelopes[0] is not envelope
            ):
                raise PermissionError("UI Preferences outcome is no longer available")
            if not self._publication_envelopes:
                self._publication_envelopes.append(envelope)


_scope: ContextVar[UiPreferencesHTTPScope | None] = ContextVar(
    "native_ui_preferences_http_scope", default=None,
)


@contextmanager
def bind_ui_preferences_http_scope(
    scope: UiPreferencesHTTPScope,
) -> Iterator[None]:
    """Bind the request proof only while its ordinary Broker call runs."""

    token = _scope.set(scope)
    try:
        yield
    finally:
        _scope.reset(token)


def current_ui_preferences_http_scope() -> UiPreferencesHTTPScope | None:
    """Return the private HTTP proof inherited by the Broker worker."""

    return _scope.get()


def publication_possible(envelope: RequestEnvelope) -> bool:
    """Check uncertainty for this exact UI Preferences Broker envelope."""

    scope = current_ui_preferences_http_scope()
    return scope is not None and scope.publication_possible(envelope)

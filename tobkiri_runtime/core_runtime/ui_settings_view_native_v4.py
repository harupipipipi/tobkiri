"""Bind the signed UI Settings read routes to the native public projection."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Literal

from .global_contracts.http_contract_dispatch import HTTPContractBinding

if TYPE_CHECKING:
    from tobkiri_host.models import RequestContext


PACK = "tobkiri_ui_settings_pack"
SETTINGS_FUNCTION = "tobkiri.ui.settings.read"
CATALOG_FUNCTION = "tobkiri.ui.catalog.read"
CONTRACT = "tobkiri.resource.ui.settings.v1"
SETTINGS_OPERATION = f"{PACK}.settings-read"
CATALOG_OPERATION = f"{PACK}.catalog-read"
MINIMUM_MEMORY = 10 * 1024 * 1024
MAX_INPUT_BYTES = 1024 * 1024
MAX_OUTPUT_BYTES = 4 * 1024 * 1024

NativeUiSettingsViewHTTPRole = Literal["settings", "full-catalog"]
NativeUiSettingsViewRole = Literal["settings", "full-catalog", "reviewer-settings"]
ROLES = ("settings", "full-catalog", "reviewer-settings")
_FAILURE_CODES = frozenset({
    "invalid", "limit-exceeded", "denied", "unavailable",
})


class NativeUiSettingsViewUnsupported(RuntimeError):
    """The native owner requests the original read path for this document."""


class NativeUiSettingsViewFailure(RuntimeError):
    """A known, typed rejection from the native Settings view operation."""

    def __init__(self, code: str) -> None:
        if code not in _FAILURE_CODES:
            raise ValueError("native UI Settings view failure code is invalid")
        super().__init__(f"native UI Settings view failed ({code})")
        self.code = code


@dataclass(frozen=True)
class NativeUiSettingsViewRequest:
    """Borrow a live Settings owner read, its original child result, and guard."""

    context: RequestContext
    runtime_instance: str
    deadline_monotonic: float
    assert_current: Callable[[], None]
    role: NativeUiSettingsViewRole
    input: Mapping[str, Any]


NativeUiSettingsViewTransport = Callable[
    [NativeUiSettingsViewRequest], Mapping[str, Any]
]


def is_ui_settings_view(binding: HTTPContractBinding) -> NativeUiSettingsViewHTTPRole | None:
    """Return the role for either exact signed Settings read route."""

    if (
        binding.method != "GET"
        or binding.presentation != "broker_result"
        or binding.application_id != "runtime.tauri.application.default"
        or len(binding.targets) != 1
    ):
        return None
    target = binding.targets[0]
    common = target.contract_id == CONTRACT
    if (
        common
        and binding.path == "/api/ui/settings"
        and target.contribution_id == "defaults.ui.settings.read"
        and target.operation_id == SETTINGS_OPERATION
        and target.provider_id == target.function_id == SETTINGS_FUNCTION
        and target.allowed_payload_keys == frozenset({"full"})
    ):
        return "settings"
    if (
        common
        and binding.path == "/api/ui/full-catalog"
        and target.contribution_id == "defaults.ui.catalog.read"
        and target.operation_id == CATALOG_OPERATION
        and target.provider_id == target.function_id == CATALOG_FUNCTION
        and not target.allowed_payload_keys
    ):
        return "full-catalog"
    return None


@dataclass(frozen=True)
class UiSettingsViewHTTPScope:
    """Retain the authenticated panel session and exact route role."""

    panel_session_id: str
    session: object
    runtime_instance: str
    assert_current: Callable[[], None]
    role: NativeUiSettingsViewHTTPRole


_scope: ContextVar[UiSettingsViewHTTPScope | None] = ContextVar(
    "native_ui_settings_view_http_scope", default=None,
)


@contextmanager
def bind_ui_settings_view_http_scope(
    scope: UiSettingsViewHTTPScope | None,
) -> Iterator[None]:
    """Bind one admitted Settings route while its Host contribution runs."""

    token = _scope.set(scope)
    try:
        yield
    finally:
        _scope.reset(token)


def current_ui_settings_view_http_scope() -> UiSettingsViewHTTPScope | None:
    """Return the current admitted Settings route scope, if any."""

    return _scope.get()

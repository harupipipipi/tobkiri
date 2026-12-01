"""Host-private, synchronous borrowing for sanitized Provider preparation."""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
import threading
from types import MappingProxyType
from typing import Any

from tobkiri_host.admission import ResourceAmount
from tobkiri_host.models import RequestContext
from tobkiri_protocol.canonical import canonical_digest


FUNCTION = "rumi_provider_registry_pack.provider-configure.prepare"
CONTRACT = "tobkiri.action.ai.provider.registry.manage.v1"
OPERATION = "rumi_provider_registry_pack.provider-configure-prepare"
EXECUTE_FUNCTION = "rumi_provider_registry_pack.provider-configure.execute"
EXECUTE_OPERATION = "rumi_provider_registry_pack.provider-configure"
# Preserve the existing Broker admission amount for native Provider operations.
MINIMUM_PREPARE_MEMORY = 10 * 1024 * 1024
PUBLIC_PREPARE_SOURCE_ERRORS: Mapping[str, tuple[str, str]] = MappingProxyType({
    "provider-prepare-route-changed": ("ValueError", (
        "provider route changed; create a new connection or explicitly "
        "replace model access for the new connection"
    )),
    "provider-prepare-revision-stale": (
        "ProviderRegistryConflict", "provider registry revision is stale",
    ),
    "provider-prepare-profile-invalid": (
        "ValueError", "provider registry profile binding is invalid",
    ),
    "provider-prepare-store-version-invalid": (
        "ValueError", "provider registry store version is invalid",
    ),
    "provider-prepare-store-invalid": (
        "ValueError", "provider registry store is invalid",
    ),
    "provider-prepare-record-invalid": (
        "ValueError", "provider registry record is invalid",
    ),
    "provider-prepare-model-access-invalid": (
        "ValueError", "model access policy schema is invalid",
    ),
})


def public_prepare_source_error(code: str) -> Exception:
    """Restore only the closed original-source errors attested by the native guest."""
    error = PUBLIC_PREPARE_SOURCE_ERRORS.get(code)
    if error is None:
        raise RuntimeError("native public Provider source rejection is invalid")
    kind, message = error
    if kind == "ProviderRegistryConflict":
        from ecosystem.rumi_provider_registry_pack.runtime.registry import (
            ProviderRegistryConflict,
        )

        return ProviderRegistryConflict(message)
    return ValueError(message)

_http_scope: ContextVar[tuple[str, Callable[[], None]] | None] = ContextVar(
    "provider_prepare_http_scope", default=None,
)


class NativeProviderRegistryRequiresLegacyRead(RuntimeError):
    """The joined native operation hit a Registry bound before any writes."""


@contextmanager
def bind_provider_prepare_http_scope(
    instance: str, check: Callable[[], None],
) -> Iterator[None]:
    """Bind the currently serving Host capture through nested Broker work."""
    token = _http_scope.set((instance, check))
    try:
        yield
    finally:
        _http_scope.reset(token)


def current_provider_prepare_http_scope() -> tuple[str, Callable[[], None]] | None:
    """Borrow the original HTTP server lifecycle and its live capture check."""
    return _http_scope.get()


def is_keyless_local(payload: Mapping[str, Any]) -> bool:
    """Select only the original keyless local adapter request shape."""
    return (
        payload.get("protocol") == "local-openai-compatible"
        and payload.get("key_value") == ""
    )


@dataclass(frozen=True)
class NativeProviderPreparePlanner:
    """Trusted Host composition dependency with a declared working-memory bound."""

    memory_bytes: int
    plan: Callable[[NativeProviderPrepareBorrow], Mapping[str, Any]]
    supports_public_prepare: bool = False

    def __post_init__(self) -> None:
        if (
            type(self.memory_bytes) is not int
            or self.memory_bytes < MINIMUM_PREPARE_MEMORY
            or not callable(self.plan)
            or type(self.supports_public_prepare) is not bool
        ):
            raise ValueError("native Provider preparation resource bound is invalid")


class NativeProviderPrepareBorrow:
    """Lend this running operation's original input, admission and live guard."""

    def __init__(
        self,
        *,
        context: RequestContext,
        payload: Mapping[str, Any],
        deadline_monotonic: float,
        resources: ResourceAmount,
        guard: Callable[[], None],
        runtime_instance: str | None = None,
        frozen_plan: Mapping[str, Any] | None = None,
        public_request_digest: str | None = None,
    ) -> None:
        if public_request_digest is not None and (
            frozen_plan is not None
            or payload.get("protocol") not in ("openai-compatible", "anthropic")
            or not isinstance(public_request_digest, str)
            or len(public_request_digest) != 71
            or not public_request_digest.startswith("sha256:")
            or any(c not in "0123456789abcdef" for c in public_request_digest[7:])
        ):
            raise ValueError("native public Provider preparation binding is invalid")
        self._context = context
        self._request = MappingProxyType({
            key: tuple(value) if key == "capabilities" else value
            for key, value in payload.items()
            if key != "key_value" and (
                key != "protocol" or public_request_digest is not None
            )
        })
        self._public_request_digest = public_request_digest
        self._deadline = deadline_monotonic
        self._resources = resources
        self._guard = guard
        self._runtime_instance = runtime_instance
        self._frozen_plan = (
            MappingProxyType({
                key: tuple(value) if key == "credential_scopes" else value
                for key, value in frozen_plan.items()
            }) if frozen_plan is not None else None
        )
        self._thread = threading.get_ident()
        self._active = True

    def assert_current(self) -> None:
        """Recheck admission, dispatched lease, cancellation and Profile custody."""
        if not self._active or self._thread != threading.get_ident():
            raise PermissionError("native Provider preparation borrow is unavailable")
        self._guard()

    @property
    def request(self) -> Mapping[str, Any]:
        """Borrow immutable public fields, keeping original endpoint spelling."""
        self.assert_current()
        return self._request

    @property
    def public_request_digest(self) -> str | None:
        """Return the exact original request digest as public data."""
        self.assert_current()
        return self._public_request_digest

    @property
    def context(self) -> RequestContext:
        """Borrow the original Host-authenticated Profile and request identity."""
        self.assert_current()
        return self._context

    @property
    def deadline_monotonic(self) -> float:
        """Return the original Broker deadline for this invocation."""
        self.assert_current()
        return self._deadline

    @property
    def runtime_instance(self) -> str | None:
        """Identify the live original HTTP server owning the request."""
        self.assert_current()
        return self._runtime_instance

    @property
    def resources(self) -> ResourceAmount:
        """Return the capacity reserved by the original Broker admission."""
        self.assert_current()
        return self._resources

    @property
    def frozen_plan(self) -> Mapping[str, Any] | None:
        """Borrow the exact approved base plan for publication, if present."""
        self.assert_current()
        return self._frozen_plan

    def _close(self) -> None:
        self._active = False


def invoke_native_provider_prepare(
    planner: NativeProviderPreparePlanner,
    borrow: NativeProviderPrepareBorrow,
    *,
    payload: Mapping[str, Any],
    normalized: Mapping[str, Any],
) -> dict[str, Any]:
    """Close the borrow on every exit and accept only the original plan schema."""
    try:
        if borrow.frozen_plan is not None:
            raise PermissionError("native Provider preparation requires an unfrozen request")
        if (
            borrow.public_request_digest is not None
            and not planner.supports_public_prepare
        ):
            raise PermissionError("native public Provider preparation is unavailable")
        plan = dict(planner.plan(borrow))
        borrow.assert_current()
        revision = plan.get("expected_revision")
        expected = _expected_plan(borrow.context, payload, normalized, revision)
        if type(revision) is not int or revision < 0 or plan != expected:
            raise ValueError("native Provider preparation returned an invalid plan")
        return expected
    finally:
        borrow._close()


def _expected_plan(
    context: RequestContext,
    payload: Mapping[str, Any],
    normalized: Mapping[str, Any],
    revision: object,
) -> dict[str, Any]:
    expected = {
        "profile_id": context.profile_id,
        "provider_instance_id": "provider." + normalized["connection_name"],
        "adapter_id": normalized["protocol"],
        "endpoint": normalized["endpoint"],
        "expected_revision": revision,
        "request_digest": canonical_digest(dict(payload)),
    }
    if "capabilities" in normalized:
        expected["credential_scopes"] = sorted(normalized["capabilities"])
    return expected


def invoke_native_provider_commit(
    planner: NativeProviderPreparePlanner,
    borrow: NativeProviderPrepareBorrow,
    *,
    payload: Mapping[str, Any],
    normalized: Mapping[str, Any],
) -> dict[str, Any]:
    """Run one approved native publication, with closed acknowledgement fields."""
    try:
        if not is_keyless_local(payload) or (
            normalized.get("protocol") != "local-openai-compatible"
        ):
            raise PermissionError(
                "native Provider publication requires the keyless local owner"
            )
        frozen = borrow.frozen_plan
        if frozen is None:
            raise PermissionError("native Provider commit requires an approved plan")
        revision = frozen.get("expected_revision")
        expected = _expected_plan(borrow.context, payload, normalized, revision)
        if "credential_scopes" in expected:
            expected["credential_scopes"] = tuple(expected["credential_scopes"])
        if type(revision) is not int or revision < 0 or dict(frozen) != expected:
            raise PermissionError("native Provider approved plan differs")
        result = dict(planner.plan(borrow))
        borrow.assert_current()
        configured = {
            "configured": True,
            "provider_instance_id": expected["provider_instance_id"],
        }
        if result.get("configured") is not True or result != configured:
            raise ValueError("native Provider publication acknowledgement differs")
        return configured
    finally:
        borrow._close()

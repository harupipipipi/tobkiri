"""Live and structural tests for the finite Pack v4 HTTP boundary."""

from __future__ import annotations

import http.client
import json
import logging
import threading
import time
import uuid
from collections.abc import Callable, Iterator, Mapping
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from core_runtime.control_reconciliation_v4 import (
    ControlReconciliationNotFoundError,
    ControlReconciliationConflictError,
    ControlReconciliationStore,
)
from core_runtime.global_contracts.http_contract_dispatch import (
    HTTPContractBinding as FrontendContractBinding,
    HTTPContractTarget,
)
from core_runtime.pack_api_server import (
    MAX_CONCURRENT_REQUESTS,
    PackAPIHandler,
    PackAPIServer,
    RuntimeCaptureInputs,
    RuntimeHTTPConfig,
)
from core_runtime.pack_control_v4 import (
    PackControlConflict,
    PackControlDigestMismatch,
    PackControlOperationNotFound,
    PackControlTimedOut,
    PackControlUnavailable,
    PackControlUnapproved,
)
from core_runtime.panel_auth import PanelAuthManager
from ecosystem.defaultspack.defaultspack.http_surface_presentation import (
    DefaultspackHTTPPresentation,
)
from ecosystem.defaultspack.domain.runtime_v4 import ActivationLockTimeout
from tobkiri_host.errors import BackendUnavailableError, ProviderExecutionError
from tobkiri_protocol.canonical import canonical_digest


class _Dispatch:
    def __init__(self) -> None:
        self.calls: list[tuple[str, str, Mapping[str, object]]] = []
        self.profile_id = "defaults"
        self.profile_revision = "sha256:" + "1" * 64
        self.activation_id = "activation:test-pack-api"
        self.plan_digest = "sha256:" + "2" * 64
        self.security_epoch = 1

    def assert_current(self) -> None:
        """Keep this explicit test capture current for handler auth tests."""

    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: Mapping[str, object],
        *,
        version_range: str = ">=1,<2",
    ) -> Mapping[str, object]:
        self.calls.append((contract_id, operation_id, dict(payload)))
        return {"contract_id": contract_id, "operation_id": operation_id}


class _StartupReadinessDispatch:
    """Record readiness checks without exposing an invocation path."""

    def __init__(
        self,
        *,
        unavailable_requirement: tuple[str, str] | None = None,
    ) -> None:
        self.unavailable_requirement = unavailable_requirement
        self.current_checks = 0
        self.ready_checks: list[tuple[str, str]] = []
        self.invocations = 0
        self.approvals = 0
        self.provisions = 0

    def assert_current(self) -> None:
        self.current_checks += 1

    def assert_operation_ready(self, contract_id: str, operation_id: str) -> None:
        requirement = (contract_id, operation_id)
        self.ready_checks.append(requirement)
        if requirement == self.unavailable_requirement:
            raise BackendUnavailableError("stale helper identity")

    def invoke(self, *args: object, **kwargs: object) -> None:
        del args, kwargs
        self.invocations += 1
        raise AssertionError("startup readiness must not invoke a Pack operation")

    def request_approval(self) -> None:
        self.approvals += 1
        raise AssertionError("startup readiness must not request approval")

    def provision(self) -> None:
        self.provisions += 1
        raise AssertionError("startup readiness must not provision PackVM")


def _startup_readiness_routes() -> dict[tuple[str, str], FrontendContractBinding]:
    """Return one deferred PackVM target and one normal UI target."""

    return {
        (
            "POST",
            "/api/ui/capability/invoke",
        ): FrontendContractBinding(
            method="POST",
            path="/api/ui/capability/invoke",
            presentation="defaultspack",
            targets=(
                HTTPContractTarget(
                    contribution_id="defaults.conversation.complete",
                    contract_id="conversation.turn.v1",
                    operation_id="complete",
                    provider_id="defaultspack.conversation",
                    function_id="defaultspack.conversation",
                ),
                HTTPContractTarget(
                    contribution_id="defaults.dashboard.read",
                    contract_id="defaults.dashboard.v1",
                    operation_id="read",
                    provider_id="defaultspack.dashboard",
                    function_id="defaultspack.dashboard",
                ),
            ),
        )
    }


def test_runtime_startup_readiness_checks_deferred_packvm_without_invocation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Chat readiness selects the deferred backend without invoking it."""

    dispatch = _StartupReadinessDispatch()
    server = PackAPIServer(
        port=0,
        dispatch_session=dispatch,  # type: ignore[arg-type]
        application_presentation=DefaultspackHTTPPresentation(),
    )
    server._contract_routes = _startup_readiness_routes()
    validated: list[object] = []
    monkeypatch.setattr(
        server,
        "_validate_contract_capture",
        lambda *args, **kwargs: validated.append((args, kwargs)),
    )

    server.assert_runtime_startup_ready()

    assert len(validated) == 1
    assert dispatch.current_checks == 1
    assert dispatch.ready_checks == [
        ("conversation.turn.v1", "complete"),
        (
            "tobkiri.resource.application.presentation.v1",
            "defaultspack.presentation.read",
        ),
    ]
    assert dispatch.invocations == 0
    assert dispatch.approvals == 0
    assert dispatch.provisions == 0


def test_runtime_startup_readiness_fails_closed_for_presentation_requirement(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A missing presentation backend blocks chat without side effects."""

    dispatch = _StartupReadinessDispatch(
        unavailable_requirement=(
            "tobkiri.resource.application.presentation.v1",
            "defaultspack.presentation.read",
        )
    )
    server = PackAPIServer(
        port=0,
        dispatch_session=dispatch,  # type: ignore[arg-type]
        application_presentation=DefaultspackHTTPPresentation(),
    )
    server._contract_routes = _startup_readiness_routes()
    monkeypatch.setattr(
        server,
        "_validate_contract_capture",
        lambda *args, **kwargs: None,
    )

    with pytest.raises(BackendUnavailableError, match="stale helper identity"):
        server.assert_runtime_startup_ready()

    assert dispatch.current_checks == 1
    assert dispatch.ready_checks == [
        ("conversation.turn.v1", "complete"),
        (
            "tobkiri.resource.application.presentation.v1",
            "defaultspack.presentation.read",
        ),
    ]
    assert dispatch.invocations == 0
    assert dispatch.approvals == 0
    assert dispatch.provisions == 0


class _TransientLockDispatch(_StartupReadinessDispatch):
    """Fail capture freshness with bounded activation-lock collisions."""

    def __init__(self, *, timeouts: int = 0) -> None:
        super().__init__()
        self.timeouts = timeouts
        self.profile_id = "defaults"
        self.profile_revision = "sha256:" + "1" * 64
        self.activation_id = "activation:test-pack-api"
        self.plan_digest = "sha256:" + "2" * 64
        self.security_epoch = 1

    def assert_current(self) -> None:
        self.current_checks += 1
        if self.current_checks <= self.timeouts:
            raise ActivationLockTimeout("activation process lock deadline exceeded")

    def provider_metadata(
        self, contract_id: str
    ) -> tuple[Mapping[str, object], ...]:
        providers = {
            "conversation.turn.v1": (("defaultspack.conversation", "complete"),),
            "defaults.dashboard.v1": (("defaultspack.dashboard", "read"),),
        }
        return tuple(
            {
                "provider_id": provider_id,
                "operation_id": operation_id,
                "profile_id": self.profile_id,
                "profile_revision": self.profile_revision,
                "activation_id": self.activation_id,
                "plan_digest": self.plan_digest,
            }
            for provider_id, operation_id in providers.get(contract_id, ())
        )


def _install_lock_timeout_classifier(monkeypatch: pytest.MonkeyPatch) -> None:
    """Point the runtime port's timeout classifier at the real error type."""

    from core_runtime import profile_runtime_port

    class _Runtime:
        @staticmethod
        def is_activation_lock_timeout(error: BaseException) -> bool:
            return isinstance(error, ActivationLockTimeout)

    monkeypatch.setattr(profile_runtime_port, "_PROFILE_RUNTIME", _Runtime())


def test_startup_assert_current_retries_transient_activation_lock_timeout(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A writer's bounded hold must not kill the surface before it serves."""

    import core_runtime.pack_api_server as pack_api_server

    _install_lock_timeout_classifier(monkeypatch)
    monkeypatch.setattr(pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_SECONDS", 0.001)
    monkeypatch.setattr(
        pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_MAX_SECONDS", 0.002
    )
    dispatch = _TransientLockDispatch(timeouts=2)
    server = PackAPIServer(port=0, dispatch_session=dispatch)  # type: ignore[arg-type]

    server._assert_session_current(dispatch)

    assert dispatch.current_checks == 3


def test_startup_assert_current_does_not_retry_denials(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A non-timeout capture failure must stay fail-closed immediately."""

    _install_lock_timeout_classifier(monkeypatch)
    dispatch = _TransientLockDispatch()

    def denied() -> None:
        dispatch.current_checks += 1
        raise RuntimeError("captured Profile activation is stale")

    monkeypatch.setattr(dispatch, "assert_current", denied)
    server = PackAPIServer(port=0, dispatch_session=dispatch)  # type: ignore[arg-type]

    with pytest.raises(RuntimeError, match="captured Profile activation is stale"):
        server._assert_session_current(dispatch)

    assert dispatch.current_checks == 1


def test_startup_assert_current_retry_budget_is_bounded(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A permanently contended activation lock still fails inside the budget."""

    import core_runtime.pack_api_server as pack_api_server

    _install_lock_timeout_classifier(monkeypatch)
    monkeypatch.setattr(pack_api_server, "_ASSERT_CURRENT_RETRY_BUDGET_SECONDS", 0.03)
    monkeypatch.setattr(pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_SECONDS", 0.005)
    monkeypatch.setattr(
        pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_MAX_SECONDS", 0.01
    )
    dispatch = _StartupReadinessDispatch()

    def always_locked() -> None:
        dispatch.current_checks += 1
        raise ActivationLockTimeout("activation process lock deadline exceeded")

    monkeypatch.setattr(dispatch, "assert_current", always_locked)
    server = PackAPIServer(port=0, dispatch_session=dispatch)  # type: ignore[arg-type]

    started = time.monotonic()
    with pytest.raises(ActivationLockTimeout, match="deadline exceeded"):
        server._assert_session_current(dispatch)

    assert dispatch.current_checks >= 2
    assert time.monotonic() - started < 5


def test_validate_contract_capture_retries_transient_lock_timeout(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Startup capture validation retries a bounded writer hold end to end."""

    import core_runtime.pack_api_server as pack_api_server

    _install_lock_timeout_classifier(monkeypatch)
    monkeypatch.setattr(pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_SECONDS", 0.001)
    monkeypatch.setattr(
        pack_api_server, "_ASSERT_CURRENT_RETRY_DELAY_MAX_SECONDS", 0.002
    )
    monkeypatch.setattr(
        pack_api_server,
        "capture_host_contract",
        lambda **kwargs: {"contract": "captured"},
    )
    dispatch = _TransientLockDispatch(timeouts=1)
    server = PackAPIServer(
        port=0,
        dispatch_session=dispatch,  # type: ignore[arg-type]
        application_presentation=DefaultspackHTTPPresentation(),
    )

    snapshot = server._validate_contract_capture(dispatch, _startup_readiness_routes())

    assert snapshot == {"contract": "captured"}
    assert dispatch.current_checks == 2


def test_active_profile_registry_store_reuses_only_a_current_capture(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An active registry read must fence its capture without redoing bootstrap."""

    from core_runtime.bootstrap import profile_capture

    calls: list[str] = []
    dispatch = _Dispatch()

    def assert_current() -> None:
        calls.append("assert_current")

    def unexpected_catalog_reload() -> None:
        raise AssertionError("an active handler reloaded the bootstrap catalog")

    monkeypatch.setattr(dispatch, "assert_current", assert_current)
    monkeypatch.setattr(PackAPIHandler, "_dispatch_session", dispatch)
    monkeypatch.setattr(
        profile_capture,
        "host_profile_catalog",
        unexpected_catalog_reload,
    )
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path))

    store = PackAPIHandler._profile_registry_store()

    assert store.user_data_root == tmp_path
    assert calls == ["assert_current"]


def test_profile_registry_store_keeps_control_preparation_and_rejects_stale_capture(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """First-run preparation remains intact and an active stale capture fails closed."""

    from core_runtime.bootstrap import profile_capture

    catalog_calls: list[str] = []

    class ControlDispatch(_Dispatch):
        session_kind = "host_profile_control"

        def assert_current(self) -> None:
            raise AssertionError("control preparation bypassed the catalog")

    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path))
    monkeypatch.setattr(
        profile_capture,
        "host_profile_catalog",
        lambda: catalog_calls.append("host_profile_catalog"),
    )
    monkeypatch.setattr(PackAPIHandler, "_dispatch_session", ControlDispatch())
    PackAPIHandler._profile_registry_store()
    assert catalog_calls == ["host_profile_catalog"]

    class StaleDispatch(_Dispatch):
        def assert_current(self) -> None:
            raise RuntimeError("stale active capture")

    monkeypatch.setattr(PackAPIHandler, "_dispatch_session", StaleDispatch())
    with pytest.raises(RuntimeError, match="stale active capture"):
        PackAPIHandler._profile_registry_store()
    assert catalog_calls == ["host_profile_catalog"]


class _RefreshAuthority:
    """A constructor-only class double; it does not grant Native owner authority."""

    def __init__(self, path: Path) -> None:
        self.path = path


class _RefreshDispatch(_Dispatch):
    def __init__(self, name: str) -> None:
        super().__init__()
        self.name = name
        self.profile_id = "defaults"
        self.plan_digest = "sha256:" + "a" * 64
        self.close_calls = 0
        self.read_fences = 0

    def close(self) -> None:
        self.close_calls += 1

    def cancel_pending_reads(self) -> None:
        self.read_fences += 1


class _Lifecycle:
    def check_setup_status(self) -> dict[str, object]:
        return {"needs_setup": False, "setup_state": "complete"}

    def get_health(self) -> dict[str, object]:
        return {"status": "ok", "runtime_ready": True}


def test_runtime_reconciliation_reuses_verified_ready_capture() -> None:
    class ReadyLifecycle:
        def get_health(self) -> dict[str, object]:
            return {
                "status": "ok",
                "needs_setup": False,
                "runtime_status": "runtime_ready",
                "runtime_ready": True,
            }

    refreshes: list[object] = []
    responses: list[dict[str, object]] = []

    class ReconcileHandler(PackAPIHandler):
        app_lifecycle_manager = ReadyLifecycle()
        _runtime_refresh = staticmethod(refreshes.append)

        def _reset_request_state(self) -> None:
            pass

        def _handle_packvm_acceptance(self, *_args: object) -> bool:
            return False

        def _handle_packvm_lifecycle(self, *_args: object) -> bool:
            return False

        def _handle_contract_request(self, *_args: object) -> bool:
            return False

        def _is_retired_setup_complete_path(self) -> bool:
            return False

        def _check_auth(self, *_args: object) -> bool:
            return True

        def _discard_request_body(self) -> None:
            pass

        def _send_mapping_result(self, result: dict[str, object]) -> None:
            responses.append(result)

    handler = object.__new__(ReconcileHandler)
    handler.path = "/api/setup/runtime/reconcile"
    handler.do_POST()

    assert refreshes == []
    assert responses == [{"state": "runtime_ready", "runtime_ready": True}]


class _PackVMLifecycle:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, object]]] = []

    def prepare(self, *, session_id: str | None = None) -> Mapping[str, object]:
        self.calls.append(("prepare", {}))
        return {
            "instance": "tobkiri-packvm-v4",
            "image_source": "https://images.invalid/pinned.img",
            "image_digest": "sha256:" + "a" * 64,
            "image_size_bytes": 700_000_000,
            "host_free_space_required_bytes": 8_000_000_000,
            "plan_digest": "sha256:" + "b" * 64,
            "ceremony_nonce": "c" * 32,
            "confirmation": "PROVISION tobkiri-packvm-v4 bbbbbbbbbbbb",
        }

    def consent(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]:
        self.calls.append(("consent", dict(payload)))
        return {"consent_id": "packvm-consent.test"}

    def provision(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]:
        self.calls.append(("provision", dict(payload)))
        return {"operation_id": payload["operation_id"], "state": "queued"}

    def doctor(self) -> Mapping[str, object]:
        self.calls.append(("doctor", {}))
        return {"ready": True, "attestation_digest": "sha256:" + "d" * 64}

    def readiness_snapshot(self) -> Mapping[str, object]:
        self.calls.append(("readiness_snapshot", {}))
        return {"ready": False}

    def progress(self, operation_id: str, *, session_id: str | None = None) -> Mapping[str, object]:
        self.calls.append(("progress", {"operation_id": operation_id}))
        if operation_id == "22222222-2222-4222-8222-222222222222":
            return {
                "operation_id": operation_id,
                "operation_kind": "cleanup",
                "state": "succeeded",
            }
        if operation_id == "33333333-3333-4333-8333-333333333333":
            return {
                "operation_id": operation_id,
                "operation_kind": "provision",
                "state": "succeeded",
                "doctor": {"ready": True},
            }
        return {"operation_id": operation_id, "state": "succeeded"}

    def cancel(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]:
        self.calls.append(("cancel", dict(payload)))
        return {"operation_id": payload["operation_id"], "state": "cancelled"}

    def stop(self, payload: Mapping[str, object]) -> Mapping[str, object]:
        self.calls.append(("stop", dict(payload)))
        return {"ready": False}

    def cleanup(
        self, payload: Mapping[str, object], *, session_id: str | None = None
    ) -> Mapping[str, object]:
        self.calls.append(("cleanup", dict(payload)))
        return {
            "operation_id": payload["operation_id"],
            "operation_kind": "cleanup",
            "state": "queued",
        }


def test_profile_activation_refresh_requires_durable_success_result() -> None:
    handler = object.__new__(PackAPIHandler)
    refreshes: list[object] = []
    handler._runtime_refresh = refreshes.append

    handler._refresh_after_operation(
        "profile.change.activate",
        {"state": "error", "code": "UNAPPROVED"},
    )
    assert refreshes == []

    handler._refresh_after_operation(
        "profile.change.activate",
        {"state": "active", "activation_id": "activation.test"},
    )
    assert refreshes == [None]


def test_pack_toggle_waits_for_launcher_host_contract_renewal() -> None:
    handler = object.__new__(PackAPIHandler)
    refreshes: list[object] = []
    handler._runtime_refresh = refreshes.append

    handler._refresh_after_operation("pack.enable", {"enabled": True})
    handler._refresh_after_operation("pack.disable", {"enabled": False})

    assert refreshes == []


@pytest.mark.parametrize(
    ("code", "status"),
    [
        ("UNAPPROVED", 403),
        ("STALE_REVISION", 409),
        ("DIGEST_MISMATCH", 409),
        ("OPERATION_NOT_FOUND", 404),
        ("TIMEOUT", 504),
        ("API_FAILURE", 503),
        ("backend_unavailable", 503),
        ("pack_control_conflict", 409),
        ("pack_control_stale_revision", 409),
        ("pack_control_digest_mismatch", 409),
        ("pack_control_unapproved", 403),
        ("pack_control_unavailable", 503),
        ("pack_control_timeout", 504),
    ],
)
def test_runtime_surface_typed_errors_map_to_semantic_http_status(
    code: str,
    status: int,
) -> None:
    assert (
        PackAPIHandler._contract_result_status(
            {
                "state": "error",
                "code": code,
            }
        )
        == status
    )


@pytest.mark.parametrize(
    ("code", "expected_status"),
    [
        ("UNAPPROVED", 403),
        ("STALE_REVISION", 409),
        ("DIGEST_MISMATCH", 409),
        ("TIMEOUT", 504),
        ("API_FAILURE", 503),
    ],
)
@pytest.mark.parametrize(
    "operation_id",
    [
        "profile.change.activate",
        "approval.revoke",
        "pack.enable",
    ],
)
def test_typed_error_initial_lost_response_and_restart_replay_are_exact(
    tmp_path: Path,
    code: str,
    expected_status: int,
    operation_id: str,
) -> None:
    contract_id = (
        "tobkiri.host.control-presentation.v4"
        if operation_id.startswith("profile.change.")
        else "tobkiri.host.pack-control.v4"
    )
    binding = FrontendContractBinding(
        method="POST",
        path=f"/test/{operation_id}",
        presentation="identity",
        targets=(),
    )
    request_id = "13131313-1313-4313-8313-131313131313"
    session_id = "session-a"
    handler = object.__new__(PackAPIHandler)
    captured: list[tuple[int, str]] = []
    handler._send_response = (  # type: ignore[method-assign]
        lambda response, status=200: captured.append((status, response.to_json()))
    )
    unsafe = {
        "state": "error",
        "code": code,
        "message": "sqlite /private/token.db DigestError token=secret",
        "digest": "sha256:" + "a" * 64,
    }
    safe = handler._safe_contract_result(unsafe)
    store_path = tmp_path / "reconciliation.sqlite3"
    first = ControlReconciliationStore(store_path, instance_id="first")
    first.begin_operation(
        request_id=request_id,
        session_id=session_id,
        operation_id=operation_id,
        contract_id=contract_id,
        request_digest=canonical_digest({"request": "exact"}),
    )
    first.finish_operation(
        request_id,
        session_id=session_id,
        state="failed",
        result=safe,
        safe_error_code=code,
    )
    handler._send_contract_outcome(binding, safe)
    initial = captured[-1]
    handler._send_contract_outcome(binding, safe)
    lost_response_retry = captured[-1]
    first.close()

    restarted = ControlReconciliationStore(store_path, instance_id="restarted")
    restarted.prepare_for_operation()
    replay = restarted.operation_status(request_id, session_id=session_id)
    handler._send_contract_outcome(binding, replay["result"])
    restart_replay = captured[-1]

    assert initial == lost_response_retry == restart_replay
    assert initial[0] == expected_status
    serialized = initial[1].lower()
    for secret in ("sqlite", "/private", "digesterror", "sha256:", "token"):
        assert secret not in serialized
    assert replay["result"] == safe


@pytest.mark.parametrize(
    ("code", "expected_status"),
    [
        ("UNAPPROVED", 403),
        ("STALE_REVISION", 409),
        ("API_FAILURE", 503),
    ],
)
def test_typed_error_outcome_skips_application_presentation(
    code: str,
    expected_status: int,
) -> None:
    """Bounded error results must bypass success-shape presentations.

    Application presentations only project successful payloads; running one
    over a sanitized error result raises and drops the client response.
    """

    handler = object.__new__(PackAPIHandler)
    handler._application_presentation = DefaultspackHTTPPresentation()
    captured: list[tuple[int, str]] = []
    handler._send_response = (  # type: ignore[method-assign]
        lambda response, status=200: captured.append((status, response.to_json()))
    )
    binding = FrontendContractBinding(
        method="GET",
        path="/test/turn-events",
        presentation="turn_events",
        targets=(),
    )
    handler._send_contract_outcome(
        binding,
        {
            "state": "error",
            "code": code,
            "message": "sqlite /private/token.db DigestError token=secret",
        },
    )
    assert captured[-1][0] == expected_status
    payload = json.loads(captured[-1][1])
    assert payload["success"] is False
    assert payload["data"]["state"] == "error"
    assert payload["data"]["code"] == code
    serialized = captured[-1][1].lower()
    for secret in ("sqlite", "/private", "digesterror", "token"):
        assert secret not in serialized


def test_success_outcome_still_runs_application_presentation() -> None:
    """Successful results keep their application presentation projection."""

    handler = object.__new__(PackAPIHandler)
    handler._application_presentation = DefaultspackHTTPPresentation()
    handler._dispatch_session = None
    handler._contract_routes = {}
    captured: list[tuple[int, str]] = []
    handler._send_response = (  # type: ignore[method-assign]
        lambda response, status=200: captured.append((status, response.to_json()))
    )
    binding = FrontendContractBinding(
        method="GET",
        path="/test/turn-events",
        presentation="turn_events",
        targets=(),
    )
    turn = {
        "id": "turn-1",
        "conversation_id": "conversation-1",
        "request_id": "request-1",
        "revision": 1,
        "status": "completed",
        "events": [],
    }
    handler._send_contract_outcome(binding, turn)
    assert captured[-1][0] == 200
    payload = json.loads(captured[-1][1])
    assert payload["success"] is True
    assert payload["data"]["turn_id"] == "turn-1"
    assert payload["data"]["terminal"]["status"] == "completed"


@pytest.mark.parametrize(
    "malformed_turn",
    [
        # Missing every durable identity the projection requires.
        {},
        # Success-typed owner result missing the stable identities the
        # turn_event projection validates first.
        {"status": "running", "revision": 1, "events": []},
        # Identifier fields present but not stable strings.
        {
            "id": None,
            "conversation_id": "conversation-1",
            "request_id": "request-1",
            "revision": 1,
            "status": "running",
            "events": [],
        },
    ],
)
def test_malformed_success_outcome_returns_bounded_error_not_traceback(
    malformed_turn: dict,
) -> None:
    """A rejected projection must not escape the request handler.

    Strict presentations raise ValueError when a success-typed owner result
    lacks stable identities; the outcome path must convert that rejection
    into the same bounded public error envelope used by dispatch failures
    instead of dropping the response and logging a handler traceback.
    """

    handler = object.__new__(PackAPIHandler)
    handler._application_presentation = DefaultspackHTTPPresentation()
    handler._dispatch_session = None
    handler._contract_routes = {}
    captured: list[tuple[int, str]] = []
    handler._send_response = (  # type: ignore[method-assign]
        lambda response, status=200: captured.append((status, response.to_json()))
    )
    binding = FrontendContractBinding(
        method="GET",
        path="/test/turn-events",
        presentation="turn_events",
        targets=(),
    )

    handler._send_contract_outcome(binding, malformed_turn)

    assert len(captured) == 1
    assert captured[0][0] == 503
    payload = json.loads(captured[0][1])
    assert payload["success"] is False
    assert payload["data"]["state"] == "error"
    assert payload["data"]["code"] == "API_FAILURE"
    serialized = captured[0][1].lower()
    for secret in ("turn-1", "conversation-1", "request-1", "stable identities"):
        assert secret not in serialized

    deferred = getattr(handler, "_completed_diagnostic_logs", [])
    assert len(deferred) == 1
    _log, level, message, _args, error = deferred[0]
    assert level == logging.WARNING
    assert "presentation" in message
    assert isinstance(error, ValueError)


@pytest.mark.parametrize(
    ("error_type", "expected_code", "expected_status", "retryable"),
    [
        (PackControlConflict, "STALE_REVISION", 409, False),
        (PackControlDigestMismatch, "DIGEST_MISMATCH", 409, False),
        (PackControlOperationNotFound, "OPERATION_NOT_FOUND", 404, False),
        (PackControlUnapproved, "UNAPPROVED", 403, False),
        (PackControlUnavailable, "API_FAILURE", 503, True),
        (PackControlTimedOut, "TIMEOUT", 504, True),
    ],
)
def test_pack_control_exception_cause_chain_keeps_semantic_status_and_sanitizes(
    error_type: type[Exception],
    expected_code: str,
    expected_status: int,
    retryable: bool,
) -> None:
    """Typed outer failures win over unsafe implementation causes."""

    from core_runtime.pack_api_server import _exception_error_code

    cause = ValueError("sqlite /private/token.db sha256:secret")
    error = error_type("provider-controlled private detail")
    error.__cause__ = cause
    safe = PackAPIHandler._safe_contract_result(
        {"state": "error", "code": _exception_error_code(error), "message": str(error)}
    )

    assert safe["code"] == expected_code
    assert PackAPIHandler._contract_result_status(safe) == expected_status
    assert safe["retryable"] is retryable
    serialized = json.dumps(safe).lower()
    for secret in ("sqlite", "/private", "sha256:", "provider-controlled"):
        assert secret not in serialized


def test_absent_operation_has_distinct_public_code_without_leaking_detail() -> None:
    """Current-root absence is distinct from a cross-session digest mismatch."""

    from core_runtime.pack_api_server import _exception_error_code

    error = ControlReconciliationNotFoundError(
        "sqlite /private/token.db request secret is unknown"
    )
    safe = PackAPIHandler._safe_contract_result(
        {"state": "error", "code": _exception_error_code(error), "message": str(error)}
    )

    assert safe["code"] == "OPERATION_NOT_FOUND"
    assert PackAPIHandler._contract_result_status(safe) == 404
    assert safe["retryable"] is False
    serialized = json.dumps(safe).lower()
    for secret in ("sqlite", "/private", "token", "secret"):
        assert secret not in serialized


def test_provider_wrapper_preserves_inner_pack_control_conflict() -> None:
    """A Broker wrapper must not erase the typed Pack control cause."""

    from core_runtime.pack_api_server import _exception_error_code

    conflict = PackControlConflict("approval_revoked")
    wrapper = ProviderExecutionError("provider failed")
    wrapper.__cause__ = conflict

    assert _exception_error_code(wrapper) == "STALE_REVISION"


def _wrapped_packvm_capacity_error() -> ProviderExecutionError:
    """Reproduce the real allocator refusal and supervisor/Broker wrappers."""

    from ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner import (
        PackVMHostCapacityError,
    )
    from tobkiri_host.errors import SavedTurnRejectedError

    capacity = PackVMHostCapacityError(
        required_bytes=4 * 1024**3,
        available_bytes=3 * 1024**3,
    )
    refusal = SavedTurnRejectedError(
        "allocator /private/path detail stays private",
        error_code=capacity.code,
        terminal_details={
            "required_bytes": capacity.required_bytes,
            "available_bytes": capacity.available_bytes,
        },
    )
    refusal.__cause__ = capacity
    wrapper = ProviderExecutionError("provider-controlled private detail")
    wrapper.__cause__ = refusal
    return wrapper


def test_packvm_capacity_refusal_keeps_typed_http_status_and_bounded_counters() -> None:
    """An internal capacity ValueError must not become client HTTP400."""

    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    error = _wrapped_packvm_capacity_error()
    result = _public_error_result(_exception_error_code(error), error=error)
    safe = PackAPIHandler._safe_contract_result(result, owner_error=True)

    assert safe["code"] == "PACKVM_HOST_CAPACITY_INSUFFICIENT"
    assert PackAPIHandler._contract_result_status(safe) == 503
    assert safe["required_bytes"] == 4 * 1024**3
    assert safe["available_bytes"] == 3 * 1024**3
    assert safe["retryable"] is True
    assert safe["write_set"] == []
    assert "request_id" not in safe
    serialized = json.dumps(safe)
    for private in ("/private", "allocator", "provider-controlled"):
        assert private not in serialized


@pytest.mark.parametrize(
    "details",
    [
        {},
        {"required_bytes": True, "available_bytes": 0},
        {"required_bytes": 2, "available_bytes": False},
        {"required_bytes": 2, "available_bytes": -1},
        {"required_bytes": 2, "available_bytes": 2},
        {"required_bytes": 1 << 53, "available_bytes": 0},
        {"required_bytes": 2, "available_bytes": 0, "path": "/private"},
    ],
)
def test_packvm_capacity_public_details_reject_malformed_or_unbounded_counters(
    details: Mapping[str, object],
) -> None:
    """Only an exact JS-safe owner counter pair may cross the HTTP boundary."""

    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    error = _wrapped_packvm_capacity_error()
    error.__cause__.saved_terminal_details = details
    result = _public_error_result(_exception_error_code(error), error=error)
    safe = PackAPIHandler._safe_contract_result(result, owner_error=True)

    assert safe["code"] == "PACKVM_HOST_CAPACITY_INSUFFICIENT"
    assert PackAPIHandler._contract_result_status(safe) == 503
    assert "required_bytes" not in safe
    assert "available_bytes" not in safe
    assert "/private" not in json.dumps(safe)


@pytest.mark.parametrize(
    "code",
    ["PACKVM_HOST_CAPACITY_INSUFFICIENT", " PACKVM_HOST_CAPACITY_INSUFFICIENT "],
)
def test_packvm_capacity_code_or_provider_payload_cannot_mint_owner_refusal(
    code: str,
) -> None:
    """A copied code and counters do not establish a Host allocation refusal."""

    from core_runtime.pack_api_server import _exception_error_code

    error = ValueError("provider-controlled private detail")
    error.code = code
    assert _exception_error_code(error) == "INVALID_REQUEST"
    safe = PackAPIHandler._safe_contract_result(
        {
            "state": "error",
            "code": error.code,
            "required_bytes": 4 * 1024**3,
            "available_bytes": 3 * 1024**3,
        }
    )
    assert safe["code"] == "API_FAILURE"
    assert "required_bytes" not in safe
    assert "available_bytes" not in safe


def test_packvm_capacity_owner_counters_survive_authenticated_terminal_replay(
    tmp_path: Path,
) -> None:
    """Only the sanitized owner failure is retained in the session-bound journal."""

    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    error = _wrapped_packvm_capacity_error()
    result = _public_error_result(_exception_error_code(error), error=error)
    binding = FrontendContractBinding(
        method="POST",
        path="/test/capacity",
        presentation="identity",
        targets=(),
    )
    handler = object.__new__(PackAPIHandler)
    responses: list[tuple[int, str]] = []
    handler._send_response = (
        lambda response, status=200: responses.append((status, response.to_json()))
    )
    store = ControlReconciliationStore(tmp_path / "reconciliation.sqlite3")
    request_id = str(uuid.uuid4())
    session_id = "session-capacity"
    try:
        store.begin_operation(
            request_id=request_id,
            session_id=session_id,
            operation_id="allocate",
            contract_id="test.packvm.v1",
            request_digest=canonical_digest({"request": "exact"}),
        )
        store.finish_operation(
            request_id,
            session_id=session_id,
            state="failed",
            result=result,
            safe_error_code=str(result["code"]),
        )
        handler._send_contract_outcome(binding, result, owner_error=True)
        record = store.operation_status(request_id, session_id=session_id)
        assert record["state"] == "failed"
        handler._send_contract_outcome(binding, record["result"], owner_error=True)
        assert responses[0] == responses[1]
        assert responses[0][0] == 503
        assert record["result"]["required_bytes"] == 4 * 1024**3
        assert record["result"]["available_bytes"] == 3 * 1024**3
        with pytest.raises(ControlReconciliationConflictError, match="another session"):
            store.operation_status(request_id, session_id="other-session")

        provider_result = {**result, "message": "provider-controlled detail"}
        safe_provider_result = handler._safe_contract_result(provider_result)
        assert safe_provider_result["code"] == "API_FAILURE"
        assert "required_bytes" not in safe_provider_result
        assert "available_bytes" not in safe_provider_result
    finally:
        store.close()


@pytest.mark.parametrize(
    ("outer", "expected_code"),
    [
        (PackControlUnapproved("approval required"), "UNAPPROVED"),
        (PackControlConflict("activation changed"), "STALE_REVISION"),
        (PackControlDigestMismatch("capture changed"), "DIGEST_MISMATCH"),
    ],
)
def test_packvm_capacity_does_not_override_outer_authority_or_binding_denial(
    outer: Exception,
    expected_code: str,
) -> None:
    """Capacity handling preserves the existing typed guard precedence."""

    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    outer.__cause__ = _wrapped_packvm_capacity_error()
    result = _public_error_result(_exception_error_code(outer), error=outer)
    assert result["code"] == expected_code
    assert "required_bytes" not in result
    assert "available_bytes" not in result


@pytest.fixture
def live_server() -> Iterator[tuple[PackAPIServer, _Dispatch]]:
    dispatch = _Dispatch()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=dispatch,
        app_lifecycle_manager=_Lifecycle(),
    )
    server.start()
    try:
        yield server, dispatch
    finally:
        server.stop()


def _request(
    server: PackAPIServer,
    method: str,
    path: str,
    *,
    body: object | None = None,
    headers: Mapping[str, str] | None = None,
) -> tuple[int, dict[str, object], list[tuple[str, str]]]:
    connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
    encoded = None if body is None else json.dumps(body).encode("utf-8")
    request_headers = dict(headers or {})
    if encoded is not None:
        request_headers.setdefault("Content-Type", "application/json")
    connection.request(method, path, body=encoded, headers=request_headers)
    response = connection.getresponse()
    raw = response.read()
    response_headers = response.getheaders()
    connection.close()
    payload = json.loads(raw.decode("utf-8")) if raw else {}
    return response.status, payload, response_headers


def _panel_session(
    server: PackAPIServer,
) -> tuple[str, str, str]:
    origin = f"http://127.0.0.1:{server.port}"
    status, bootstrap, _ = _request(
        server,
        "POST",
        "/api/panel/auth/bootstrap",
        body={},
        headers={"X-Rumi-Desktop-Bootstrap": "verified-desktop"},
    )
    assert status == 200
    code = bootstrap["data"]["code"]
    status, exchange, headers = _request(
        server,
        "POST",
        "/api/panel/auth/exchange",
        body={"code": code},
        headers={"Origin": origin},
    )
    assert status == 200
    cookie = next(value for key, value in headers if key.lower() == "set-cookie")
    return cookie.split(";", 1)[0], exchange["data"]["csrf_token"], origin


def test_host_profile_catalog_uses_authenticated_http_journal_owner(
    tmp_path: Path,
) -> None:
    """A real bootstrap invocation must accept the authenticated HTTP scope."""
    import re
    from types import SimpleNamespace
    from urllib.parse import quote

    from core_runtime.pack_control_v4 import HostProfileControlSession
    from ecosystem.defaultspack.defaultspack.runtime_surface_targets import (
        host_profile_control_bindings,
    )

    scopes: list[str] = []

    class ControlSession(HostProfileControlSession):
        def assert_current(self) -> None:
            pass

        def _catalog_payload(
            self, *, session_id: str, selected_profile_id: str | None,
        ) -> Mapping[str, object]:
            assert selected_profile_id is None
            scopes.append(session_id)
            return {"state": "catalog_ready", "surface": "profiles", "write_set": []}

    session = ControlSession.__new__(ControlSession)
    session._catalog_digest = "sha256:" + "a" * 64
    session._security_epoch = 1
    session._user_data_root = tmp_path
    session._runtime_surface = SimpleNamespace(
        close=lambda: None, cancel_pending_reads=lambda: None,
    )
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=session,
        contract_bindings=host_profile_control_bindings(),
    )
    server.start()
    path = "/api/contracts/defaultspack/" + quote(
        "GET /api/runtime-surface/profiles", safe="",
    )
    try:
        status, _, _ = _request(server, "GET", path)
        assert status == 401
        assert scopes == []
        cookie, _, _ = _panel_session(server)
        headers = {"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())}
        status, body, _ = _request(server, "GET", path, headers=headers)
        assert status == 200
        assert body["data"]["state"] == "catalog_ready"
        assert len(scopes) == 1
        assert re.fullmatch(r"[0-9a-f]{64}", scopes[0])
        assert scopes[0] != cookie.split("=", 1)[1]

        forged_path = "/api/contracts/defaultspack/" + quote(
            "GET /api/runtime-surface/profiles?_session_id=" + "b" * 64,
            safe="",
        )
        status, _, _ = _request(server, "GET", forged_path, headers=headers)
        assert status == 400
        assert len(scopes) == 1
    finally:
        server.stop()


@pytest.mark.parametrize(
    "session_id",
    ["a" * 63, "A" * 64, "a" * 65, "a" * 64 + "." + "b" * 24 + ".1"],
)
def test_host_profile_control_rejects_noncanonical_direct_session(
    session_id: str,
) -> None:
    from core_runtime.pack_control_v4 import (
        CONTROL_PRESENTATION_CONTRACT,
        HostProfileControlSession,
    )

    session = HostProfileControlSession.__new__(HostProfileControlSession)
    with pytest.raises(PackControlUnapproved, match="session binding"):
        session.invoke(
            CONTROL_PRESENTATION_CONTRACT,
            "profile.catalog.read",
            {"_session_id": session_id},
        )


def _wait_for_refreshes(refreshed: list[object], expected: list[object]) -> None:
    """Allow the deferred post-response lifecycle refresh thread to publish."""

    deadline = time.monotonic() + 5
    while refreshed != expected and time.monotonic() < deadline:
        time.sleep(0.01)
    assert refreshed == expected


def _assert_retired_generic_dispatch(
    status: int,
    payload: Mapping[str, object],
) -> None:
    """Assert the typed no-write retirement contract for generic dispatch."""

    assert status == 410
    assert payload["data"] == {
        "api_version": "io.tobkiri.pack-api.v4",
        "state": "legacy_api_retired",
        "retired_route": "/api/v4/dispatch",
        "write_set": [],
    }
    assert payload["error"] == ("Legacy API route is retired; use an exact Pack v4 operation")


def test_packvm_lifecycle_routes_require_auth_csrf_and_fresh_request_id() -> None:
    lifecycle = _PackVMLifecycle()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
        packvm_lifecycle=lifecycle,
    )
    refreshed: list[object] = []
    server._refresh_runtime_capture = lambda session=None: refreshed.append(session)  # type: ignore[method-assign]
    server.start()
    try:
        status, _payload, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/prepare",
            body={},
        )
        assert status == 401
        cookie, csrf, origin = _panel_session(server)
        authenticated = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
        }
        request_id = str(uuid.uuid4())
        status, prepared, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/prepare",
            body={},
            headers={**authenticated, "X-Tobkiri-Request-ID": request_id},
        )
        assert status == 200
        assert prepared["data"]["image_size_bytes"] == 700_000_000
        assert prepared["data"]["host_free_space_required_bytes"] == 8_000_000_000
        assert prepared["data"]["image_digest"] == "sha256:" + "a" * 64

        replay_status, _replay, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/prepare",
            body={},
            headers={**authenticated, "X-Tobkiri-Request-ID": request_id},
        )
        assert replay_status == 409
        assert [call[0] for call in lifecycle.calls].count("prepare") == 1

        consent_body = {
            "plan_digest": prepared["data"]["plan_digest"],
            "ceremony_nonce": prepared["data"]["ceremony_nonce"],
            "confirmation": prepared["data"]["confirmation"],
            "approve_image_download": True,
        }
        status, consent, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/consent",
            body=consent_body,
            headers={
                **authenticated,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200
        status, provisioned, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/provision",
            body={
                "consent_id": consent["data"]["consent_id"],
                "operation_id": "11111111-1111-4111-8111-111111111111",
            },
            headers={
                **authenticated,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200
        assert provisioned["data"]["state"] == "queued"
        assert refreshed == []

        status, progress, _headers = _request(
            server,
            "GET",
            "/api/v4/packvm/progress?operation_id=11111111-1111-4111-8111-111111111111",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert progress["data"]["state"] == "succeeded"

        status, cancelled, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/cancel",
            body={"operation_id": "11111111-1111-4111-8111-111111111111"},
            headers={
                **authenticated,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200
        assert cancelled["data"]["state"] == "cancelled"

        status, doctor, _headers = _request(
            server,
            "GET",
            "/api/v4/packvm/doctor",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert doctor["data"]["ready"] is True
        _wait_for_refreshes(refreshed, [None])

        cleanup_id = "22222222-2222-4222-8222-222222222222"
        status, cleanup, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/cleanup",
            body={
                "confirmation": "DELETE tobkiri-packvm-v4",
                "operation_id": cleanup_id,
                "source_operation_id": None,
            },
            headers={**authenticated, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200
        assert cleanup["data"] == {
            "operation_id": cleanup_id,
            "operation_kind": "cleanup",
            "state": "queued",
        }
        assert refreshed == [None]
        status, cleanup_progress, _headers = _request(
            server,
            "GET",
            f"/api/v4/packvm/progress?operation_id={cleanup_id}",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert cleanup_progress["data"]["state"] == "succeeded"
        _wait_for_refreshes(refreshed, [None, None])
    finally:
        server.stop()


def test_disabled_packvm_doctor_is_unavailable_before_and_after_capture_refresh(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Disabled PackVM Doctor remains authenticated and unavailable after refresh."""
    from types import SimpleNamespace

    user_data = tmp_path / "user_data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    dispatch = _Dispatch()
    dispatch.broker = SimpleNamespace(acceptance_receipts_enabled=True)

    def capture(_active: object | None = None) -> RuntimeCaptureInputs:
        return RuntimeCaptureInputs(tmp_path, tmp_path, ())

    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=dispatch,
        runtime_capture_factory=capture,
        packvm_disabled=True,
    )
    server.start()
    try:
        doctor_path = "/api/v4/packvm/doctor"
        status, response, _ = _request(server, "GET", doctor_path)
        assert status == 401
        assert response.get("data") is None

        cookie, csrf, origin = _panel_session(server)
        read_headers = {"Cookie": cookie, "Origin": origin}
        status, response, _ = _request(
            server, "GET", doctor_path, headers=read_headers
        )
        assert status == 503
        assert response["error"] == "PackVM lifecycle is unavailable"

        post_headers = {
            **read_headers,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        }
        prepare_path = "/api/v4/packvm/prepare"
        status, _, _ = _request(
            server, "POST", prepare_path, body={}, headers=read_headers
        )
        assert status == 401
        status, response, _ = _request(
            server, "POST", prepare_path, body={}, headers=post_headers
        )
        assert status == 503
        assert response["error"] == "PackVM lifecycle is unavailable"

        previous_handler = server.handler_class
        server._refresh_runtime_capture(
            dispatch, lifecycle_generation=server._lifecycle_generation
        )
        assert server.handler_class is not previous_handler

        status, response, _ = _request(server, "GET", doctor_path)
        assert status == 401
        assert response.get("data") is None
        status, response, _ = _request(
            server, "GET", doctor_path, headers=read_headers
        )
        assert status == 503
        assert response["error"] == "PackVM lifecycle is unavailable"
        status, _, _ = _request(
            server, "POST", prepare_path, body={}, headers=post_headers
        )
        assert status == 409
        for operation in ("consent", "provision", "cancel", "stop", "cleanup"):
            status, _, _ = _request(
                server,
                "POST",
                f"/api/v4/packvm/{operation}",
                body={},
                headers={**post_headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            assert status == 503
        status, _, _ = _request(
            server,
            "GET",
            f"/api/v4/packvm/progress?operation_id={uuid.uuid4()}",
            headers=read_headers,
        )
        assert status == 503
        status, _, _ = _request(
            server,
            "POST",
            "/api/internal/packvm-acceptance/run",
            body={"scenario": "dispatch", "nonce": "probe"},
            headers=post_headers,
        )
        assert status == 404
        assert dispatch.calls == []
        assert not user_data.exists()
    finally:
        server.stop()


def test_packvm_doctor_remains_unavailable_without_lifecycle_by_default(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    """Missing production lifecycle keeps its unavailable response."""
    server, _dispatch = live_server
    cookie, _csrf, origin = _panel_session(server)
    status, response, _ = _request(
        server,
        "GET",
        "/api/v4/packvm/doctor",
        headers={"Cookie": cookie, "Origin": origin},
    )
    assert status == 503
    assert response["error"] == "PackVM lifecycle is unavailable"


def test_disabled_packvm_rejects_concrete_lifecycle() -> None:
    """A probe server or Kernel cannot own a concrete PackVM lifecycle."""
    from core_runtime.bootstrap.runtime import Kernel

    lifecycle = _PackVMLifecycle()
    with pytest.raises(ValueError, match="cannot own a lifecycle"):
        PackAPIServer(packvm_disabled=True, packvm_lifecycle=lifecycle)
    with pytest.raises(ValueError, match="cannot own a lifecycle"):
        Kernel(packvm_disabled=True, packvm_lifecycle=lifecycle)
    assert lifecycle.calls == []


def test_disabled_packvm_rejects_backend_factory_during_capture_refresh(
    tmp_path: Path,
) -> None:
    """A refresh cannot publish an app capture that registers a PackVM backend."""
    dispatch = _Dispatch()

    def backend_factory() -> None:
        pytest.fail("disabled PackVM must never invoke the backend factory")

    def capture(_active: object | None = None) -> RuntimeCaptureInputs:
        return RuntimeCaptureInputs(
            tmp_path, tmp_path, (), packvm_backend_factory=backend_factory
        )

    server = PackAPIServer(
        port=0,
        dispatch_session=dispatch,
        runtime_capture_factory=capture,
        packvm_disabled=True,
    )
    server.start()
    try:
        original_handler = server.handler_class
        with pytest.raises(ValueError, match="PackVM capture inputs are unavailable"):
            server._refresh_runtime_capture(
                dispatch, lifecycle_generation=server._lifecycle_generation
            )
        assert server.handler_class is original_handler
    finally:
        server.stop()


def test_packvm_stop_commits_response_before_slow_runtime_refresh() -> None:
    """A stop must not inherit the runtime-capture refresh latency."""

    lifecycle = _PackVMLifecycle()
    refresh_started = threading.Event()
    release_refresh = threading.Event()
    refreshed: list[object] = []

    def slow_refresh(session: object) -> None:
        refresh_started.set()
        assert release_refresh.wait(timeout=2)
        refreshed.append(session)

    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
        packvm_lifecycle=lifecycle,
    )
    server._refresh_runtime_capture = slow_refresh  # type: ignore[method-assign]
    server.start()
    try:
        cookie, csrf, origin = _panel_session(server)
        started = time.monotonic()
        status, payload, _headers = _request(
            server,
            "POST",
            "/api/v4/packvm/stop",
            body={"confirmation": "STOP tobkiri-packvm-v4"},
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        elapsed = time.monotonic() - started
        assert status == 200
        assert payload["data"] == {"ready": False}
        assert refresh_started.wait(timeout=1)
        assert elapsed < 1
    finally:
        release_refresh.set()
        server.stop()

    assert refreshed == [None]


def test_profile_activation_commits_http_and_journal_before_slow_refresh(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A committed Profile activation response is not held by runtime refresh."""
    from urllib.parse import quote

    class ActivatedDispatch(_Dispatch):
        def invoke(
            self,
            contract_id: str,
            operation_id: str,
            payload: Mapping[str, object],
            **kwargs: object,
        ) -> Mapping[str, object]:
            self.calls.append((contract_id, operation_id, dict(payload)))
            return {
                "state": "active",
                "activation_id": "activation:profile-refresh-test",
            }

    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path / "user-data"))
    refresh_started = threading.Event()
    release_refresh = threading.Event()
    refresh_finished = threading.Event()
    refreshed: list[object] = []

    def slow_refresh(_session: object) -> None:
        refresh_started.set()
        try:
            assert release_refresh.wait(timeout=5)
        finally:
            refreshed.append(_session)
            refresh_finished.set()

    binding = FrontendContractBinding(
        method="POST",
        path="/api/test/profile-activate",
        presentation="broker_result",
        application_id="test",
        route_namespace="test",
        targets=(
            HTTPContractTarget(
                contribution_id="test.profile.activate",
                contract_id="tobkiri.host.control-presentation.v4",
                operation_id="profile.change.activate",
                provider_id="test.profile-control",
                function_id="test.profile-control",
            ),
        ),
    )
    dispatch = ActivatedDispatch()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=dispatch,
        contract_bindings=(binding,),
    )
    monkeypatch.setattr(
        server,
        "_validate_contract_capture",
        lambda *_args, **_kwargs: None,
    )
    server._refresh_runtime_capture = slow_refresh  # type: ignore[method-assign]
    request_id = "12121212-1212-4212-8212-121212121212"
    server.start()
    response_executor = ThreadPoolExecutor(max_workers=1)
    try:
        cookie, csrf, origin = _panel_session(server)
        target = quote("POST /api/test/profile-activate", safe="")
        path = "/api/contracts/test/" + target
        response = response_executor.submit(
            _request,
            server,
            "POST",
            path,
            body={},
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": request_id,
            },
        )
        assert refresh_started.wait(timeout=1)
        # This must complete while the refresh callback is still blocked.
        status, payload, _headers = response.result(timeout=1)
        assert status == 200
        assert payload["data"] == {
            "state": "active",
            "activation_id": "activation:profile-refresh-test",
        }
        assert len(dispatch.calls) == 1
        session_id = dispatch.calls[0][2]["_session_id"]
        record = server._operation_journal.operation_status(
            request_id,
            session_id=str(session_id),
        )
        assert record["state"] == "succeeded"
        assert record["result"] == payload["data"]
    finally:
        # The request thread is still finishing its post-response refresh.
        # Release it before server.stop() drains the HTTP worker.
        release_refresh.set()
        server.stop()
        response_executor.shutdown(wait=True)

    assert refresh_finished.is_set()
    assert refreshed == [None]


def test_packvm_refresh_failure_cannot_replace_committed_operation_result() -> None:
    """An uncaught refresh error must not drop a successful lifecycle result."""

    lifecycle = _PackVMLifecycle()
    refreshed: list[object] = []

    def failing_refresh(session: object) -> None:
        refreshed.append(session)
        raise BackendUnavailableError("runtime capture regressed")

    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
        packvm_lifecycle=lifecycle,
    )
    server._refresh_runtime_capture = failing_refresh  # type: ignore[method-assign]
    server.start()
    try:
        cookie, _csrf, origin = _panel_session(server)
        status, doctor, _headers = _request(
            server,
            "GET",
            "/api/v4/packvm/doctor",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert doctor["data"]["ready"] is True
        _wait_for_refreshes(refreshed, [None])

        provision_id = "33333333-3333-4333-8333-333333333333"
        status, progress, _headers = _request(
            server,
            "GET",
            f"/api/v4/packvm/progress?operation_id={provision_id}",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert progress["data"] == {
            "operation_id": provision_id,
            "operation_kind": "provision",
            "state": "succeeded",
            "doctor": {"ready": True},
        }
        _wait_for_refreshes(refreshed, [None, None])

        cleanup_id = "22222222-2222-4222-8222-222222222222"
        status, cleanup_progress, _headers = _request(
            server,
            "GET",
            f"/api/v4/packvm/progress?operation_id={cleanup_id}",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert cleanup_progress["data"]["state"] == "succeeded"
        _wait_for_refreshes(refreshed, [None, None, None])
    finally:
        server.stop()

    assert refreshed == [None, None, None]


@pytest.mark.parametrize("host", ["127.0.0.1", "localhost", "::1"])
def test_runtime_http_config_canonicalizes_loopback(host: str) -> None:
    assert RuntimeHTTPConfig.verify(host, 8765).host == "127.0.0.1"


@pytest.mark.parametrize("host", ["0.0.0.0", "192.0.2.1", "example.com"])
def test_runtime_http_config_rejects_non_loopback(host: str) -> None:
    with pytest.raises(ValueError, match="loopback-only"):
        RuntimeHTTPConfig.verify(host, 8765)


@pytest.mark.parametrize("port", [-1, 65536])
def test_runtime_http_config_rejects_invalid_port(port: int) -> None:
    with pytest.raises(ValueError, match="port"):
        RuntimeHTTPConfig.verify("127.0.0.1", port)


def test_bind_environment_has_no_authority(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("RUMI_API_BIND_ADDRESS", "0.0.0.0")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    assert server.host == "127.0.0.1"


def test_server_construction_without_requests_is_filesystem_immutable(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    user_data = tmp_path / "fresh-home"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))

    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )

    assert server.server is None
    assert not user_data.exists()


def test_server_stop_closes_drained_journal_heartbeat_and_restart_reads_result(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path / "user-data"))
    request_id = "12121212-1212-4212-8212-121212121212"
    first = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    first.start()
    first._operation_journal.begin_operation(
        request_id=request_id,
        session_id="session-a",
        operation_id="profile.change.approve",
        contract_id="tobkiri.host.control-presentation.v4",
        request_digest=canonical_digest({"request_id": request_id}),
    )
    first._operation_journal.finish_operation(
        request_id,
        session_id="session-a",
        state="succeeded",
        result={"state": "approved"},
    )
    heartbeat = first._operation_journal._heartbeat_thread
    first.stop()

    assert heartbeat is not None
    assert not heartbeat.is_alive()
    restarted = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    assert (
        restarted._operation_journal.operation_status(
            request_id,
            session_id="session-a",
        )["state"]
        == "succeeded"
    )


def test_server_stop_reports_bounded_teardown_diagnostics(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A failed drain reports finite serving/request state before raising."""

    monkeypatch.setattr("core_runtime.pack_api_server.THREAD_JOIN_TIMEOUT_SECONDS", 0.01)
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    server.start()
    raw_server = server.server
    assert raw_server is not None
    monkeypatch.setattr(raw_server, "wait_for_request_drain", lambda _timeout: False)

    with pytest.raises(
        RuntimeError,
        match=r"serving_thread_alive.*True.*active_requests.*0",
    ):
        server.stop()

    assert "teardown incomplete" in caplog.text


def test_server_stop_and_restart_fence_pending_runtime_reads() -> None:
    class CancelableDispatch(_Dispatch):
        def __init__(self) -> None:
            super().__init__()
            self.read_fences = 0

        def cancel_pending_reads(self) -> None:
            self.read_fences += 1

    dispatch = CancelableDispatch()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=dispatch,
    )

    server.start()
    server.stop()
    server.start()
    server.stop()

    assert dispatch.read_fences == 2


def test_server_stop_drain_runs_outside_lifecycle_lock() -> None:
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    server.start()
    raw_server = server.server
    assert raw_server is not None
    original_drain = raw_server.wait_for_request_drain
    acquired: list[bool] = []

    def observe_lock(timeout: float) -> bool:
        lock_acquired = server._lifecycle_lock.acquire(blocking=False)
        acquired.append(lock_acquired)
        if lock_acquired:
            server._lifecycle_lock.release()
        return original_drain(timeout)

    raw_server.wait_for_request_drain = observe_lock  # type: ignore[method-assign]
    server.stop()

    assert acquired == [True]


def test_stopped_handler_generation_cannot_publish_runtime_capture() -> None:
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    server.start()
    handler = server.handler_class
    assert handler is not None
    refresh = handler._runtime_refresh
    assert refresh is not None

    server.stop()
    refresh(object())  # type: ignore[arg-type]

    assert server.handler_class is None
    assert server.server is None


def test_native_first_setup_refuses_legacy_install_across_handler_refresh(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """Keep the native launch policy and deny without invoking old Setup."""

    from core_runtime import app_lifecycle_manager
    from core_runtime.bootstrap import profile_capture
    from core_runtime.panel_auth import PanelAuthBinding
    from core_runtime.validation import MAX_REQUEST_BODY_BYTES
    from tobkiri_host import runtime as host_runtime

    class SetupControl(_RefreshDispatch):
        session_kind = "host_profile_control"

        def assert_current(self) -> None:
            raise AssertionError("rejected Setup must not recapture Authority")

    def no_legacy_install(*_args: object, **_kwargs: object) -> None:
        raise AssertionError("rejected Setup must not invoke legacy activation")

    manager = PanelAuthManager(bootstrap_secret="verified-desktop")
    lifecycle = _Lifecycle()
    monkeypatch.setattr(profile_capture, "runtime_user_data_root", lambda: tmp_path)
    monkeypatch.setattr(host_runtime, "install_dispatch_session", lambda *_args: None)
    monkeypatch.setattr(app_lifecycle_manager, "mark_runtime_ready", lambda: None)
    monkeypatch.setattr(PackAPIHandler, "_setup_install_pack", no_legacy_install)
    monkeypatch.setattr(
        PackAPIHandler, "_setup_list_packs", lambda _handler: {"state": "review"}
    )
    monkeypatch.setattr(lifecycle, "check_setup_status", lambda: {"needs_setup": True})
    monkeypatch.setenv("TOBKIRI_NATIVE_FIRST_SETUP", "false")

    initial = SetupControl("initial")
    replacement = SetupControl("replacement")
    replacement.plan_digest = "sha256:" + "b" * 64
    server = PackAPIServer(
        port=0,
        panel_auth_manager=manager,
        dispatch_session=initial,  # type: ignore[arg-type]
        app_lifecycle_manager=lifecycle,
        runtime_capture_factory=_test_runtime_capture_inputs,
        native_first_setup=True,
    )
    server.start()
    try:
        status, listing, _ = _request(server, "GET", "/api/setup/packs")
        assert status == 200
        assert listing["data"] == {"state": "review"}
        monkeypatch.setattr(lifecycle, "check_setup_status", no_legacy_install)
        monkeypatch.setattr(PackAPIHandler, "_setup_list_packs", no_legacy_install)
        handler = server.handler_class
        assert handler is not None
        for session in (initial, replacement):
            if session is replacement:
                assert handler._runtime_refresh is not None
                handler._runtime_refresh(replacement)  # type: ignore[arg-type]
                assert server.handler_class is not handler
            binding = PanelAuthBinding(
                session.profile_id,
                session.profile_revision,
                session.activation_id,
                session.plan_digest,
                session.security_epoch,
            )
            code = manager.issue_login_code(binding)["code"]
            credentials = manager.exchange_code(code, binding)
            assert credentials is not None
            headers = {
                "Cookie": f"rumi_panel_session={credentials['session_id']}",
                "X-Rumi-CSRF": credentials["csrf_token"],
                "Origin": f"http://127.0.0.1:{server.port}",
                "X-Tobkiri-Native-First-Setup": "false",
            }
            install = "/api/setup/packs/install"
            for suffix in ("", "?include_source_additions=true", "?mode=legacy"):
                status, payload, response_headers = _request(
                    server,
                    "POST",
                    install + suffix,
                    body={"native_first_setup": False, "install_defaults_profile": True},
                    headers=headers,
                )
                assert status == 409
                assert payload["data"] == {
                    "state": "activation_denied",
                    "write_set": [],
                }
                assert not any(key.lower() == "set-cookie" for key, _ in response_headers)
            status, _, _ = _request(server, "POST", install, body={})
            assert status == 401
            status, _, _ = _request(
                server,
                "POST",
                install,
                body={},
                headers={**headers, "Origin": "https://example.invalid"},
            )
            assert status == 401
            status, _, _ = _request(
                server,
                "POST",
                install,
                headers={**headers, "Content-Length": str(MAX_REQUEST_BODY_BYTES + 1)},
            )
            assert status == 413
    finally:
        server.stop()


def _prepare_refresh_race(
    server: PackAPIServer,
    monkeypatch: pytest.MonkeyPatch,
) -> int:
    import core_runtime.di_container as di_container_module
    import tobkiri_host.runtime as host_runtime_module

    server._runtime_capture_factory = _test_runtime_capture_inputs
    monkeypatch.setattr(di_container_module, "get_container", object)
    monkeypatch.setattr(
        host_runtime_module,
        "install_dispatch_session",
        lambda _container, _session: None,
    )
    with server._lifecycle_lock:
        server._lifecycle_state = "running"
        server._lifecycle_generation = 41
    return 41


def _test_runtime_capture_inputs(
    _active: object | None = None,
) -> RuntimeCaptureInputs:
    """Provide the app-owned refresh composition required by Host tests."""

    return RuntimeCaptureInputs(
        bundle_root=Path("/bundle"),
        ecosystem_root=Path("/runtime"),
        contract_bindings=(),
    )


def test_server_closes_server_captured_refresh_session_on_stop(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    import core_runtime.authority.v4 as authority_v4
    import core_runtime.bootstrap.production_v4 as production_v4
    import core_runtime.bootstrap.profile_capture as profile_capture

    initial = _RefreshDispatch("initial")
    captured = _RefreshDispatch("captured")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    monkeypatch.setattr(profile_capture, "capture_active_profile", lambda: object())
    monkeypatch.setattr(profile_capture, "runtime_user_data_root", lambda: tmp_path)
    monkeypatch.setattr(authority_v4, "AuthorityStore", _RefreshAuthority)
    monkeypatch.setattr(
        production_v4,
        "capture_production_dispatch",
        lambda *_args, **_kwargs: captured,
    )

    try:
        server._refresh_runtime_capture(None, lifecycle_generation=generation)
        assert server._dispatch_session is captured
        assert server._dispatch_session_owned_by_server is True
        assert initial.close_calls == 1
        assert captured.close_calls == 0
    finally:
        server.stop()

    assert captured.close_calls == 1
    assert server._dispatch_session is None
    assert server._dispatch_session_owned_by_server is False


def test_server_stop_retains_failed_owned_cleanup_for_retry(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured = _RefreshDispatch("captured")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=captured,  # type: ignore[arg-type]
    )
    server.start()
    server._dispatch_session_owned_by_server = True

    def fail_close() -> None:
        raise RuntimeError("cleanup failed")

    monkeypatch.setattr(captured, "close", fail_close)
    with pytest.raises(RuntimeError, match="teardown incomplete"):
        server.stop()
    assert server._lifecycle_state == "drain_failed"
    assert server._dispatch_session is captured
    assert server._dispatch_session_owned_by_server is True
    assert not server.is_running()

    monkeypatch.setattr(captured, "close", lambda: _RefreshDispatch.close(captured))
    server.stop()
    server.stop()
    assert captured.close_calls == 1
    assert server._dispatch_session is None
    assert server._dispatch_session_owned_by_server is False
    assert server._lifecycle_state == "stopped"


def test_server_stop_waiters_wait_for_owned_cleanup(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    captured = _RefreshDispatch("captured")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=captured,  # type: ignore[arg-type]
    )
    server.start()
    server._dispatch_session_owned_by_server = True
    closing = threading.Event()
    release = threading.Event()
    waiting = threading.Event()
    original_wait = server._stop_complete.wait

    def close() -> None:
        closing.set()
        assert release.wait(timeout=5)
        captured.close_calls += 1

    def wait(timeout: float | None = None) -> bool:
        waiting.set()
        return original_wait(timeout)

    monkeypatch.setattr(captured, "close", close)
    monkeypatch.setattr(server._stop_complete, "wait", wait)
    with ThreadPoolExecutor(max_workers=2) as executor:
        first = executor.submit(server.stop)
        try:
            assert closing.wait(timeout=5)
            second = executor.submit(server.stop)
            assert waiting.wait(timeout=5)
            assert not second.done()
            assert server._lifecycle_state == "stopping"
            assert server._dispatch_session is captured
        finally:
            release.set()
        first.result(timeout=5)
        second.result(timeout=5)
    assert captured.close_calls == 1
    assert server._lifecycle_state == "stopped"


def test_server_refresh_reuses_exact_packvm_lifecycle_for_backend_capture(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """A refresh must retain the app-selected backend factory and readiness port."""

    import core_runtime.authority.v4 as authority_v4
    import core_runtime.bootstrap.production_v4 as production_v4
    import core_runtime.bootstrap.profile_capture as profile_capture

    class Lifecycle:
        def readiness_snapshot(self) -> dict[str, object]:
            return {"ready": True}

        def presentation_readiness_reader(
            self,
        ) -> Callable[[], Mapping[str, object]]:
            return self.readiness_snapshot

        def production_backend_registration(self) -> object:
            return object()

    lifecycle = Lifecycle()
    captured = _RefreshDispatch("captured")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=_RefreshDispatch("initial"),  # type: ignore[arg-type]
        packvm_lifecycle=lifecycle,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)

    def app_selected_backend_factory() -> None:
        return None

    def app_capture_inputs(_active: object | None = None) -> RuntimeCaptureInputs:
        del _active
        acceptance_receipts = object()
        return RuntimeCaptureInputs(
            bundle_root=Path("/bundle"),
            ecosystem_root=Path("/runtime"),
            contract_bindings=(),
            packvm_backend_factory=app_selected_backend_factory,
            acceptance_receipts=acceptance_receipts,
        )

    server._runtime_capture_factory = app_capture_inputs
    monkeypatch.setattr(profile_capture, "capture_active_profile", lambda: object())
    monkeypatch.setattr(profile_capture, "runtime_user_data_root", lambda: tmp_path)
    monkeypatch.setattr(authority_v4, "AuthorityStore", _RefreshAuthority)
    seen: dict[str, object] = {}

    def capture(*_args: object, **kwargs: object) -> _RefreshDispatch:
        seen.update(kwargs)
        return captured

    monkeypatch.setattr(production_v4, "capture_production_dispatch", capture)

    try:
        server._refresh_runtime_capture(None, lifecycle_generation=generation)
    finally:
        server.stop()

    assert seen["packvm_provisioner"] is app_selected_backend_factory
    assert seen["acceptance_receipts"] is not None
    readiness = seen["packvm_readiness_reader"]
    assert callable(readiness)
    assert readiness() == {"ready": True}


def test_older_same_generation_refresh_cannot_replace_newer_publish(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    older = _RefreshDispatch("older")
    newer = _RefreshDispatch("newer")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    older_entered = threading.Event()
    release_older = threading.Event()

    def validate(
        session: object,
        _routes: object,
        *,
        host_contract: object = None,
    ) -> None:
        del host_contract
        if session is older:
            older_entered.set()
            assert release_older.wait(2.0)

    monkeypatch.setattr(server, "_validate_contract_capture", validate)
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(
                server._refresh_runtime_capture,
                older,
                lifecycle_generation=generation,
            )
            assert older_entered.wait(2.0)
            server._refresh_runtime_capture(
                newer,
                lifecycle_generation=generation,
            )
            published_handler = server.handler_class
            published_routes = server._contract_routes
            release_older.set()
            pending.result(timeout=2.0)

        assert server._dispatch_session is newer
        assert server.handler_class is published_handler
        assert server._contract_routes is published_routes
        assert initial.close_calls == 1
        assert older.close_calls == 1
        assert newer.close_calls == 0
    finally:
        release_older.set()
        server.stop()


def test_only_latest_of_three_unordered_refreshes_can_publish(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    older = _RefreshDispatch("older")
    middle = _RefreshDispatch("middle")
    latest = _RefreshDispatch("latest")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    entered = {candidate: threading.Event() for candidate in (older, middle)}
    release = {candidate: threading.Event() for candidate in (older, middle)}

    def validate(
        session: object,
        _routes: object,
        *,
        host_contract: object = None,
    ) -> None:
        del host_contract
        if session in entered:
            entered[session].set()
            assert release[session].wait(2.0)

    monkeypatch.setattr(server, "_validate_contract_capture", validate)
    try:
        with ThreadPoolExecutor(max_workers=2) as executor:
            oldest_pending = executor.submit(
                server._refresh_runtime_capture,
                older,
                lifecycle_generation=generation,
            )
            assert entered[older].wait(2.0)
            middle_pending = executor.submit(
                server._refresh_runtime_capture,
                middle,
                lifecycle_generation=generation,
            )
            assert entered[middle].wait(2.0)
            server._refresh_runtime_capture(
                latest,
                lifecycle_generation=generation,
            )
            published_handler = server.handler_class
            published_routes = server._contract_routes
            release[middle].set()
            release[older].set()
            middle_pending.result(timeout=2.0)
            oldest_pending.result(timeout=2.0)

        assert server._dispatch_session is latest
        assert server.handler_class is published_handler
        assert server._contract_routes is published_routes
        assert initial.close_calls == 1
        assert older.close_calls == 1
        assert middle.close_calls == 1
        assert latest.close_calls == 0
    finally:
        release[older].set()
        release[middle].set()
        server.stop()


def test_failed_latest_refresh_invalidates_older_pending_capture(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    older = _RefreshDispatch("older")
    failed = _RefreshDispatch("failed")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    older_entered = threading.Event()
    release_older = threading.Event()

    def validate(
        session: object,
        _routes: object,
        *,
        host_contract: object = None,
    ) -> None:
        del host_contract
        if session is older:
            older_entered.set()
            assert release_older.wait(2.0)
        if session is failed:
            raise RuntimeError("capture failed")

    monkeypatch.setattr(server, "_validate_contract_capture", validate)
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(
                server._refresh_runtime_capture,
                older,
                lifecycle_generation=generation,
            )
            assert older_entered.wait(2.0)
            with pytest.raises(RuntimeError, match="capture failed"):
                server._refresh_runtime_capture(
                    failed,
                    lifecycle_generation=generation,
                )
            release_older.set()
            pending.result(timeout=2.0)

        assert server._dispatch_session is initial
        assert initial.close_calls == 0
        assert older.close_calls == 1
        assert failed.close_calls == 1
    finally:
        release_older.set()
        server.stop()


@pytest.mark.parametrize("retired_kind", ("previous", "unpublished"))
def test_refresh_cleanup_failure_is_retained_until_stop_retries(
    monkeypatch: pytest.MonkeyPatch,
    retired_kind: str,
) -> None:
    initial = _RefreshDispatch("initial")
    candidate = _RefreshDispatch("candidate")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    retired = initial if retired_kind == "previous" else candidate

    def fail_close() -> None:
        raise RuntimeError("cleanup failed")

    monkeypatch.setattr(retired, "close", fail_close)
    if retired_kind == "unpublished":
        def fail_inputs(_active: object | None = None) -> RuntimeCaptureInputs:
            raise RuntimeError("capture inputs failed")

        server._runtime_capture_factory = fail_inputs
    with pytest.raises(RuntimeError):
        server._refresh_runtime_capture(candidate, lifecycle_generation=generation)
    assert server._retired_dispatch_sessions == [retired]
    expected_current = candidate if retired_kind == "previous" else initial
    assert server._dispatch_session is expected_current

    with pytest.raises(RuntimeError, match="teardown incomplete"):
        server.stop()
    assert server._retired_dispatch_sessions == [retired]
    with pytest.raises(RuntimeError, match="teardown is incomplete"):
        server.start()
    monkeypatch.setattr(retired, "close", lambda: _RefreshDispatch.close(retired))
    server.stop()
    server.stop()
    assert retired.close_calls == 1
    assert expected_current.close_calls == 0  # Caller-owned, never server-captured.
    assert server._retired_dispatch_sessions == []
    assert server._lifecycle_state == "stopped"


def test_capture_input_failure_closes_unpublished_candidate(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    failed = _RefreshDispatch("failed")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)

    def fail_capture_inputs(_active: object | None = None) -> RuntimeCaptureInputs:
        del _active
        raise RuntimeError("capture inputs failed")

    server._runtime_capture_factory = fail_capture_inputs
    try:
        with pytest.raises(RuntimeError, match="capture inputs failed"):
            server._refresh_runtime_capture(
                failed,
                lifecycle_generation=generation,
            )

        assert server._dispatch_session is initial
        assert initial.close_calls == 0
        assert failed.close_calls == 1
    finally:
        server.stop()


def test_generation_change_immediately_before_publish_discards_capture(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    candidate = _RefreshDispatch("candidate")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    validation_complete = threading.Event()
    allow_publish = threading.Event()

    def validate(
        _session: object,
        _routes: object,
        *,
        host_contract: object = None,
    ) -> None:
        del host_contract
        validation_complete.set()
        assert allow_publish.wait(2.0)

    monkeypatch.setattr(server, "_validate_contract_capture", validate)
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(
                server._refresh_runtime_capture,
                candidate,
                lifecycle_generation=generation,
            )
            assert validation_complete.wait(2.0)
            with server._lifecycle_lock:
                server._lifecycle_generation += 1
            allow_publish.set()
            pending.result(timeout=2.0)

        assert server._dispatch_session is initial
        assert initial.close_calls == 0
        assert candidate.close_calls == 1
    finally:
        allow_publish.set()
        server.stop()


def test_stop_timeout_blocks_restart_until_pending_capture_is_closed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    initial = _RefreshDispatch("initial")
    stale = _RefreshDispatch("stale")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        dispatch_session=initial,  # type: ignore[arg-type]
    )
    generation = _prepare_refresh_race(server, monkeypatch)
    stale_entered = threading.Event()
    release_stale = threading.Event()

    def validate(
        session: object,
        _routes: object,
        *,
        host_contract: object = None,
    ) -> None:
        del host_contract
        if session is stale:
            stale_entered.set()
            assert release_stale.wait(5.0)

    monkeypatch.setattr(server, "_validate_contract_capture", validate)
    monkeypatch.setattr("core_runtime.pack_api_server.THREAD_JOIN_TIMEOUT_SECONDS", 0.02)
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(
                server._refresh_runtime_capture,
                stale,
                lifecycle_generation=generation,
            )
            assert stale_entered.wait(2.0)
            with pytest.raises(RuntimeError, match="active_runtime_captures.*1"):
                server.stop()
            assert server._lifecycle_state == "drain_failed"
            with pytest.raises(RuntimeError, match="teardown is incomplete"):
                server.start()
            release_stale.set()
            pending.result(timeout=2.0)
            monkeypatch.setattr("core_runtime.pack_api_server.THREAD_JOIN_TIMEOUT_SECONDS", 5)
            server.stop()
            server.start()
            restarted_handler = server.handler_class
            restarted_routes = server._contract_routes

        assert server._dispatch_session is initial
        assert server.handler_class is restarted_handler
        assert server._contract_routes is restarted_routes
        assert stale.close_calls == 1
        assert initial.close_calls == 0
    finally:
        release_stale.set()
        server.stop()


def test_stop_drains_capture_construction_and_unpublished_cleanup(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A candidate not yet returned by its factory still belongs to teardown."""
    import core_runtime.authority.v4 as authority_v4
    import core_runtime.bootstrap.production_v4 as production_v4
    import core_runtime.bootstrap.profile_capture as profile_capture

    initial = _RefreshDispatch("initial")
    candidate = _RefreshDispatch("candidate")
    server = PackAPIServer(port=0, dispatch_session=initial)
    generation = _prepare_refresh_race(server, monkeypatch)
    server._dispatch_session_owned_by_server = True
    building, release_build = threading.Event(), threading.Event()
    closing, release_close = threading.Event(), threading.Event()
    draining = threading.Event()
    condition_wait = server._runtime_capture_condition.wait

    def capture(*_args, **_kwargs):
        building.set()
        assert release_build.wait(5)
        return candidate

    def close() -> None:
        closing.set()
        assert release_close.wait(5)
        candidate.close_calls += 1

    def wait(timeout=None):
        draining.set()
        return condition_wait(timeout)

    monkeypatch.setattr(profile_capture, "capture_active_profile", object)
    monkeypatch.setattr(authority_v4, "AuthorityStore", lambda _path: object())
    monkeypatch.setattr(production_v4, "capture_production_dispatch", capture)
    monkeypatch.setattr(candidate, "close", close)
    monkeypatch.setattr(server._runtime_capture_condition, "wait", wait)
    with ThreadPoolExecutor(max_workers=2) as executor:
        refresh = executor.submit(
            server._refresh_runtime_capture, lifecycle_generation=generation,
        )
        try:
            assert building.wait(2)
            stopped = executor.submit(server.stop)
            assert draining.wait(2)
            assert not stopped.done()
            assert initial.close_calls == 0
            release_build.set()
            assert closing.wait(2)
            assert not stopped.done()
            assert initial.close_calls == 0
            assert server._lifecycle_state == "stopping"
        finally:
            release_build.set()
            release_close.set()
        refresh.result(timeout=2)
        stopped.result(timeout=2)
    assert candidate.close_calls == initial.close_calls == 1
    assert server._retired_dispatch_sessions == []
    assert server._lifecycle_state == "stopped"


def test_capture_factory_failure_releases_stop_drain_slot(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Failed construction cannot leave a phantom in-flight capture."""
    initial = _RefreshDispatch("initial")
    server = PackAPIServer(port=0, dispatch_session=initial)
    generation = _prepare_refresh_race(server, monkeypatch)

    def fail_inputs():
        raise RuntimeError("capture input failed")

    server._runtime_capture_factory = fail_inputs
    with pytest.raises(RuntimeError, match="capture input failed"):
        server._refresh_runtime_capture(initial, lifecycle_generation=generation)
    server.stop()
    assert server._lifecycle_state == "stopped"
    assert initial.close_calls == 0


def test_double_stop_and_restart_remain_bounded() -> None:
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )

    started = time.monotonic()
    server.start()
    server.stop()
    server.stop()
    server.start()
    server.stop()

    assert time.monotonic() - started < 5.0


def test_request_threads_are_bounded_and_overflow_gets_backpressure() -> None:
    entered = 0
    entered_lock = threading.Lock()
    release = threading.Event()

    class BlockingLifecycle(_Lifecycle):
        def get_health(self) -> dict[str, object]:
            nonlocal entered
            with entered_lock:
                entered += 1
            release.wait()
            return super().get_health()

    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        app_lifecycle_manager=BlockingLifecycle(),
    )
    server.start()
    request_count = MAX_CONCURRENT_REQUESTS + 8
    try:
        with ThreadPoolExecutor(max_workers=request_count) as executor:
            pending = [
                executor.submit(_request, server, "GET", "/health")
                for _index in range(request_count)
            ]
            deadline = time.monotonic() + 5.0
            while entered < MAX_CONCURRENT_REQUESTS and time.monotonic() < deadline:
                time.sleep(0.01)
            assert entered == MAX_CONCURRENT_REQUESTS
            assert server.server is not None
            assert server.server._active_requests == MAX_CONCURRENT_REQUESTS
            overflow_deadline = time.monotonic() + 2.0
            while (
                not any(future.done() for future in pending)
                and time.monotonic() < overflow_deadline
            ):
                time.sleep(0.01)
            assert any(future.done() for future in pending)
            release.set()
            statuses = [future.result(timeout=5.0)[0] for future in pending]
        assert statuses.count(503) >= 1
        assert set(statuses) <= {200, 503}
    finally:
        release.set()
        server.stop()


def test_packvm_failure_before_authorization_does_not_initialize_journal(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    user_data = tmp_path / "fresh-home"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    lifecycle = _PackVMLifecycle()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
        packvm_lifecycle=lifecycle,
    )
    server.start()
    try:
        status, _, _ = _request(
            server,
            "POST",
            "/api/v4/packvm/prepare",
            body={},
        )
        assert status == 401
        assert lifecycle.calls == []
        assert not user_data.exists()
    finally:
        server.stop()


def test_production_handler_has_no_legacy_route_state() -> None:
    for name in (
        "approval_manager",
        "internal_token",
        "load_api_routes",
        "load_pack_routes",
        "load_pre_auth_routes",
        "load_web_mounts",
        "_api_route_exact",
        "_pack_routes",
        "_pre_auth_table",
        "_web_mounts",
    ):
        assert not hasattr(PackAPIHandler, name)


@pytest.mark.parametrize(
    "method, path",
    [
        ("GET", "/api/packs"),
        ("GET", "/api/authority/events"),
        ("GET", "/api/runtime/available"),
        ("POST", "/api/packs/scan"),
        ("POST", "/api/routes/reload"),
        ("PUT", "/api/packs/example"),
        ("DELETE", "/api/packs/example"),
        ("PATCH", "/api/packs/example"),
    ],
)
def test_legacy_api_roots_have_one_typed_retirement(
    live_server: tuple[PackAPIServer, _Dispatch],
    method: str,
    path: str,
) -> None:
    server, _ = live_server
    status, payload, _ = _request(
        server,
        method,
        path,
        body={} if method != "GET" else None,
        headers={"Authorization": "Bearer formerly-valid-root"},
    )
    assert status == 410
    assert payload["data"] == {
        "api_version": "io.tobkiri.pack-api.v4",
        "state": "legacy_api_retired",
        "retired_route": path,
        "write_set": [],
    }


@pytest.mark.parametrize(
    "method",
    ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"],
)
def test_setup_complete_is_method_independent_410_no_write(
    live_server: tuple[PackAPIServer, _Dispatch],
    method: str,
) -> None:
    server, _ = live_server
    status, payload, _ = _request(
        server,
        method,
        "/api/setup/complete",
        body={"username": "must-not-write"} if method != "GET" else None,
        headers={"Authorization": "Bearer formerly-valid-root"},
    )
    assert status == 410
    assert payload["data"]["state"] == "legacy_setup_retired"
    assert payload["data"]["write_set"] == []


def test_setup_complete_head_uses_header_only_410_semantics(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
    connection.request(
        "HEAD",
        "/api/setup/complete",
        headers={"Authorization": "Bearer formerly-valid-root"},
    )
    response = connection.getresponse()
    assert response.status == 410
    assert response.getheader("Content-Type") == "application/json; charset=utf-8"
    assert int(response.getheader("Content-Length", "0")) > 0
    assert response.read() == b""
    connection.close()


def test_setup_complete_query_is_retired_but_trailing_slash_is_absent(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    status, payload, _ = _request(
        server,
        "GET",
        "/api/setup/complete?source=legacy",
    )
    assert status == 410
    assert payload["data"]["retired_route"] == "/api/setup/complete"
    status, payload, _ = _request(server, "GET", "/api/setup/complete/")
    assert status == 404
    assert payload["error"] == "Not found"


@pytest.mark.parametrize(
    "path",
    [
        "/api//setup/complete",
        "/api/setup/./complete",
        "/api/setup/%63omplete",
        "/api/setup/complete%2F",
    ],
)
def test_setup_complete_noncanonical_variants_remain_absent(
    live_server: tuple[PackAPIServer, _Dispatch],
    path: str,
) -> None:
    server, _ = live_server
    status, _, _ = _request(server, "GET", path)
    assert status == 404


def test_setup_complete_method_matrix_is_filesystem_immutable_across_restart(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    user_data = tmp_path / "fresh-home"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified"),
    )
    try:
        for _cycle in (1, 2):
            server.start()
            for method in ("GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"):
                status, payload, _ = _request(
                    server,
                    method,
                    "/api/setup/complete?invalid_credential=yes",
                    body={"mutation": True} if method != "GET" else None,
                    headers={"Authorization": "Bearer invalid"},
                )
                assert status == 410
                assert payload["data"]["write_set"] == []
            server.stop()
        assert not user_data.exists()
        assert list(tmp_path.iterdir()) == []
    finally:
        server.stop()


def test_unknown_api_route_is_physically_absent(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    status, payload, _ = _request(server, "GET", "/api/setup/unknown")
    assert status == 404
    assert payload["error"] == "Not found"


def test_health_is_public_and_typed(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, dispatch = live_server
    status, payload, _ = _request(server, "GET", "/health")
    assert status == 200
    assert payload["data"] == {
        "status": "ok",
        "runtime_ready": True,
        "profile_id": dispatch.profile_id,
        "profile_revision": dispatch.profile_revision,
        "activation_id": dispatch.activation_id,
        "plan_digest": dispatch.plan_digest,
        "saved_turn_store_id": canonical_digest([
            "tobkiri.saved-turn-store.v1",
            str((server._operation_journal.path.parent.parent / "packs"
                 / "rumi_turn_runtime_pack" / "profiles" / dispatch.profile_id
                 / "turns.sqlite3").resolve()),
        ]),
    }


@pytest.mark.parametrize("packvm_disabled", [False, True])
def test_health_reports_packvm_disabled_only_from_server_configuration(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    packvm_disabled: bool,
) -> None:
    """Health exposes only the sealed PackVM deployment setting."""
    import hashlib
    import hmac

    class LifecycleWithStaleMode(_Lifecycle):
        def get_health(self) -> dict[str, object]:
            return {
                **super().get_health(),
                "packvm_disabled": not packvm_disabled,
                "desktop_packvm_disabled_response": "fake-mode-proof",
            }

    secret = "verified-desktop"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path))
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret=secret),
        dispatch_session=_Dispatch(),
        app_lifecycle_manager=LifecycleWithStaleMode(),
        packvm_disabled=packvm_disabled,
    )
    server.start()
    try:
        status, payload, _ = _request(server, "GET", "/health")

        assert status == 200
        health = payload["data"]
        assert isinstance(health, dict)
        if packvm_disabled:
            assert health["packvm_disabled"] is True
        else:
            assert "packvm_disabled" not in health
        assert "desktop_packvm_disabled_response" not in health

        challenge = "fresh-launcher-challenge"
        status, payload, _ = _request(
            server, "GET", "/health",
            headers={"X-Rumi-Desktop-Health-Challenge": challenge},
        )
        assert status == 200
        health = payload["data"]
        expected = hmac.new(secret.encode(), challenge.encode(), hashlib.sha256)
        assert health["desktop_challenge_response"] == expected.hexdigest()
        if packvm_disabled:
            key = hmac.digest(
                b"tobkiri.desktop-health.packvm-disabled.v1", secret.encode(), "sha256"
            )
            expected_mode_proof = hmac.new(key, challenge.encode(), hashlib.sha256)
            assert health["desktop_packvm_disabled_response"] == expected_mode_proof.hexdigest()
        else:
            assert "desktop_packvm_disabled_response" not in health
    finally:
        server.stop()


def test_health_shares_capture_between_readiness_and_identity_only_within_request(
    live_server: tuple[PackAPIServer, _Dispatch],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime.bootstrap import profile_capture

    server, dispatch = live_server
    scopes: list[object] = []

    def health(_self: _Lifecycle) -> dict[str, object]:
        scopes.append(profile_capture._PROFILE_CAPTURE_SCOPE.get())
        return {"status": "ok", "runtime_ready": True}

    def assert_current() -> None:
        scopes.append(profile_capture._PROFILE_CAPTURE_SCOPE.get())

    monkeypatch.setattr(_Lifecycle, "get_health", health)
    monkeypatch.setattr(dispatch, "assert_current", assert_current)
    for _ in range(2):
        assert _request(server, "GET", "/health")[0] == 200
    assert len(scopes) == 4
    assert scopes[0] is not None and scopes[0] is scopes[1]
    assert scopes[2] is not None and scopes[2] is scopes[3]
    assert scopes[0] is not scopes[2]
    assert profile_capture._PROFILE_CAPTURE_SCOPE.get() is None


def test_panel_bootstrap_rejects_wrong_secret(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    status, _, _ = _request(
        server,
        "POST",
        "/api/panel/auth/bootstrap",
        body={},
        headers={"X-Rumi-Desktop-Bootstrap": "wrong"},
    )
    assert status == 401



@pytest.mark.parametrize("refresh_fails", [False, True])
def test_authenticated_bootstrap_refreshes_stale_capture_without_issuing_old_code(
    live_server: tuple[PackAPIServer, _Dispatch],
    monkeypatch: pytest.MonkeyPatch,
    refresh_fails: bool,
) -> None:
    """Only authenticated retry may recover; no stale identity gets a code."""
    import core_runtime.di_container as di_container_module
    import tobkiri_host.runtime as host_runtime_module

    server, stale = live_server
    current = _Dispatch()
    current.activation_id = "activation:successor"
    refreshes: list[object] = []
    refresh_done = threading.Event()
    server._runtime_capture_factory = _test_runtime_capture_inputs
    monkeypatch.setattr(di_container_module, "get_container", object)
    monkeypatch.setattr(
        host_runtime_module, "install_dispatch_session", lambda *_args: None
    )

    def reject_stale() -> None:
        raise RuntimeError("execution identity changed")

    def refresh(session: object) -> None:
        try:
            refreshes.append(session)
            if refresh_fails:
                raise RuntimeError("Host contract identity mismatch")
            server._refresh_runtime_capture(
                current, lifecycle_generation=server._lifecycle_generation
            )
        finally:
            refresh_done.set()

    monkeypatch.setattr(stale, "assert_current", reject_stale)
    assert server.handler_class is not None
    monkeypatch.setattr(server.handler_class, "_runtime_refresh", staticmethod(refresh))
    for secret, expected_refreshes in [("wrong", []), ("verified-desktop", [None])]:
        status, payload, _ = _request(
            server, "POST", "/api/panel/auth/bootstrap", body={},
            headers={"X-Rumi-Desktop-Bootstrap": secret},
        )
        assert status == 401
        assert payload["data"] is None
        if expected_refreshes:
            assert refresh_done.wait(5)
        assert refreshes == expected_refreshes
    if not refresh_fails:
        cookie, _, _ = _panel_session(server)
        assert cookie.startswith("rumi_panel_session=")
        assert server._dispatch_session is current
        assert refreshes == [None]


def test_panel_auth_shell_waits_for_dom_before_touching_body(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    """Serve the real unauthenticated panel shell with a usable DOM boundary."""

    server, _ = live_server
    connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
    connection.request("GET", "/panel/?code=one-time-bootstrap")
    response = connection.getresponse()
    document = response.read().decode("utf-8")
    content_type = response.getheader("Content-Type")
    connection.close()

    assert response.status == 200
    assert content_type == "text/html; charset=utf-8"
    assert document.startswith("<!doctype html>")
    event_boundary = "document.addEventListener('DOMContentLoaded',()=>{"
    assert event_boundary in document
    for dom_lookup in (
        "document.getElementById('request')",
        "document.getElementById('status')",
        "document.getElementById('origin')",
    ):
        assert document.index(event_boundary) < document.index(dom_lookup)
    assert document.endswith("</script></body></html>")


@pytest.mark.parametrize(
    "document_marker", ["", "A" * 40], ids=["regular", "core-main-document"]
)
def test_profile_screen_bootstrap_preserves_exact_captured_route(
    tmp_path: Path,
    document_marker: str,
) -> None:
    """A Shell deep link exchanges its code before serving the Profile SPA."""

    web_root = tmp_path / "ui"
    web_root.mkdir()
    (web_root / "shell.html").write_text("profile application", encoding="utf-8")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
        web_mounts=(
            {
                "path_prefix": "/p",
                "web_root": web_root,
                "spa_fallback": True,
                "index_file": "shell.html",
                "auth_required": True,
                "auth_bootstrap": True,
            },
        ),
    )
    server.start()
    try:
        status, bootstrap, _ = _request(
            server,
            "POST",
            "/api/panel/auth/bootstrap",
            body={},
            headers={"X-Rumi-Desktop-Bootstrap": "verified-desktop"},
        )
        assert status == 200
        code = str(bootstrap["data"]["code"])

        for rejected_path in (
            f"/p?code={code}",
            f"/p/other/chat?code={code}",
            f"/p/defaults-other/chat?code={code}",
        ):
            connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
            connection.request("GET", rejected_path)
            response = connection.getresponse()
            response.read()
            connection.close()
            assert response.status == 401

        target = "/p/defaults/chat"
        bootstrap_path = f"{target}?code={code}"
        if document_marker:
            marker = f"__tobkiri_shell_document={document_marker}"
            target += f"?{marker}"
            bootstrap_path += f"&{marker}"
        connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
        connection.request("GET", bootstrap_path)
        response = connection.getresponse()
        document = response.read().decode("utf-8")
        connection.close()
        assert response.status == 200
        assert f'location.replace("{target}")' in document
        assert "data?.csrf_token||!data?.journal_scope" in document
        assert (
            "sessionStorage.setItem('tobkiri-panel-journal-scope-v1',"
            "data.journal_scope)"
        ) in document
        assert code not in document

        origin = f"http://127.0.0.1:{server.port}"
        status, _exchange, headers = _request(
            server,
            "POST",
            "/api/panel/auth/exchange",
            body={"code": code},
            headers={"Origin": origin},
        )
        assert status == 200
        cookie = next(
            value for key, value in headers if key.lower() == "set-cookie"
        ).split(";", 1)[0]
        connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
        connection.request("GET", target, headers={"Cookie": cookie})
        response = connection.getresponse()
        assert response.read() == b"profile application"
        connection.close()
        assert response.status == 200
    finally:
        server.stop()


def test_approval_bootstrap_preserves_request_id_and_strips_code(
    tmp_path: Path,
) -> None:
    """The approval bootstrap redirect keeps non-code params and cleans the URL."""

    web_root = tmp_path / "ui"
    web_root.mkdir()
    (web_root / "shell.html").write_text("approval application", encoding="utf-8")
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
        web_mounts=(
            {
                "path_prefix": "/approval",
                "web_root": web_root,
                "spa_fallback": True,
                "index_file": "shell.html",
                "auth_required": True,
                "auth_bootstrap": True,
            },
        ),
    )
    server.start()
    try:
        status, bootstrap, _ = _request(
            server,
            "POST",
            "/api/panel/auth/bootstrap",
            body={},
            headers={"X-Rumi-Desktop-Bootstrap": "verified-desktop"},
        )
        assert status == 200
        code = str(bootstrap["data"]["code"])

        connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=5)
        connection.request(
            "GET",
            f"/approval?request_id=req-1&code={code}",
        )
        response = connection.getresponse()
        document = response.read().decode("utf-8")
        connection.close()
        assert response.status == 200
        assert 'location.replace("/approval?request_id=req-1")' in document

        origin = f"http://127.0.0.1:{server.port}"
        status, _exchange, headers = _request(
            server,
            "POST",
            "/api/panel/auth/exchange",
            body={"code": code},
            headers={"Origin": origin},
        )
        assert status == 200
        cookie = next(
            value for key, value in headers if key.lower() == "set-cookie"
        ).split(";", 1)[0]

        for url, expected in (
            (f"/approval?request_id=req-1&code={code}", "/approval?request_id=req-1"),
            (f"/approval?code={code}", "/approval"),
        ):
            connection = http.client.HTTPConnection(
                "127.0.0.1", server.port, timeout=5
            )
            connection.request("GET", url, headers={"Cookie": cookie})
            response = connection.getresponse()
            document = response.read().decode("utf-8")
            assert response.status == 200
            assert "/api/panel/auth/exchange" in document
            assert f"location.replace({json.dumps(expected)})" in document
            assert code not in document
            connection.close()

        connection = http.client.HTTPConnection(
            "127.0.0.1", server.port, timeout=5
        )
        connection.request(
            "GET",
            "/approval?request_id=req-1",
            headers={"Cookie": cookie},
        )
        response = connection.getresponse()
        assert response.read() == b"approval application"
        connection.close()
        assert response.status == 200
    finally:
        server.stop()


def test_panel_exchange_rejects_foreign_origin(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    status, bootstrap, _ = _request(
        server,
        "POST",
        "/api/panel/auth/bootstrap",
        body={},
        headers={"X-Rumi-Desktop-Bootstrap": "verified-desktop"},
    )
    assert status == 200
    status, _, _ = _request(
        server,
        "POST",
        "/api/panel/auth/exchange",
        body={"code": bootstrap["data"]["code"]},
        headers={"Origin": "https://attacker.invalid"},
    )
    assert status == 403


def test_dispatch_requires_panel_cookie_and_csrf(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, dispatch = live_server
    body = {
        "contract_id": "pack.control.v4",
        "operation_id": "catalog.read",
        "payload": {},
    }
    status, payload, _ = _request(server, "POST", "/api/v4/dispatch", body=body)
    _assert_retired_generic_dispatch(status, payload)
    cookie, csrf, origin = _panel_session(server)
    status, payload, _ = _request(
        server,
        "POST",
        "/api/v4/dispatch",
        body=body,
        headers={"Cookie": cookie, "Origin": origin},
    )
    _assert_retired_generic_dispatch(status, payload)
    status, payload, _ = _request(
        server,
        "POST",
        "/api/v4/dispatch",
        body=body,
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
        },
    )
    _assert_retired_generic_dispatch(status, payload)
    assert dispatch.calls == []


def test_authenticated_generic_dispatch_is_retired_before_production_broker(
) -> None:
    """Retired generic dispatch cannot reach the production Broker or ledger."""
    dispatch = _Dispatch()
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=dispatch,
        app_lifecycle_manager=_Lifecycle(),
    )
    server.start()
    try:
        cookie, csrf, origin = _panel_session(server)
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
        }
        status, payload, _ = _request(
            server,
            "POST",
            "/api/v4/dispatch",
            body={
                "contract_id": "tobkiri.host.pack-control.v4",
                "operation_id": "catalog.read",
                "payload": {},
            },
            headers=headers,
        )
        _assert_retired_generic_dispatch(status, payload)

        status, payload, _ = _request(
            server,
            "POST",
            "/api/v4/dispatch",
            body={
                "contract_id": "tobkiri.host.pack-control.v4",
                "operation_id": "pack.install",
                "payload": {"pack_id": "rumi_git_read_pack"},
            },
            headers=headers,
        )
        _assert_retired_generic_dispatch(status, payload)
        assert dispatch.calls == []
    finally:
        server.stop()


@pytest.mark.parametrize("body", [[], "text", 1, None])
def test_dispatch_rejects_non_object_json_roots(
    live_server: tuple[PackAPIServer, _Dispatch],
    body: object,
) -> None:
    server, dispatch = live_server
    cookie, csrf, origin = _panel_session(server)
    status, payload, _ = _request(
        server,
        "POST",
        "/api/v4/dispatch",
        body=body,
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
        },
    )
    _assert_retired_generic_dispatch(status, payload)
    assert dispatch.calls == []


def test_server_restart_keeps_legacy_routes_retired(
    live_server: tuple[PackAPIServer, _Dispatch],
) -> None:
    server, _ = live_server
    server.stop()
    server.start()
    status, payload, _ = _request(server, "GET", "/api/packs")
    assert status == 410
    assert payload["data"]["state"] == "legacy_api_retired"


def test_log_redaction_removes_bootstrap_code() -> None:
    redacted = PackAPIHandler._redact_log_value("/panel/?code=top-secret&x=1")
    assert redacted == "/panel/?code=[REDACTED]&x=1"
    assert "top-secret" not in redacted


# ---------------------------------------------------------------------------
# Runtime update management endpoints
# ---------------------------------------------------------------------------


def _update_test_descriptor() -> dict[str, object]:
    return {
        "schema": "io.tobkiri.update-target.v1",
        "target": "tobkiri",
        "source_root": "tobkiri_runtime",
        "destination_root": ".",
        "version_path": "pyproject.toml",
        "version_format": "pyproject",
        "protected_paths": ["user_data", "user_data/**"],
        "restart_required": True,
    }


def _update_manager(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
):
    """Install one offline update manager rooted at a temp runtime tree."""

    from core_runtime.github_update_manager import GitHubUpdateManager
    import core_runtime.github_update_manager as update_module

    base = tmp_path / "runtime"
    base.mkdir()
    (base / "pyproject.toml").write_text(
        '[project]\nname = "rumi-ai"\nversion = "1.0.0"\n',
        encoding="utf-8",
    )
    manager = GitHubUpdateManager(
        base_dir=base,
        repo="example/rumiai",
        timeout=1,
        update_target_descriptors=[_update_test_descriptor()],
    )
    monkeypatch.setattr(update_module, "_global_update_manager", manager)
    return manager


def test_v4_update_settings_round_trip_persists_inside_user_data(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """POST persists the flag under user_data and reads back through GET."""

    _update_manager(tmp_path, monkeypatch)
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
    )
    server.start()
    try:
        status, _payload, _headers = _request(
            server, "GET", "/api/v4/updates/settings"
        )
        assert status == 401
        cookie, csrf, origin = _panel_session(server)
        authed_get = {"Cookie": cookie, "Origin": origin}
        authed_post = {**authed_get, "X-Rumi-CSRF": csrf}

        status, payload, _ = _request(
            server, "GET", "/api/v4/updates/settings", headers=authed_get
        )
        assert status == 200
        assert payload["data"]["auto_update"] == {"tobkiri": False}

        # Mutations without CSRF stay unauthorized and write nothing.
        status, _payload, _ = _request(
            server,
            "POST",
            "/api/v4/updates/settings",
            body={"auto_update": {"tobkiri": True}},
            headers=authed_get,
        )
        assert status == 401

        status, payload, _ = _request(
            server,
            "POST",
            "/api/v4/updates/settings",
            body={"auto_update": {"tobkiri": True}},
            headers=authed_post,
        )
        assert status == 200
        assert payload["data"]["auto_update"]["tobkiri"] is True

        status, payload, _ = _request(
            server, "GET", "/api/v4/updates/settings", headers=authed_get
        )
        assert status == 200
        assert payload["data"]["auto_update"]["tobkiri"] is True

        # The flag is durable and confined to the runtime user_data root.
        settings_file = (
            tmp_path / "runtime" / "user_data" / "settings" / "update_preferences.json"
        )
        persisted = json.loads(settings_file.read_text(encoding="utf-8"))
        assert persisted["auto_update"]["tobkiri"] is True
    finally:
        server.stop()


@pytest.mark.parametrize(
    "body",
    [
        {"auto_update": {"tobkiri": "true"}},
        {"auto_update": {"tobkiri": 1}},
        {"auto_update": "enabled"},
        {"auto_update": {"tobkiri": True}, "extra": 1},
        {"auto_update": {"ghost_pack": True}},
    ],
)
def test_v4_update_settings_mutation_fails_closed_on_bad_input(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    body: Mapping[str, object],
) -> None:
    """Non-boolean, non-object, unknown-target, or widened shapes get 400."""

    manager = _update_manager(tmp_path, monkeypatch)
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
    )
    server.start()
    try:
        cookie, csrf, origin = _panel_session(server)
        status, _payload, _ = _request(
            server,
            "POST",
            "/api/v4/updates/settings",
            body=body,
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
            },
        )
        assert status == 400
        # A rejected mutation must not persist anything.
        assert manager.read_auto_update_settings()["auto_update"] == {
            "tobkiri": False
        }
    finally:
        server.stop()


def test_v4_updates_check_reports_feed_failure_without_503(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A failed release feed degrades to per-target entries plus check_error."""

    from core_runtime.github_update_manager import GitHubUpdateError

    manager = _update_manager(tmp_path, monkeypatch)

    def _offline_check(targets: object) -> object:
        raise GitHubUpdateError("release feed offline")

    monkeypatch.setattr(manager, "check_many", _offline_check)
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
    )
    server.start()
    try:
        status, _payload, _headers = _request(server, "GET", "/api/v4/updates")
        assert status == 401
        cookie, _csrf, origin = _panel_session(server)
        status, payload, _ = _request(
            server,
            "GET",
            "/api/v4/updates",
            headers={"Cookie": cookie, "Origin": origin},
        )
        assert status == 200
        assert payload["data"]["check_error"] == "release feed offline"
        updates = payload["data"]["updates"]
        assert len(updates) == 1
        assert updates[0]["target"] == "tobkiri"
        assert updates[0]["current_version"] == "1.0.0"
        assert updates[0]["update_available"] is False
    finally:
        server.stop()


def test_v4_update_apply_is_authenticated_validated_and_reports_restart(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Apply accepts only known targets and reports the restart flag."""

    from core_runtime.github_update_manager import UpdateApplyResult

    manager = _update_manager(tmp_path, monkeypatch)
    applied: list[tuple[str, bool]] = []

    def _apply(target: str, *, force: bool = False) -> UpdateApplyResult:
        applied.append((target, force))
        return UpdateApplyResult(
            target=target,
            current_version="1.0.0",
            latest_version="1.1.0",
            release_url="https://github.example/releases/v1.1.0",
            backup_dir="/backup",
            applied_files=["app.py"],
            skipped_files=["user_data/secret.txt"],
        )

    monkeypatch.setattr(manager, "apply", _apply)
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
        dispatch_session=_Dispatch(),
    )
    server.start()
    try:
        status, _payload, _headers = _request(
            server, "POST", "/api/v4/updates/apply", body={"target": "tobkiri"}
        )
        assert status == 401
        cookie, csrf, origin = _panel_session(server)
        authed = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

        for body in (
            {"target": "uncontributed"},
            {"target": "tobkiri", "unexpected": True},
            {"target": 7},
        ):
            status, _payload, _ = _request(
                server, "POST", "/api/v4/updates/apply", body=body, headers=authed
            )
            assert status == 400
        assert applied == []

        status, payload, _ = _request(
            server,
            "POST",
            "/api/v4/updates/apply",
            body={"target": "rumiai", "force": True},
            headers=authed,
        )
        assert status == 200
        assert payload["data"]["target"] == "tobkiri"
        assert payload["data"]["restart_required"] is True
        assert applied == [("tobkiri", True)]
    finally:
        server.stop()


@pytest.mark.parametrize("lock_name", ["_activation_lock", "_health_capture_lock"])
def test_pending_health_skips_identity_capture_but_authenticates_challenge(
    live_server: tuple[PackAPIServer, _Dispatch],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    lock_name: str,
) -> None:
    """The HTTP identity projection cannot undo lifecycle capture exclusion."""
    import hashlib
    import hmac
    from unittest.mock import Mock

    from core_runtime import app_lifecycle_manager as lifecycle_module

    server, dispatch = live_server
    lifecycle = lifecycle_module.AppLifecycleManager(base_dir=tmp_path)
    monkeypatch.setattr(lifecycle_module, "_RUNTIME_READINESS_STATE", {})
    lifecycle_module.mark_runtime_ready()
    capture = Mock(side_effect=AssertionError("pending probe captured identity"))
    setup = Mock(side_effect=AssertionError("pending probe captured profile"))
    monkeypatch.setattr(dispatch, "assert_current", capture)
    monkeypatch.setattr(lifecycle, "check_setup_status", setup)
    assert server.handler_class is not None
    monkeypatch.setattr(server.handler_class, "app_lifecycle_manager", lifecycle)
    challenge = "pending-health-challenge"
    with getattr(lifecycle, lock_name):
        status, payload, _ = _request(
            server,
            "GET",
            "/health",
            headers={"X-Rumi-Desktop-Health-Challenge": challenge},
        )
    assert status == 200
    health = payload["data"]
    assert health["runtime_ready"] is False
    assert health["panel_ready"] is True
    assert health["launch_ready"] is False
    assert health["runtime_status"] == "panel_ready"
    assert health["desktop_challenge_response"] == hmac.new(
        b"verified-desktop", challenge.encode(), hashlib.sha256
    ).hexdigest()
    identity_fields = {"profile_id", "profile_revision", "activation_id", "plan_digest"}
    assert not identity_fields & health.keys()
    capture.assert_not_called()
    setup.assert_not_called()


def test_verified_panel_only_health_keeps_current_execution_identity(
    live_server: tuple[PackAPIServer, _Dispatch],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Execution identity remains available before application runtime readiness."""
    from unittest.mock import Mock

    server, dispatch = live_server
    monkeypatch.setattr(
        _Lifecycle,
        "get_health",
        lambda _self: {
            "status": "ok",
            "panel_ready": True,
            "runtime_ready": False,
            "active_profile_ready": True,
        },
    )
    capture = Mock()
    monkeypatch.setattr(dispatch, "assert_current", capture)
    status, payload, _ = _request(server, "GET", "/health")
    assert status == 200
    assert payload["data"]["runtime_ready"] is False
    assert payload["data"]["activation_id"] == dispatch.activation_id
    capture.assert_called_once()

    capture.side_effect = RuntimeError("activation changed")
    status, payload, _ = _request(server, "GET", "/health")
    assert status == 200
    assert "activation_id" not in payload["data"]


def test_saved_admission_refusal_http_and_authenticated_journal_are_exact(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A lost typed no-start reply remains readable without redispatching."""
    from urllib.parse import quote
    from tobkiri_host.errors import SavedTurnNotStartedError

    class RefusedDispatch(_Dispatch):
        def invoke(
            self,
            contract_id: str,
            operation_id: str,
            payload: Mapping[str, object],
            **kwargs: object,
        ) -> Mapping[str, object]:
            self.calls.append((contract_id, operation_id, dict(payload)))
            error = ProviderExecutionError("provider detail stays private")
            error.__cause__ = SavedTurnNotStartedError(
                "saved conversation revision changed before execution"
            )
            raise error

    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path))
    dispatch = RefusedDispatch()
    binding = FrontendContractBinding(
        method="POST",
        path="/api/test/saved",
        presentation="identity",
        route_namespace="test",
        application_id="test",
        targets=(
            HTTPContractTarget(
                contribution_id="turn.saved",
                contract_id="tobkiri.action.turn.saved.v1",
                operation_id="rumi_turn_runtime_pack.turn-saved",
                provider_id="turn",
                function_id="turn",
            ),
        ),
    )
    server = PackAPIServer(
        port=0,
        dispatch_session=dispatch,
        contract_bindings=(binding,),
        panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"),
    )
    monkeypatch.setattr(server, "_validate_contract_capture", lambda *a, **kw: None)
    request_id = "12121212-1212-4212-8212-121212121212"
    server.start()
    try:
        cookie, csrf, origin = _panel_session(server)
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        }
        path = "/api/contracts/test/" + quote("POST /api/test/saved", safe="")
        status, initial, _ = _request(server, "POST", path, body={}, headers=headers)
        assert status == 409, (status, initial)
        assert initial["data"]["code"] == "SAVED_TURN_NOT_STARTED"
        assert initial["data"]["request_id"] == request_id
        assert initial["data"]["retryable"] is False
        assert initial["data"]["write_set"] == []
        status, replay, _ = _request(server, "POST", path, body={}, headers=headers)
        assert status == 409
        assert replay == initial
        assert len(dispatch.calls) == 1
        session_id = dispatch.calls[0][2]["_session_id"]
        record = server._operation_journal.operation_status(
            request_id,
            session_id=session_id,
        )
        assert record["state"] == "failed"
        assert record["result"] == initial["data"]
        with pytest.raises(ControlReconciliationConflictError, match="another session"):
            server._operation_journal.operation_status(
                request_id,
                session_id="other-session",
            )
        spoofed_id = str(uuid.uuid4())
        monkeypatch.setattr(
            dispatch,
            "invoke",
            lambda *args, **kwargs: {
                "state": "error",
                "code": "SAVED_TURN_NOT_STARTED",
                "request_id": spoofed_id,
            },
        )
        status, spoofed, _ = _request(
            server,
            "POST",
            path,
            body={},
            headers={**headers, "X-Tobkiri-Request-ID": spoofed_id},
        )
        assert status == 503
        assert spoofed["data"]["code"] == "API_FAILURE"
        assert "request_id" not in spoofed["data"]
    finally:
        server.stop()


def test_generic_invalid_request_has_no_saved_no_start_proof() -> None:
    """A missing turn or a generic failure cannot establish no execution."""
    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    for error in (ValueError("invalid"), KeyError("saved turn is unavailable")):
        result = _public_error_result(_exception_error_code(error))
        assert result["code"] == "INVALID_REQUEST"
        assert "request_id" not in result
    spoofed = ValueError("untrusted refusal")
    spoofed.code = "SAVED_TURN_NOT_STARTED"
    assert _exception_error_code(spoofed) == "INVALID_REQUEST"


def test_saved_store_health_identity_is_stable_and_never_creates_state(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Cache provenance follows the captured root, not sessions or env drift."""
    from core_runtime.host_contract import ExecutionProfileIdentity

    dispatch = _Dispatch()
    identity = ExecutionProfileIdentity.from_source(dispatch)
    monkeypatch.setattr(PackAPIHandler, "_panel_auth_manager", None)
    monkeypatch.setattr(PackAPIHandler, "app_lifecycle_manager", None)
    monkeypatch.setattr(
        PackAPIHandler,
        "_current_health_execution_identity",
        lambda _self: identity,
    )
    handler = object.__new__(PackAPIHandler)
    responses = []
    handler._send_response = lambda response: responses.append(
        json.loads(response.to_json())["data"]
    )

    def read(root: Path) -> str:
        journal = ControlReconciliationStore(root / "control/reconciliation-v4.sqlite3")
        monkeypatch.setattr(PackAPIHandler, "_operation_journal", journal)
        handler._handle_health()
        assert not root.exists()
        return responses[-1]["saved_turn_store_id"]

    first = read(tmp_path / "first")
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(tmp_path / "unrelated"))
    assert read(tmp_path / "first") == first
    assert read(tmp_path / "second") != first
    assert first.startswith("sha256:") and len(first) == 71
    assert str(tmp_path) not in json.dumps(responses)


def test_pack_revision_routes_require_panel_auth_csrf_and_finite_query(monkeypatch) -> None:
    """A revision choice cannot write through an anonymous or cross-site request."""
    from core_runtime import profile_pack_version_http as versions
    calls = []
    monkeypatch.setattr(PackAPIHandler, "_profile_registry_store", staticmethod(lambda: object()))
    monkeypatch.setattr(versions, "profile_pack_versions", lambda profile_id: calls.append(("read", profile_id)) or {"profile_id": profile_id})
    monkeypatch.setattr(versions, "select_profile_pack_version", lambda body: calls.append(("select", body)) or {"profile_id": "defaults"})
    server = PackAPIServer(port=0, panel_auth_manager=PanelAuthManager(bootstrap_secret="verified-desktop"), dispatch_session=_Dispatch())
    server.start()
    try:
        assert _request(server, "GET", versions.READ_PATH + "?profile_id=defaults")[0] == 401
        cookie, csrf, origin = _panel_session(server)
        read_headers = {"Cookie": cookie, "Origin": origin}
        assert _request(server, "POST", versions.SELECT_PATH, body={}, headers=read_headers)[0] == 401
        assert calls == []
        assert _request(server, "GET", versions.READ_PATH + "?profile_id=defaults", headers=read_headers)[0] == 200
        assert calls == [("read", "defaults")]
        for query in ("profile_id=defaults&profile_id=other", "profile_id=defaults&artifact_path=/tmp", ""):
            assert _request(server, "GET", versions.READ_PATH + "?" + query, headers=read_headers)[0] == 400
        assert calls == [("read", "defaults")]
        assert _request(server, "POST", versions.SELECT_PATH, body={"profile_id": "defaults"}, headers={**read_headers, "X-Rumi-CSRF": csrf})[0] == 200
        assert calls[-1] == ("select", {"profile_id": "defaults"})
    finally:
        server.stop()

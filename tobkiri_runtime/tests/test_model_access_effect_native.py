"""Model Access validation borrows DATA without replacing approval owners."""
from __future__ import annotations

from copy import deepcopy
from dataclasses import replace
import importlib
import json
import os
from pathlib import Path
import socket
import sys
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.interactive_effect_coordinator import (
    INTERACTIVE_EFFECT_SPECS, InteractiveEffectUnavailable, _execute_payload,
)
from core_runtime.provider_model_access_effect import model_access_execute_payload
from ecosystem.rumi_host_authority_bridge_pack.runtime import bridge
from tests.test_interactive_effect_coordinator import _interactive_service
from tests.test_native_provider_prepare_ipc import _Borrow, _receive, _send, _served
from tobkiri_host.models import OpaqueAuthorityRef


def _original() -> tuple[dict[str, Any], dict[str, Any]]:
    fixture = Path(__file__).resolve().parents[2] / (
        "packs/local.provider-registry-rust/evidence/model-access-effect-python.json"
    )
    case = json.loads(fixture.read_text())["cases"][0]
    return case["request"], case["plan"]


def _borrow() -> ipc.NativeModelAccessEffectValidationRequest:
    original = _Borrow()
    request, plan = _original()
    return ipc.NativeModelAccessEffectValidationRequest(
        context=original.context, runtime_instance=original.runtime_instance,
        deadline_monotonic=original.deadline_monotonic,
        assert_current=original.assert_current, request=request, plan=plan,
    )


def test_absent_signed_marker_keeps_original_validator(monkeypatch: Any) -> None:
    monkeypatch.delenv(ipc._MODEL_ACCESS_EFFECT_VALIDATION_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: pytest.fail("endpoint read"))
    assert ipc.capture_launcher_model_access_effect_validator() is None
    request, plan = _original()
    assert _execute_payload(
        INTERACTIVE_EFFECT_SPECS["provider_model_access"], request, plan,
        model_access_effect_validator=lambda *_: False,
    ) == model_access_execute_payload(request, plan)


def test_validation_input_preserves_legacy_numeric_data() -> None:
    data = {"float": 1.0, "negative_zero": -0.0, "integer": 2**64 + 1}
    encoded = ipc._model_access_effect_validation_input(
        replace(_borrow(), request=data, plan=data),
    )
    assert b'1.0' in encoded and b'-0.0' in encoded
    assert str(2**64 + 1).encode() in encoded
    assert json.loads(encoded) == {"request": data, "plan": data}


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize("mode", [
    "ok", "invalid", "canonical", "input-limit", "early", "unknown",
    "false", "numeric", "publish", "denied",
])
def test_funded_validation_wire(monkeypatch: Any, mode: str) -> None:
    borrow = _borrow()

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        assert tag == ipc._START
        frame = json.loads(start)
        expected = ipc._model_access_effect_validation_input(borrow)
        assert frame["model_access_effect_validation"] == {"input_bytes": len(expected)}
        assert "request" not in frame
        if mode not in ("early", "denied"):
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected)
            for _ in range(7):
                _send(peer, ipc._CHECK)
                assert _receive(peer) == (ipc._LIVE, b"")
        if mode in ("invalid", "canonical", "input-limit", "early", "unknown"):
            code = "invalid" if mode == "early" else mode
            _send(peer, ipc._FAILURE, f"model-access-effect-{code}".encode())
        elif mode == "denied":
            _send(peer, ipc._FAILURE, b"denied")
        elif mode == "publish":
            _send(peer, ipc._PUBLISH_CHECK)
        else:
            result = {"ok": b'{"valid":true}', "false": b'{"valid":false}',
                      "numeric": b'{"valid":1}'}[mode]
            _send(peer, ipc._PLAN, result)
        if mode in ("early", "unknown", "false", "publish"):
            assert _receive(peer) == (ipc._CANCEL, b"")
            if mode in ("early", "unknown"):
                _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""
        elif mode == "numeric":
            # A complete read-only PLAN proves the worker already drained.
            assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MODEL_ACCESS_EFFECT_VALIDATION_ENV, "1")
    with _served(monkeypatch, serve):
        validator = ipc.capture_launcher_model_access_effect_validator()
        assert validator is not None
        if mode == "ok":
            assert validator(borrow) == {"valid": True}
        elif mode in ("invalid", "canonical", "input-limit"):
            with pytest.raises(ipc.NativeModelAccessEffectValidationFailure) as error:
                validator(borrow)
            assert error.value.code == f"model-access-effect-{mode}"
        elif mode == "denied":
            with pytest.raises(PermissionError):
                validator(borrow)
        else:
            with pytest.raises(ipc._ProtocolError):
                validator(borrow)


@pytest.mark.parametrize("change_normalized", [False, True])
def test_coordinator_validates_actual_broker_snapshot_twice(
    change_normalized: bool,
) -> None:
    service, broker, controller, outer = _interactive_service()
    route = service._routes["shell_execute"]
    service._routes = {"provider_model_access": replace(
        route, spec=INTERACTIVE_EFFECT_SPECS["provider_model_access"],
    )}
    calls = []

    def validate(request: Any, plan: Any) -> bool:
        calls.append(deepcopy((request, plan)))
        model_access_execute_payload(request, plan)
        return True

    service._model_access_effect_validator = validate
    original_prepare = broker.prepare

    def prepare(frame: Any, context: Any) -> Any:
        result = original_prepare(frame, context)
        if change_normalized:
            result.normalized_payload = deepcopy(result.normalized_payload)
            result.normalized_payload["request"]["expected_revision"] = 999
        return result

    broker.prepare = prepare
    request, plan = _original()
    command = bridge.InteractiveEffectPrepareCommand(
        context=outer,
        coordinator_principal=OpaqueAuthorityRef("coordinator-principal"),
        presentation_owner_principal_id="caller-principal",
        presentation_owner_session_id="session-caller",
        effect_kind="provider_model_access",
        payload=request, prepared_result=plan,
    )
    if change_normalized:
        with pytest.raises(InteractiveEffectUnavailable):
            service.prepare_interactive_effect(command)
        assert controller.prepares == []
        assert calls[0][0]["expected_revision"] == 1
        assert calls[1][0]["expected_revision"] == 999
    else:
        service.prepare_interactive_effect(command)
        assert len(controller.prepares) == 1
        assert calls == [(request, plan), (request, plan)]


@pytest.mark.parametrize("flow", ["approval", "stale"])
def test_captured_model_access_http_uses_compiled_validator_adapter(
    tmp_path: Path, monkeypatch: Any, flow: str,
) -> None:
    """Exercise signed HTTP/Broker ownership with a direct Wasm planner adapter.

    This proves the Python composition and both validation sites. The socket,
    Launcher admission and physical Core integration have separate tests.
    """
    component_value = os.environ.get("TOBKIRI_TEST_MODEL_ACCESS_EFFECT_COMPONENT")
    if not component_value:
        pytest.skip("compiled Model Access guest was not explicitly supplied")
    component_path = Path(component_value).resolve(strict=True)
    assert component_path.is_file(), "supplied Model Access component is not a file"

    from contextlib import contextmanager
    from wasmtime import Config, Engine
    from wasmtime.component import Component
    from core_runtime import provider_model_access_effect as original
    from tests import test_provider_model_access_http as http
    from tests.test_production_frontend_contract_http import (
        _captured_production_server, _publish_native_runtime_fixture,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tools.quality.python_provider_registry_compat import (
        replay_model_access_effect_wasm as replay,
    )

    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, component_path)
    pack = Path(__file__).resolve().parents[2] / "packs/local.provider-registry-rust"
    limits = json.loads((pack / "pack.draft.json").read_text())["permissions"]["wasm"]
    calls = []

    def validator(
        borrow: ipc.NativeModelAccessEffectValidationRequest,
    ) -> dict[str, bool]:
        borrow.assert_current()
        before = deepcopy((borrow.request, borrow.plan))
        result = replay._invoke(
            engine, component, limits,
            json.dumps(borrow.request, separators=(",", ":")),
            json.dumps(borrow.plan, separators=(",", ":")),
        )
        assert result == "true"
        assert before == (borrow.request, borrow.plan)
        borrow.assert_current()
        calls.append(before)
        return {"valid": True}

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_model_access_effect_validator", lambda: validator,
    )
    monkeypatch.setattr(
        original, "model_access_execute_payload",
        lambda *_: pytest.fail("native-selected path called original validator"),
    )
    monkeypatch.setitem(sys.modules, "core_runtime.provider_model_access_effect", None)
    with pytest.raises(ModuleNotFoundError):
        importlib.import_module("core_runtime.provider_model_access_effect")
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, credential_store_factory=host_credential_store_factory,
    ) as server:
        if flow == "approval":
            http.test_model_access_requires_approval_and_resumes_once(server, tmp_path)
        else:
            http.test_approved_stale_model_access_cannot_overwrite_registry(
                server, tmp_path,
            )
    assert len(calls) == 2
    assert calls[0] == calls[1]


@pytest.mark.parametrize(
    "error", [PermissionError, ipc.NativeProviderPrepareUnavailable],
)
def test_selected_validator_failure_cannot_fall_back(error: type[Exception]) -> None:
    request, plan = _original()

    def reject(*_: Any) -> bool:
        raise error("selected native request failed")

    with pytest.raises(error, match="selected native request failed"):
        _execute_payload(
            INTERACTIVE_EFFECT_SPECS["provider_model_access"], request, plan,
            model_access_effect_validator=reject,
        )


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
def test_native_validation_guard_remains_bound_until_terminal(monkeypatch: Any) -> None:
    import threading
    revoked = threading.Event()
    borrow = _borrow()
    original_guard = borrow.assert_current

    def guard() -> None:
        original_guard()
        if revoked.is_set():
            raise PermissionError("validation invocation revoked")

    def serve(peer: socket.socket) -> None:
        _receive(peer)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        revoked.set()
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"denied")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MODEL_ACCESS_EFFECT_VALIDATION_ENV, "1")
    with _served(monkeypatch, serve):
        validator = ipc.capture_launcher_model_access_effect_validator()
        assert validator is not None
        with pytest.raises(PermissionError, match="validation invocation revoked"):
            validator(replace(borrow, assert_current=guard))


@pytest.mark.parametrize("field", ["request", "plan"])
def test_each_model_access_input_has_original_independent_envelope_bound(
    field: str,
) -> None:
    borrow = _borrow()
    at_limit = {"padding": "x" * (1024 * 1024 - len(b'{"padding":""}'))}
    bounded = replace(borrow, **{field: at_limit})
    encoded = ipc._model_access_effect_validation_input(bounded)
    assert len(encoded) < ipc._MODEL_ACCESS_EFFECT_VALIDATION_LIMIT
    with pytest.raises(ipc._ProtocolError, match="exceeds bound"):
        ipc._model_access_effect_validation_input(
            replace(borrow, **{field: {"padding": at_limit["padding"] + "x"}}),
        )

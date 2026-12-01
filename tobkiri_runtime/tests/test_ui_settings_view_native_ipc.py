"""Focused wire-contract tests for funded native UI Settings view reads."""

from __future__ import annotations

import json
import socket
import struct
import time
from collections.abc import Iterator
from contextlib import contextmanager
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from types import SimpleNamespace
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.ui_settings_view_native_v4 import (
    NativeUiSettingsViewFailure,
    NativeUiSettingsViewRequest,
    NativeUiSettingsViewUnsupported,
    UiSettingsViewHTTPScope,
    bind_ui_settings_view_http_scope,
    current_ui_settings_view_http_scope,
    is_ui_settings_view,
)
from core_runtime.global_contracts.http_contract_dispatch import (
    HTTPContractBinding,
    HTTPContractTarget,
)


_HEADER = struct.Struct("!BI")


def _request(role: str = "settings") -> NativeUiSettingsViewRequest:
    return NativeUiSettingsViewRequest(
        context=SimpleNamespace(
            profile_id="defaults",
            profile_revision="sha256:" + "a" * 64,
            activation_id="activation",
            plan_digest="sha256:" + "b" * 64,
            security_epoch=3,
        ),
        runtime_instance="c" * 32,
        deadline_monotonic=time.monotonic() + 10,
        assert_current=lambda: None,
        role=role,  # type: ignore[arg-type]
        input={
            "sections": [{"id": "general", "scale": 1.25}],
            "definitions": {"shell": {"scale": -0.0}},
        },
    )


def _read_exact(peer: socket.socket, size: int) -> bytes:
    result = bytearray()
    while len(result) < size:
        chunk = peer.recv(size - len(result))
        assert chunk, "peer closed in the middle of a frame"
        result.extend(chunk)
    return bytes(result)


def _receive(peer: socket.socket) -> tuple[int, bytes]:
    tag, size = _HEADER.unpack(_read_exact(peer, _HEADER.size))
    return tag, _read_exact(peer, size)


def _send(peer: socket.socket, tag: int, payload: bytes = b"") -> None:
    peer.sendall(_HEADER.pack(tag, len(payload)) + payload)


class _Launcher:
    def assert_parent(self) -> None:
        return

    def assert_start(self) -> None:
        return


def _binding(role: str) -> HTTPContractBinding:
    if role == "settings":
        target = HTTPContractTarget(
            contribution_id="defaults.ui.settings.read",
            contract_id="tobkiri.resource.ui.settings.v1",
            operation_id="tobkiri_ui_settings_pack.settings-read",
            provider_id="tobkiri.ui.settings.read",
            function_id="tobkiri.ui.settings.read",
            allowed_payload_keys=frozenset({"full"}),
        )
        path = "/api/ui/settings"
    else:
        target = HTTPContractTarget(
            contribution_id="defaults.ui.catalog.read",
            contract_id="tobkiri.resource.ui.settings.v1",
            operation_id="tobkiri_ui_settings_pack.catalog-read",
            provider_id="tobkiri.ui.catalog.read",
            function_id="tobkiri.ui.catalog.read",
        )
        path = "/api/ui/full-catalog"
    return HTTPContractBinding(
        method="GET",
        path=path,
        presentation="broker_result",
        targets=(target,),
        application_id="runtime.tauri.application.default",
    )


@pytest.mark.parametrize(
    ("advertised", "expected"),
    [
        ("settings", {"settings"}),
        ("full-catalog", {"full-catalog"}),
        ("reviewer-settings", {"reviewer-settings"}),
        ("settings,full-catalog", {"settings", "full-catalog"}),
        ("settings,reviewer-settings", {"settings", "reviewer-settings"}),
        ("full-catalog,reviewer-settings", {"full-catalog", "reviewer-settings"}),
        (
            "settings,full-catalog,reviewer-settings",
            {"settings", "full-catalog", "reviewer-settings"},
        ),
        ("reviewer-settings,settings", set()),
        ("reviewer-settings,reviewer-settings", set()),
        ("settings, full-catalog", set()),
        ("settings,settings", set()),
        ("settings,full-catalog,extra", set()),
    ],
)
def test_capture_exposes_exactly_the_attested_roles(
    monkeypatch: pytest.MonkeyPatch,
    advertised: str,
    expected: set[str],
) -> None:
    monkeypatch.setenv(ipc._UI_SETTINGS_VIEW_ENV, advertised)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: _Launcher())

    transports = ipc.capture_launcher_ui_settings_view_transports()

    assert set(transports) == expected


def test_captured_role_transport_rejects_an_unadvertised_role(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(ipc._UI_SETTINGS_VIEW_ENV, "settings")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: _Launcher())
    monkeypatch.setattr(
        ipc, "_invoke", lambda *_args, **_kwargs: pytest.fail("unexpected invoke"),
    )
    transport = ipc.capture_launcher_ui_settings_view_transports()["settings"]

    with pytest.raises(NativeUiSettingsViewFailure) as error:
        transport(_request("full-catalog"))

    assert error.value.code == "invalid"


@pytest.mark.parametrize("role", ["settings", "full-catalog"])
def test_exact_signed_http_routes_map_to_their_read_role(
    role: str,
) -> None:
    assert is_ui_settings_view(_binding(role)) == role

    binding = _binding(role)
    target = binding.targets[0]
    wrong_target = HTTPContractTarget(
        contribution_id=target.contribution_id,
        contract_id=target.contract_id,
        operation_id=target.operation_id,
        provider_id=target.provider_id,
        function_id=target.function_id,
        allowed_payload_keys=frozenset({"unexpected"}),
    )
    assert is_ui_settings_view(
        HTTPContractBinding(
            method=binding.method,
            path=binding.path,
            presentation=binding.presentation,
            targets=(wrong_target,),
            application_id=binding.application_id,
        )
    ) is None
    assert is_ui_settings_view(replace(binding, path="/api/ui/reviewer-settings")) is None


def test_http_scope_binds_and_clears_admission_context() -> None:
    scope = UiSettingsViewHTTPScope(
        panel_session_id="panel",
        session=object(),
        runtime_instance="c" * 32,
        assert_current=lambda: None,
        role="settings",
    )
    assert current_ui_settings_view_http_scope() is None
    with bind_ui_settings_view_http_scope(scope):
        assert current_ui_settings_view_http_scope() is scope
    assert current_ui_settings_view_http_scope() is None


def test_settings_view_uses_generic_start_and_finite_python_json() -> None:
    request = _request()
    body = ipc._ui_settings_view_input(request)
    payload = ipc._start_payload(
        request,
        int((time.monotonic() + 5) * 1_000_000_000),
        body_input_bytes=len(body),
    )

    assert json.loads(payload)["ui_settings_view"] == {
        "role": "settings", "input_bytes": len(body),
    }
    assert b"1.25" in body
    assert b"-0.0" in body
    assert json.loads(body) == request.input


def test_settings_view_rejects_oversize_and_nonfinite_child_input() -> None:
    oversize = replace(
        _request(),
        input={
            "sections": ["x" * (ipc._UI_SETTINGS_VIEW_INPUT_LIMIT + 1)],
            "definitions": {},
        },
    )
    with pytest.raises(NativeUiSettingsViewFailure) as too_large:
        ipc._ui_settings_view_input(oversize)
    assert too_large.value.code == "limit-exceeded"

    nonfinite = replace(
        _request(),
        input={"sections": [float("inf")], "definitions": {}},
    )
    with pytest.raises(NativeUiSettingsViewFailure) as invalid:
        ipc._ui_settings_view_input(nonfinite)
    assert invalid.value.code == "invalid"


def test_reply_decoder_closes_public_shapes_and_rejects_raw_snapshot_fields() -> None:
    settings = {
        "sections": [], "values": {"general": {"language": "ja"}},
        "document_revision": 2,
    }
    full_catalog = {
        "app": {"id": "defaultspack", "name": "Tobkiri"},
        "shell": {},
        "parts": [],
        "component_bindings": [],
        "sidebar": {"filters": [], "items": []},
        "settings": settings,
        "chat_rendering": {"renderers": []},
        "extension_points": [],
    }

    for role in ("settings", "reviewer-settings"):
        assert ipc._decode_ui_settings_view_result(
            json.dumps(settings, separators=(",", ":")).encode(), role,
        ) == settings
    assert ipc._decode_ui_settings_view_result(
        json.dumps(full_catalog, separators=(",", ":")).encode(), "full-catalog",
    ) == full_catalog

    leaked = {**settings, "raw_snapshot": {"api_keys": ["secret"]}}
    for role in ("settings", "reviewer-settings"):
        with pytest.raises(ipc._ProtocolError):
            ipc._decode_ui_settings_view_result(
                json.dumps(leaked, separators=(",", ":")).encode(), role,
            )


@pytest.mark.parametrize("role", ["settings", "reviewer-settings"])
def test_live_exchange_sends_original_body_and_returns_finite_public_json(
    monkeypatch: pytest.MonkeyPatch, role: str,
) -> None:
    client, launcher = socket.socketpair()
    launcher.settimeout(5)
    request = _request(role)
    expected_body = ipc._ui_settings_view_input(request)
    response = {
        "sections": [{"id": "general", "ratio": 1.5}],
        "values": {"general": {"language": "ja"}},
        "document_revision": 4,
    }

    def serve() -> None:
        tag, start = _receive(launcher)
        assert tag == ipc._START
        start_object = json.loads(start)
        assert start_object["ui_settings_view"] == {
            "role": role, "input_bytes": len(expected_body),
        }
        _send(launcher, ipc._BODY_READY)
        tag, body = _receive(launcher)
        assert tag == ipc._ORCHESTRATION_INPUT
        assert body == expected_body
        assert b"1.25" in body and b"-0.0" in body
        _send(launcher, ipc._CHECK)
        assert _receive(launcher) == (ipc._LIVE, b"")
        _send(
            launcher, ipc._PLAN,
            json.dumps(response, separators=(",", ":"), allow_nan=False).encode(),
        )
        assert launcher.recv(1) == b""  # No PUBLISH_* marker is sent.

    monkeypatch.setenv(ipc._UI_SETTINGS_VIEW_ENV, role)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: _Launcher())
    @contextmanager
    def connect(_launcher: object, _wait_seconds: object) -> Iterator[socket.socket]:
        try:
            yield client
        finally:
            client.close()

    monkeypatch.setattr(ipc, "_connect_launcher", connect)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(serve)
        transport = ipc.capture_launcher_ui_settings_view_transports()[role]
        result = transport(request)
        future.result(timeout=5)

    assert result == response


@pytest.mark.parametrize("role", ["settings", "reviewer-settings"])
@pytest.mark.parametrize("live", [False, True])
def test_legacy_read_required_is_typed_only_after_live(
    monkeypatch: pytest.MonkeyPatch, role: str, live: bool,
) -> None:
    client, launcher = socket.socketpair()
    launcher.settimeout(5)

    def serve() -> None:
        assert _receive(launcher)[0] == ipc._START
        _send(launcher, ipc._BODY_READY)
        assert _receive(launcher)[0] == ipc._ORCHESTRATION_INPUT
        if live:
            _send(launcher, ipc._CHECK)
            assert _receive(launcher) == (ipc._LIVE, b"")
        _send(launcher, ipc._FAILURE, b"legacy-read-required")

    monkeypatch.setenv(ipc._UI_SETTINGS_VIEW_ENV, role)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: _Launcher())
    @contextmanager
    def connect(_launcher: object, _wait_seconds: object) -> Iterator[socket.socket]:
        try:
            yield client
        finally:
            client.close()

    monkeypatch.setattr(ipc, "_connect_launcher", connect)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(serve)
        transport = ipc.capture_launcher_ui_settings_view_transports()[role]
        error = NativeUiSettingsViewUnsupported if live else ipc._ProtocolError
        with pytest.raises(error):
            transport(_request(role))
        future.result(timeout=5)

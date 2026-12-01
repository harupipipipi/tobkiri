"""Exercise the original Host's synchronous macOS Registry connection."""

from __future__ import annotations

import base64
import errno
import json
import math
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Iterator, Mapping
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from copy import deepcopy
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.host_provider_backend_v4 import HostPublicationUnconfirmed
from core_runtime.process_identity import process_start_identity
from core_runtime.provider_prepare_native_v4 import NativeProviderPreparePlanner

pytestmark = pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
_HEADER = struct.Struct("!BI")


class _Borrow:
    context = SimpleNamespace(
        profile_id="defaults",
        profile_revision="sha256:" + "a" * 64,
        activation_id="activation",
        plan_digest="sha256:" + "b" * 64,
        security_epoch=3,
    )
    request = {
        "connection_name": "fixture",
        "endpoint": "http://127.0.0.1:11434/v1/",
        "catalog_provider_id": "fixture-id",
        "display_name": "ローカル",
        "capabilities": ("ai.stream", "ai.generate"),
        "key_value": "discarded-by-the-wire-shape",
    }
    runtime_instance = "a" * 32
    frozen_plan: dict[str, Any] | None = None

    def __init__(self, lifetime: float = 3.0) -> None:
        self.deadline_monotonic = time.monotonic() + lifetime
        self.thread_id = threading.get_ident()
        self.revoked = threading.Event()

    def assert_current(self) -> None:
        assert threading.get_ident() == self.thread_id
        if self.revoked.is_set():
            raise PermissionError("fixture lease revoked")


def _read_exact(peer: socket.socket, size: int) -> bytes:
    value = bytearray()
    while len(value) < size:
        part = peer.recv(size - len(value))
        assert part, "peer closed mid-frame"
        value.extend(part)
    return bytes(value)


def _receive(peer: socket.socket) -> tuple[int, bytes]:
    tag, size = _HEADER.unpack(_read_exact(peer, _HEADER.size))
    return tag, _read_exact(peer, size)


def _send(peer: socket.socket, tag: int, payload: bytes = b"") -> None:
    peer.sendall(_HEADER.pack(tag, len(payload)) + payload)


@pytest.mark.parametrize(("split", "checks"), [(3, 1), (_HEADER.size + 3, 2)])
def test_receive_retains_partial_frame_when_lease_check_fails(
    split: int, checks: int,
) -> None:
    body = b"exact bytes"
    frame = _HEADER.pack(ipc._PLAN, len(body)) + body
    connection, launcher = socket.socketpair()
    with connection, launcher:
        exchange = ipc._Exchange(
            connection,
            len(body),
            permits_publication=False,
            conversation_mutation=False,
            requires_body_ready=False,
        )
        launcher.sendall(frame[:split])

        def assert_lease() -> float:
            nonlocal checks
            if not checks:
                raise PermissionError("fixture lease revoked")
            checks -= 1
            return 1.0

        with pytest.raises(PermissionError, match="fixture lease revoked"):
            exchange.receive(assert_lease)

        launcher.sendall(frame[split:])
        _send(launcher, ipc._CHECK)
        assert exchange.receive(lambda: 1.0) == (ipc._PLAN, body)
        assert exchange.receive(lambda: 1.0) == (ipc._CHECK, b"")


def _owner() -> str:
    evidence = process_start_identity(os.getpid())
    assert evidence.state == "live"
    return evidence.identity.removeprefix("darwin:")


@contextmanager
def _listener() -> Iterator[tuple[socket.socket, str]]:
    with tempfile.TemporaryDirectory(dir="/tmp") as root:
        address = str(Path(root) / "provider.sock")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.settimeout(5)
            listener.bind(address)
            listener.listen(1)
            yield listener, address


@contextmanager
def _served(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[NativeProviderPreparePlanner]:
    with _listener() as (listener, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        planner = ipc.capture_launcher_provider_prepare_planner()
        assert planner is not None

        def accept() -> None:
            peer, _ = listener.accept()
            with peer:
                peer.settimeout(5)
                serve(peer)

        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(accept)
            yield planner
            result.result(timeout=5)


@contextmanager
def _served_model_settings(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeModelSettingsRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_model_settings_reader()
        assert reader is not None
        yield reader


def _ui_preferences_request(
    borrow: _Borrow, marker: list[str] | None = None,
) -> ipc.NativeUiPreferencesRequest:
    changes = {"general": {"language": "日本語"}}
    return ipc.NativeUiPreferencesRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        request={"changes": changes, "expected_revision": 7},
        confirm_publication=(
            (lambda: marker.append("confirmed")) if marker is not None else lambda: None
        ),
    )


@pytest.mark.parametrize("wide", [False, True])
def test_ui_preferences_transport_uses_dedicated_live_publication_lifecycle(
    monkeypatch: pytest.MonkeyPatch, wide: bool,
) -> None:
    borrow = _Borrow()
    marks: list[str] = []
    request = _ui_preferences_request(borrow, marks)
    if wide:
        text = "\0" * 2048
        request.request["changes"].update({
            "general": {
                "composer_placeholder": text,
                "language": text,
                "spotlight_shortcut": text,
            },
            "chat_rendering": {"unknown_block_strategy": text},
        })
    expected = {"values": request.request["changes"], "document_revision": 8}

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START_UI_PREFERENCES
        assert (len(payload) > 16 * 1024) is wide
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "ui_preferences",
        }
        assert start["ui_preferences"] == {"request": dict(request.request)}
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert marks == ["confirmed"]
        _send(peer, ipc._PLAN, json.dumps(expected, ensure_ascii=False).encode())

    monkeypatch.setenv(ipc._UI_PREFERENCES_ENV, "1")
    with _served(monkeypatch, serve):
        transport = ipc.capture_launcher_ui_preferences_transport()
        assert transport is not None
        assert transport(request) == expected
    assert marks == ["confirmed"]


def test_ui_preferences_start_size_overflow_declines_before_connecting(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeUiPreferencesRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        request={
            "changes": {"general": {"composer_placeholder": "x" * 65_536}},
            "expected_revision": 7,
        },
        confirm_publication=lambda: None,
    )
    launcher = ipc._Launcher(b"", os.getppid(), "unused")
    monkeypatch.setattr(
        ipc, "_connect_launcher",
        lambda *_args: pytest.fail("oversized request must not connect"),
    )

    with pytest.raises(ipc.NativeUiPreferencesUnsupported):
        ipc._invoke(launcher, request, operation="ui_preferences")


@pytest.mark.parametrize(
    ("code", "exception"),
    [
        (b"invalid", ipc.NativeUiPreferencesFailure),
        (b"denied", ipc.NativeUiPreferencesFailure),
        (b"conflict", ipc.NativeUiPreferencesFailure),
        (b"settings-corrupt", ipc.NativeUiPreferencesFailure),
        (b"legacy-read-required", ipc.NativeUiPreferencesUnsupported),
    ],
)
def test_ui_preferences_typed_rejections_are_prepermit_and_do_not_mark(
    monkeypatch: pytest.MonkeyPatch,
    code: bytes,
    exception: type[Exception],
) -> None:
    borrow = _Borrow()
    marks: list[str] = []
    request = _ui_preferences_request(borrow, marks)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START_UI_PREFERENCES
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)

    monkeypatch.setenv(ipc._UI_PREFERENCES_ENV, "1")
    with _served(monkeypatch, serve):
        transport = ipc.capture_launcher_ui_preferences_transport()
        assert transport is not None
        with pytest.raises(exception):
            transport(request)
    assert marks == []


@pytest.mark.parametrize("code", [b"conflict", b"new-failure"])
def test_ui_preferences_failure_after_permit_is_unconfirmed_without_replay(
    monkeypatch: pytest.MonkeyPatch, code: bytes,
) -> None:
    borrow = _Borrow()
    marks: list[str] = []
    request = _ui_preferences_request(borrow, marks)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START_UI_PREFERENCES
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert marks == ["confirmed"]
        _send(peer, ipc._FAILURE, code)

    monkeypatch.setenv(ipc._UI_PREFERENCES_ENV, "1")
    with _served(monkeypatch, serve):
        transport = ipc.capture_launcher_ui_preferences_transport()
        assert transport is not None
        with pytest.raises(ipc.NativeUiPreferencesPublicationUnconfirmed):
            transport(request)


@pytest.mark.parametrize(
    "result",
    [
        {"values": {"general": {"language": "en"}}, "document_revision": 8},
        {
            "values": {"general": {"language": "日本語"}},
            "document_revision": 9,
        },
        {
            "values": {"general": {"language": "日本語"}},
            "document_revision": 8,
            "extra": True,
        },
    ],
)
def test_ui_preferences_requires_exact_owner_ack_after_permit(
    monkeypatch: pytest.MonkeyPatch, result: Mapping[str, Any],
) -> None:
    borrow = _Borrow()
    request = _ui_preferences_request(borrow)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START_UI_PREFERENCES
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        _send(peer, ipc._PLAN, json.dumps(result, ensure_ascii=False).encode())

    monkeypatch.setenv(ipc._UI_PREFERENCES_ENV, "1")
    with _served(monkeypatch, serve):
        transport = ipc.capture_launcher_ui_preferences_transport()
        assert transport is not None
        with pytest.raises(ipc.NativeUiPreferencesPublicationUnconfirmed):
            transport(request)


@pytest.mark.parametrize("revoke_after_reply", [False, True])
def test_application_presentation_exchanges_only_the_admitted_body_and_live_reply(
    monkeypatch: pytest.MonkeyPatch, revoke_after_reply: bool,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeApplicationPresentationRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        role="settings",
        input={
            "profile_id": "defaults", "kind": "ui",
            "model_options": [{"value": "sample", "label": "日本語"}],
        },
    )
    body = (
        '{"kind":"ui","model_options":[{"label":"日本語","value":"sample"}],'
        '"profile_id":"defaults"}'
    ).encode("utf-8")
    expected = {"sections": [], "definitions": {}}

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "application_presentation",
        }
        assert start["application_presentation"] == {
            "role": "settings", "input_bytes": len(body),
        }
        assert start["runtime_instance"] == request.runtime_instance
        assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())

    if revoke_after_reply:
        decode = ipc._decode_plan

        def decode_and_revoke(payload: bytes, limit: int) -> dict[str, Any]:
            result = decode(payload, limit)
            borrow.revoked.set()
            return result

        monkeypatch.setattr(ipc, "_decode_plan", decode_and_revoke)
    manifest = "sha256:" + "a" * 64
    monkeypatch.setenv(ipc._APPLICATION_PRESENTATION_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_application_presentation()
        assert captured is not None
        captured_manifest, invoke = captured
        assert captured_manifest == manifest
        if revoke_after_reply:
            with pytest.raises(PermissionError, match="fixture lease revoked"):
                invoke(request)
        else:
            assert invoke(request) == expected


def test_application_presentation_requires_an_attested_manifest(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._APPLICATION_PRESENTATION_ENV, raising=False)
    assert ipc.capture_launcher_application_presentation() is None
    monkeypatch.setenv(ipc._APPLICATION_PRESENTATION_ENV, "1")
    assert ipc.capture_launcher_application_presentation() is None


@pytest.mark.parametrize(
    ("phase", "reply", "failure"),
    [
        ("prepare", b'{"messages":[{"content":"hello","role":"user"}]}', None),
        ("finish", b'{"content":[],"tool_calls":[]}', None),
        ("finish", b"invalid", ipc.NativeConversationCompleteFailure),
        ("finish", b'{"tool_calls":[],"content":[]}', ipc._ProtocolError),
    ],
)
def test_conversation_complete_uses_funded_canonical_phase_ipc(
    monkeypatch: pytest.MonkeyPatch,
    phase: ipc.ConversationCompletePhase,
    reply: bytes,
    failure: type[Exception] | None,
) -> None:
    """Keep the authenticated phase, body size and liveness on the wire."""
    borrow = _Borrow()
    if phase == "prepare":
        data = {"messages": [{"role": "user", "content": "日本語"}]}
    else:
        data = {"status": "ok", "value": {"output": "日本語"}}
    body = ipc.canonical_json(data)
    request = ipc.NativeConversationCompleteRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        phase=phase,
        input=data,
    )

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "conversation_complete",
        }
        assert start["conversation_complete"] == {
            "phase": phase, "input_bytes": len(body),
        }
        assert start["runtime_instance"] == request.runtime_instance
        assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        tag = ipc._FAILURE if failure is ipc.NativeConversationCompleteFailure else ipc._PLAN
        _send(peer, tag, reply)

    manifest = "sha256:" + "b" * 64
    monkeypatch.setenv(ipc._CONVERSATION_COMPLETE_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_conversation_complete()
        assert captured is not None
        captured_manifest, invoke = captured
        assert captured_manifest == manifest
        if failure is None:
            assert invoke(request) == json.loads(reply)
        else:
            with pytest.raises(failure):
                invoke(request)


@pytest.mark.parametrize(
    ("reply", "revoke", "error"),
    [
        (b'{"messages":[]}', False, None),
        (b'{"messages":null}', False, ipc._ProtocolError),
        (b'{"messages":[],"next":{}}', False, ipc._ProtocolError),
        (b'{"messages":[]}', True, PermissionError),
    ],
)
def test_workflow_messages_uses_a_funded_read_only_exchange(
    monkeypatch: pytest.MonkeyPatch, reply: bytes, revoke: bool,
    error: type[Exception] | None,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeWorkflowMessagesRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        input={"conversation": {"metadata": {"test": "日本語"}, "messages": []},
               "system_prompt": None},
    )
    body = ipc.canonical_json(dict(request.input))

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns", "workflow_messages",
        }
        assert start["workflow_messages"] == {"input_bytes": len(body)}
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)

    if revoke:
        decode = ipc._decode_plan

        def decode_and_revoke(payload: bytes, limit: int) -> dict[str, Any]:
            result = decode(payload, limit)
            borrow.revoked.set()
            return result

        monkeypatch.setattr(ipc, "_decode_plan", decode_and_revoke)
    manifest = "sha256:" + "a" * 64
    monkeypatch.setenv(ipc._WORKFLOW_MESSAGES_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_workflow_messages()
        assert captured is not None
        captured_manifest, invoke = captured
        assert captured_manifest == manifest
        if error is None:
            assert invoke(request) == {"messages": []}
        else:
            with pytest.raises(error):
                invoke(request)


@pytest.mark.parametrize(
    ("at_limit", "revoke"), [(False, False), (True, False), (False, True)],
)
def test_shell_policy_uses_one_canonical_read_only_body_and_live_reply(
    monkeypatch: pytest.MonkeyPatch, at_limit: bool, revoke: bool,
) -> None:
    borrow = _Borrow(lifetime=10.0)
    limit = 1024 * 1024
    command = (
        "x" * (limit - len(b'{"command":""}'))
        if at_limit else "echo '日本語'"
    )
    data = {"command": command}
    body = ipc.canonical_json(data)
    expected = (
        {"result": "y" * (limit - len(b'{"result":""}'))}
        if at_limit else {"allowed": True}
    )
    reply = ipc.canonical_json(expected)
    if at_limit:
        assert len(body) == len(reply) == limit
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, data,
    )
    original_canonical = ipc.canonical_json
    serializations = 0

    def canonical(value: Any) -> bytes:
        nonlocal serializations
        if isinstance(value, Mapping) and value.keys() == {"command"}:
            serializations += 1
        return original_canonical(value)

    monkeypatch.setattr(ipc, "canonical_json", canonical)

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns", "shell_policy",
        }
        assert start["shell_policy"] == {"input_bytes": len(body)}
        assert start["runtime_instance"] == borrow.runtime_instance
        assert start["security_epoch"] == borrow.context.security_epoch
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert start["deadline_ns"] == numerator * 10**9 // denominator
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        # The already staged bytes must survive mutation of the borrowed mapping.
        data["command"] = "changed after START"
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        for _ in range(2):
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    if revoke:
        original_decode = ipc._decode_plan

        def decode_and_revoke(payload: bytes, limit: int) -> dict[str, Any]:
            result = original_decode(payload, limit)
            borrow.revoked.set()
            return result

        monkeypatch.setattr(ipc, "_decode_plan", decode_and_revoke)
    manifest = "sha256:" + "a" * 64
    monkeypatch.setenv(ipc._SHELL_POLICY_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_shell_policy()
        assert captured is not None
        assert captured[0] == manifest
        monkeypatch.delenv(ipc._SHELL_POLICY_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        if revoke:
            with pytest.raises(PermissionError, match="fixture lease revoked"):
                captured[1](request)
        else:
            assert captured[1](request) == expected
    assert serializations == 1
    assert ipc.SHELL_POLICY_MINIMUM_MEMORY == ipc.MINIMUM_PREPARE_MEMORY


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_shell_policy_capture_requires_its_own_attested_manifest(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    monkeypatch.setenv(ipc._WORKFLOW_MESSAGES_ENV, "sha256:" + "a" * 64)
    if marker is None:
        monkeypatch.delenv(ipc._SHELL_POLICY_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._SHELL_POLICY_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid Shell policy marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_shell_policy() is None
    monkeypatch.setenv(ipc._SHELL_POLICY_ENV, "sha256:" + "a" * 64)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_shell_policy() is None


@pytest.mark.parametrize("size", [True, 0, -1, 1024 * 1024 + 1])
def test_shell_policy_descriptor_rejects_invalid_input_size(size: Any) -> None:
    borrow = _Borrow()
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, {"command": "echo test"},
    )
    with pytest.raises(ipc._ProtocolError, match="Shell policy input size"):
        ipc._start_payload(request, 1, body_input_bytes=size)


@pytest.mark.parametrize(
    "data", [None, [], b"{}", {"command": "x" * (1024 * 1024)}],
)
def test_shell_policy_rejects_invalid_body_before_connecting(
    monkeypatch: pytest.MonkeyPatch, data: Any,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, data,
    )
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid Shell policy input must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="Shell policy input"):
        ipc._invoke(launcher, request, operation="shell_policy")


def test_shell_policy_cannot_use_or_accept_an_unrelated_request_role(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, {"command": "echo test"},
    )
    other = ipc.NativeWorkflowMessagesRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, {},
    )
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("unrelated request role must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    for operation in (
        "provider_prepare", "model_list", "model_save", "application_presentation",
        "workflow_messages", "conversation_complete", "ai_route", "turn_start",
        "turn_cancellation", "guidance_stop",
    ):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, request, operation=operation)
    for wrong in (borrow, other):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, wrong, operation="shell_policy")


@pytest.mark.parametrize("reply", [b"[]", b"{} ", b'{"a":1,"a":2}', b"invalid"])
def test_shell_policy_rejects_noncanonical_or_nonobject_reply(
    monkeypatch: pytest.MonkeyPatch, reply: bytes,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, {},
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._SHELL_POLICY_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_shell_policy()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError):
            captured[1](request)


@pytest.mark.parametrize(
    ("body_sent", "tag", "payload", "oversize"),
    [
        (False, ipc._CHECK, b"", False),
        (False, ipc._PLAN, b"{}", False),
        (False, ipc._INAPPLICABLE, b"", False),
        (True, ipc._BODY_READY, b"", False),
        (True, ipc._PUBLISH_CHECK, b"", False),
        (True, ipc._DISPATCH_CHECK, b"", False),
        (True, ipc._PLAN, b"", True),
    ],
)
def test_shell_policy_rejects_reordered_or_repeated_body_and_effect_claims(
    monkeypatch: pytest.MonkeyPatch, body_sent: bool, tag: int, payload: bytes,
    oversize: bool,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeShellPolicyRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, {},
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if body_sent:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        if oversize:
            peer.sendall(_HEADER.pack(tag, 1024 * 1024 + 1))
        else:
            _send(peer, tag, payload)
        assert _receive(peer) == (ipc._CANCEL, b"")
        if not oversize and tag not in (ipc._PUBLISH_CHECK, ipc._DISPATCH_CHECK):
            _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._SHELL_POLICY_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_shell_policy()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError):
            captured[1](request)


def _mcp_gateway_request(
    borrow: _Borrow, phase: ipc.McpGatewayPhase, data: Any,
) -> ipc.NativeMcpGatewayRequest:
    return ipc.NativeMcpGatewayRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, phase, data,
    )


@pytest.mark.parametrize("phase", ["prepare-call", "project-result"])
@pytest.mark.parametrize(
    ("at_limit", "revoke"), [(False, False), (True, False), (False, True)],
)
def test_mcp_gateway_uses_one_canonical_read_only_phase_body(
    monkeypatch: pytest.MonkeyPatch, phase: ipc.McpGatewayPhase,
    at_limit: bool, revoke: bool,
) -> None:
    borrow = _Borrow(lifetime=10.0)
    input_limit = 64 * 1024 if phase == "prepare-call" else 512 * 1024
    data = {"connection_id": "local", "tool": "echo", "arguments": {"text": ""}}
    data["arguments"]["text"] = (
        "x" * (input_limit - len(ipc.canonical_json(data))) if at_limit else "日本語"
    )
    body = ipc.canonical_json(data)
    result = (
        {"result": "y" * (512 * 1024 - len(b'{"result":""}'))}
        if at_limit else {"content": []}
    )
    reply = ipc.canonical_json(result)
    if at_limit:
        assert len(body) == input_limit
        assert len(reply) == 512 * 1024
    request = _mcp_gateway_request(borrow, phase, data)
    original_canonical = ipc.canonical_json
    serializations = 0

    def canonical(value: Any) -> bytes:
        nonlocal serializations
        if (
            isinstance(value, Mapping)
            and value.keys() == {"connection_id", "tool", "arguments"}
        ):
            serializations += 1
        return original_canonical(value)

    monkeypatch.setattr(ipc, "canonical_json", canonical)

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "mcp_gateway",
        }
        assert start["mcp_gateway"] == {"phase": phase, "input_bytes": len(body)}
        assert start["identity"] == {
            key: value for key, value in vars(borrow.context).items()
            if key != "security_epoch"
        }
        assert start["runtime_instance"] == borrow.runtime_instance
        assert start["security_epoch"] == borrow.context.security_epoch
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert start["deadline_ns"] == numerator * 10**9 // denominator
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        data["arguments"]["text"] = "changed after START"
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        for _ in range(2):
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    if revoke:
        original_decode = ipc._decode_plan

        def decode_and_revoke(payload: bytes, limit: int) -> dict[str, Any]:
            value = original_decode(payload, limit)
            borrow.revoked.set()
            return value

        monkeypatch.setattr(ipc, "_decode_plan", decode_and_revoke)
    manifest = "sha256:" + "b" * 64
    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_mcp_gateway()
        assert captured is not None and captured[0] == manifest
        monkeypatch.delenv(ipc._MCP_GATEWAY_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        if revoke:
            with pytest.raises(PermissionError, match="fixture lease revoked"):
                captured[1](request)
        else:
            assert captured[1](request) == result
    assert serializations == 1
    assert ipc.MCP_GATEWAY_MINIMUM_MEMORY == ipc.MINIMUM_PREPARE_MEMORY


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_mcp_gateway_capture_requires_its_own_manifest(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    monkeypatch.setenv(ipc._CONVERSATION_COMPLETE_ENV, "sha256:" + "a" * 64)
    if marker is None:
        monkeypatch.delenv(ipc._MCP_GATEWAY_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid MCP Gateway marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_mcp_gateway() is None
    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, "sha256:" + "a" * 64)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_mcp_gateway() is None


@pytest.mark.parametrize("phase", ["prepare-call", "project-result"])
@pytest.mark.parametrize("bad_size", [True, 0, -1, "oversize"])
def test_mcp_gateway_descriptor_has_strict_phase_bounds(
    phase: ipc.McpGatewayPhase, bad_size: Any,
) -> None:
    limit = 64 * 1024 if phase == "prepare-call" else 512 * 1024
    size = limit + 1 if bad_size == "oversize" else bad_size
    request = _mcp_gateway_request(_Borrow(), phase, {})
    with pytest.raises(ipc._ProtocolError, match="MCP Gateway phase or input size"):
        ipc._start_payload(request, 1, body_input_bytes=size)


@pytest.mark.parametrize(
    ("phase", "data"),
    [
        (None, {}), ([], {}), ("finish", {}),
        ("prepare-call", None), ("project-result", []),
        ("prepare-call", {"value": "x" * (64 * 1024)}),
        ("project-result", {"value": "x" * (512 * 1024)}),
    ],
)
def test_mcp_gateway_rejects_invalid_phase_or_input_before_connecting(
    monkeypatch: pytest.MonkeyPatch, phase: Any, data: Any,
) -> None:
    request = _mcp_gateway_request(_Borrow(), phase, data)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid MCP Gateway phase or input must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="MCP Gateway"):
        ipc._invoke(launcher, request, operation="mcp_gateway")
    if phase is None or isinstance(phase, list) or phase == "finish":
        with pytest.raises(ipc._ProtocolError, match="MCP Gateway phase or input size"):
            ipc._start_payload(request, 1, body_input_bytes=2)


def test_mcp_gateway_cannot_use_or_accept_other_request_roles(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _mcp_gateway_request(borrow, "prepare-call", {})
    other = ipc.NativeConversationCompleteRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, "prepare", {},
    )
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("unrelated request role must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    for operation in (
        "provider_prepare", "application_presentation", "conversation_complete",
        "workflow_messages", "shell_policy", "ai_route", "turn_start",
        "turn_cancellation", "guidance_stop",
    ):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, request, operation=operation)
    for wrong in (borrow, other):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, wrong, operation="mcp_gateway")


@pytest.mark.parametrize("reply", [b"[]", b"{} ", b'{"a":1,"a":2}', b"invalid"])
def test_mcp_gateway_rejects_noncanonical_or_nonobject_reply(
    monkeypatch: pytest.MonkeyPatch, reply: bytes,
) -> None:
    request = _mcp_gateway_request(_Borrow(), "project-result", {})

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_mcp_gateway()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError):
            captured[1](request)


@pytest.mark.parametrize(
    ("body_sent", "tag", "payload", "oversize"),
    [
        (False, ipc._CHECK, b"", False),
        (False, ipc._PLAN, b"{}", False),
        (False, ipc._INAPPLICABLE, b"", False),
        (False, ipc._BODY_READY, b"unexpected", False),
        (True, ipc._BODY_READY, b"", False),
        (True, ipc._PUBLISH_CHECK, b"", False),
        (True, ipc._DISPATCH_CHECK, b"", False),
        (True, ipc._PLAN, b"", True),
    ],
)
def test_mcp_gateway_rejects_repeated_body_and_effect_permissions(
    monkeypatch: pytest.MonkeyPatch, body_sent: bool, tag: int, payload: bytes,
    oversize: bool,
) -> None:
    request = _mcp_gateway_request(_Borrow(), "prepare-call", {})

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if body_sent:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        if oversize:
            peer.sendall(_HEADER.pack(tag, 512 * 1024 + 1))
        else:
            _send(peer, tag, payload)
        assert _receive(peer) == (ipc._CANCEL, b"")
        if not oversize and not payload and tag not in (
            ipc._PUBLISH_CHECK, ipc._DISPATCH_CHECK,
        ):
            _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""
        elif tag == ipc._PLAN and not oversize:
            _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_mcp_gateway()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError):
            captured[1](request)


@pytest.mark.parametrize("phase", ["prepare-call", "project-result"])
@pytest.mark.parametrize("code", [b"invalid", b"unavailable"])
def test_mcp_gateway_preserves_typed_failure_phase_without_fallback(
    monkeypatch: pytest.MonkeyPatch, phase: ipc.McpGatewayPhase, code: bytes,
) -> None:
    request = _mcp_gateway_request(_Borrow(), phase, {})

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_mcp_gateway()
        assert captured is not None
        with pytest.raises(ipc.NativeMcpGatewayFailure) as error:
            captured[1](request)
        assert error.value.phase == phase
        assert error.value.code == code.decode("ascii")


def _media_workspace() -> dict[str, Any]:
    return {
        "workspace_id": "selected",
        "access": "read_only",
        "mount_revision": 3,
        "canonical_root": "/tmp/選択済み",
        "root_st_dev": 24,
        "root_st_ino": (1 << 64) - 1,
        "root_identity": "b" * 64,
    }


def _file_list_request(
    borrow: _Borrow,
    directory: str = ".",
    recursive: bool = False,
    workspace: Mapping[str, Any] | None = None,
) -> ipc.NativeFileListRequest:
    return ipc.NativeFileListRequest(
        borrow.context,
        borrow.runtime_instance,
        borrow.deadline_monotonic,
        borrow.assert_current,
        directory,
        recursive,
        _media_workspace() if workspace is None else workspace,
    )


@contextmanager
def _served_file_list(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[tuple[str, Callable[[ipc.NativeFileListRequest], dict[str, Any]]]]:
    manifest = "sha256:" + "e" * 64
    monkeypatch.setenv(ipc._FILE_LIST_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_file_list()
        assert captured is not None and captured[0] == manifest
        yield captured


def _receive_file_list_request(
    peer: socket.socket, request: ipc.NativeFileListRequest,
) -> None:
    body = os.fsencode(request.directory)
    tag, payload = _receive(peer)
    assert tag == ipc._START
    start = json.loads(payload)
    assert set(start) == {
        "identity", "security_epoch", "runtime_instance", "deadline_ns",
        "file_list",
    }
    assert start["runtime_instance"] == request.runtime_instance
    assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
    assert start["file_list"] == {
        "input_bytes": len(body),
        "recursive": request.recursive,
        "workspace": ipc._workspace_binding_start(
            request.workspace, operation="File list",
        ),
    }
    _send(peer, ipc._BODY_READY)
    assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)


def _encode_file_list(
    entries: list[tuple[bytes, int, int]],
) -> bytes:
    payload = bytearray(struct.pack("!I", len(entries)))
    for path, kind, size in entries:
        payload.extend(struct.pack("!I", len(path)))
        payload.extend(path)
        payload.extend(struct.pack("!Bq", kind, size))
    return bytes(payload)


def test_file_list_exchanges_raw_directory_and_decodes_original_shape(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_list_request(_Borrow(), "資料/\udcff", recursive=True)
    reply = _encode_file_list([
        (b"a/hello.txt", 1, 19),
        ("a/é".encode(), 2, -1),
        (b"a/\xff", 0, -(1 << 63)),
    ])

    def serve(peer: socket.socket) -> None:
        _receive_file_list_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_list(monkeypatch, serve) as (manifest, list_files):
        assert manifest == "sha256:" + "e" * 64
        monkeypatch.delenv(ipc._FILE_LIST_ENV)
        assert list_files(request) == {
            "workspace_id": "selected",
            "items": [
                {
                    "path": "a/hello.txt", "name": "hello.txt",
                    "is_file": True, "is_dir": False, "size": 19,
                },
                {
                    "path": "a/é", "name": "é",
                    "is_file": False, "is_dir": True, "size": -1,
                },
                {
                    "path": os.fsdecode(b"a/\xff"), "name": os.fsdecode(b"\xff"),
                    "is_file": False, "is_dir": False, "size": -(1 << 63),
                },
            ],
        }


@pytest.mark.parametrize(
    ("directory", "recursive"),
    [
        pytest.param("", False, id="empty"),
        pytest.param("/absolute", False, id="absolute"),
        pytest.param("./src", False, id="dot-component"),
        pytest.param("src//nested", False, id="empty-component"),
        pytest.param("src/../nested", False, id="parent-component"),
        pytest.param("x" * 4097, False, id="character-limit"),
        pytest.param(".", 1, id="recursive-must-be-bool"),
    ],
)
def test_file_list_rejects_noncanonical_body_before_connecting(
    monkeypatch: pytest.MonkeyPatch, directory: str, recursive: Any,
) -> None:
    request = _file_list_request(_Borrow(), directory, recursive)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File list request must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="File list"):
        ipc._invoke(launcher, request, operation="file_list")


@pytest.mark.parametrize(
    ("workspace", "error"),
    [
        pytest.param({"workspace_id": "selected"}, "Workspace binding", id="missing"),
        pytest.param(
            {**_media_workspace(), "access": "read_write"},
            "Workspace binding", id="not-read-only",
        ),
    ],
)
def test_file_list_rejects_invalid_workspace_before_connecting(
    monkeypatch: pytest.MonkeyPatch, workspace: Mapping[str, Any], error: str,
) -> None:
    request = _file_list_request(_Borrow(), workspace=workspace)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File list Workspace must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match=error):
        ipc._invoke(launcher, request, operation="file_list")


@pytest.mark.parametrize(
    ("reply", "error"),
    [
        pytest.param(b"", "result is invalid", id="empty"),
        pytest.param(struct.pack("!I", 1), "result is invalid", id="missing-length"),
        pytest.param(
            struct.pack("!I", 10_001), "item count is invalid", id="too-many",
        ),
        pytest.param(
            _encode_file_list([(b"../secret", 1, 1)]),
            "relative subpath", id="traversal",
        ),
        pytest.param(
            _encode_file_list([(b"/absolute", 1, 1)]),
            "relative subpath", id="absolute",
        ),
        pytest.param(
            _encode_file_list([(b"z", 1, 1), (b"a", 1, 1)]),
            "out of order", id="out-of-order"),
        pytest.param(
            _encode_file_list([(b"valid", 3, 1)]),
            "entry kind", id="invalid-kind"),
        pytest.param(
            _encode_file_list([(b"valid", 1, 1)]) + b"trailing",
            "trailing bytes", id="trailing"),
        pytest.param(
            struct.pack("!II", 1, 4) + b"ab",
            "result is invalid", id="truncated-path"),
    ],
)
def test_file_list_rejects_malformed_binary_reply(
    monkeypatch: pytest.MonkeyPatch, reply: bytes, error: str,
) -> None:
    request = _file_list_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_file_list_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_list(monkeypatch, serve) as (_, list_files):
        with pytest.raises(ipc._ProtocolError, match=error):
            list_files(request)


def test_file_list_preserves_equal_paths_from_a_changing_directory() -> None:
    reply = _encode_file_list([(b"same", 1, 1), (b"same", 1, 1)])
    result = ipc._decode_file_list(reply, "project:one", lambda: 0.1)
    assert [entry["path"] for entry in result["items"]] == ["same", "same"]


def test_file_list_enforces_ten_mebibyte_frame_limit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_list_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_file_list_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        peer.sendall(_HEADER.pack(ipc._PLAN, ipc._FILE_LIST_RESULT_LIMIT + 1))
        assert _receive(peer) == (ipc._CANCEL, b"")
        assert peer.recv(1) == b""

    with _served_file_list(monkeypatch, serve) as (_, list_files):
        with pytest.raises(ipc._ProtocolError, match="cleanup was unconfirmed"):
            list_files(request)


def test_file_list_checks_revocation_while_receiving_binary_frame(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _file_list_request(borrow)
    reply = _encode_file_list([
        (f"item-{index:05d}".encode(), 1, index)
        for index in range(ipc._FILE_LIST_ITEM_LIMIT)
    ])
    assert len(reply) > ipc._FILE_LIST_READ_CHUNK_BYTES

    def serve(peer: socket.socket) -> None:
        _receive_file_list_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        peer.sendall(
            _HEADER.pack(ipc._PLAN, len(reply))
            + reply[:ipc._FILE_LIST_READ_CHUNK_BYTES]
        )
        borrow.revoked.set()
        assert _receive(peer) == (ipc._CANCEL, b"")
        peer.sendall(reply[ipc._FILE_LIST_READ_CHUNK_BYTES:])
        assert peer.recv(1) == b""

    with _served_file_list(monkeypatch, serve) as (_, list_files):
        with pytest.raises(PermissionError, match="fixture lease revoked"):
            list_files(request)


def test_file_list_checks_revocation_after_binary_decode(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _file_list_request(borrow)
    reply = _encode_file_list([(b"file.txt", 1, 7)])
    decode = ipc._decode_file_list

    def decode_and_revoke(
        payload: bytes,
        workspace_id: str,
        wait_seconds: Callable[[], float],
    ) -> dict[str, Any]:
        result = decode(payload, workspace_id, wait_seconds)
        borrow.revoked.set()
        return result

    monkeypatch.setattr(ipc, "_decode_file_list", decode_and_revoke)

    def serve(peer: socket.socket) -> None:
        _receive_file_list_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_list(monkeypatch, serve) as (_, list_files):
        with pytest.raises(PermissionError, match="fixture lease revoked"):
            list_files(request)


def test_file_list_capture_requires_its_exact_manifest_and_launcher(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    manifest = "sha256:" + "e" * 64
    for invalid in (None, "1", "sha256:" + "E" * 64, "sha256:" + "e" * 63):
        if invalid is None:
            monkeypatch.delenv(ipc._FILE_LIST_ENV, raising=False)
        else:
            monkeypatch.setenv(ipc._FILE_LIST_ENV, invalid)

        def forbid_capture() -> None:
            pytest.fail("invalid File list marker must not capture the Launcher")

        monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
        assert ipc.capture_launcher_file_list() is None

    monkeypatch.setenv(ipc._FILE_LIST_ENV, manifest)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_file_list() is None


def _file_search_request(
    borrow: _Borrow,
    directory: str = ".",
    pattern: str = "*.txt",
    workspace: Mapping[str, Any] | None = None,
) -> ipc.NativeFileSearchRequest:
    return ipc.NativeFileSearchRequest(
        borrow.context,
        borrow.runtime_instance,
        borrow.deadline_monotonic,
        borrow.assert_current,
        directory,
        pattern,
        _media_workspace() if workspace is None else workspace,
    )


@contextmanager
def _served_file_search(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[tuple[str, Callable[[ipc.NativeFileSearchRequest], dict[str, Any]]]]:
    manifest = "sha256:" + "d" * 64
    monkeypatch.setenv(ipc._FILE_SEARCH_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_file_search()
        assert captured is not None and captured[0] == manifest
        yield captured


def _receive_file_search_request(
    peer: socket.socket,
    request: ipc.NativeFileSearchRequest,
    expected_body: bytes | None = None,
) -> None:
    directory_bytes = os.fsencode(request.directory)
    body = (
        len(directory_bytes).to_bytes(4, "big")
        + directory_bytes
        + request.pattern.encode("utf-8")
    ) if expected_body is None else expected_body
    tag, payload = _receive(peer)
    assert tag == ipc._START
    start = json.loads(payload)
    assert set(start) == {
        "identity", "security_epoch", "runtime_instance", "deadline_ns",
        "file_search",
    }
    assert start["runtime_instance"] == request.runtime_instance
    assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
    assert start["file_search"] == {
        "input_bytes": len(body),
        "workspace": ipc._workspace_binding_start(
            request.workspace, operation="File search",
        ),
    }
    _send(peer, ipc._BODY_READY)
    assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)


def _encode_file_search(matches: list[bytes]) -> bytes:
    payload = bytearray(b"\x00" + struct.pack("!I", len(matches)))
    for path in matches:
        payload.extend(struct.pack("!I", len(path)))
        payload.extend(path)
    return bytes(payload)


def test_file_search_sends_exact_directory_and_unmodified_pattern_bytes(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    directory = "src\\literal/資料/\udcff"
    pattern = " \n**/[a-z]?é.txt\x00 "
    request = _file_search_request(_Borrow(), directory, pattern)
    directory_bytes = os.fsencode(directory)
    expected_body = (
        len(directory_bytes).to_bytes(4, "big")
        + directory_bytes
        + pattern.encode("utf-8")
    )
    assert directory_bytes.endswith(b"\xff")

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request, expected_body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, _encode_file_search([]))
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (manifest, search_files):
        assert manifest == "sha256:" + "d" * 64
        monkeypatch.delenv(ipc._FILE_SEARCH_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert search_files(request) == {
            "workspace_id": "selected", "pattern": pattern, "matches": [],
        }


def test_file_search_decodes_paths_sorted_by_python_codepoint_order(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_search_request(_Borrow(), "資料", "**/*.txt")
    # The raw bytes put U+E000 before the invalid byte, but fsdecode's Python
    # codepoint order puts the surrogate-escaped path first.
    prefix = os.fsencode(request.directory) + b"/"
    paths = [prefix + name for name in (b"a.txt", b"\xff", "\ue000.txt".encode("utf-8"))]

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, _encode_file_search(paths))
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (_, search_files):
        assert search_files(request) == {
            "workspace_id": "selected",
            "pattern": request.pattern,
            "matches": [os.fsdecode(path) for path in paths],
        }


@pytest.mark.parametrize(
    ("directory", "pattern"),
    [
        pytest.param("", "x", id="empty-directory"),
        pytest.param("/absolute", "x", id="absolute-directory"),
        pytest.param("./src", "x", id="dot-component"),
        pytest.param("src//nested", "x", id="empty-component"),
        pytest.param("src/../nested", "x", id="parent-component"),
        pytest.param("nul\x00dir", "x", id="nul-directory"),
        pytest.param("x" * 4097, "x", id="directory-character-limit"),
        pytest.param(".", "", id="empty-pattern"),
        pytest.param(".", "x" * 4097, id="pattern-character-limit"),
        pytest.param(".", "\udcff", id="non-utf8-pattern"),
        pytest.param(None, "x", id="directory-must-be-str"),
        pytest.param(".", None, id="pattern-must-be-str"),
    ],
)
def test_file_search_rejects_invalid_input_before_connecting(
    monkeypatch: pytest.MonkeyPatch, directory: Any, pattern: Any,
) -> None:
    request = _file_search_request(_Borrow(), directory, pattern)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File search request must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="File search"):
        ipc._invoke(launcher, request, operation="file_search")


@pytest.mark.parametrize(
    "directory", [".", "folder\\literal", "資料/\udcff"],
)
def test_file_search_accepts_dot_and_raw_unix_backslash_directories(
    directory: str,
) -> None:
    request = _file_search_request(_Borrow(), directory, "*.txt")
    body = ipc._file_search_input(request)
    directory_bytes = os.fsencode(directory)
    assert body == (
        len(directory_bytes).to_bytes(4, "big")
        + directory_bytes
        + b"*.txt"
    )


@pytest.mark.parametrize(
    ("workspace", "error"),
    [
        pytest.param({"workspace_id": "selected"}, "Workspace binding", id="missing"),
        pytest.param(
            {**_media_workspace(), "access": "read_write"},
            "Workspace binding", id="not-read-only",
        ),
    ],
)
def test_file_search_rejects_invalid_workspace_before_connecting(
    monkeypatch: pytest.MonkeyPatch,
    workspace: Mapping[str, Any],
    error: str,
) -> None:
    request = _file_search_request(_Borrow(), workspace=workspace)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File search Workspace must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match=error):
        ipc._invoke(launcher, request, operation="file_search")


@pytest.mark.parametrize(
    ("reply", "error"),
    [
        pytest.param(b"", "result is invalid", id="empty"),
        pytest.param(b"\x00" * 4, "result is invalid", id="short-count"),
        pytest.param(
            b"\x00" + struct.pack("!I", 10_001),
            "match count is invalid", id="too-many",
        ),
        pytest.param(
            _encode_file_search([b"../secret"]), "relative subpath", id="traversal",
        ),
        pytest.param(
            _encode_file_search([b"/absolute"]), "relative subpath", id="absolute",
        ),
        pytest.param(
            _encode_file_search([b"a//b"]), "relative subpath", id="empty-component",
        ),
        pytest.param(
            _encode_file_search([b"a/./b"]), "relative subpath", id="dot-component",
        ),
        pytest.param(
            _encode_file_search([b"a/../b"]), "relative subpath", id="parent-component",
        ),
        pytest.param(
            _encode_file_search([b"a\x00b"]), "relative subpath", id="nul",
        ),
        pytest.param(
            _encode_file_search([b"one/two/z", b"one/two/a"]),
            "out of order", id="out-of-order",
        ),
        pytest.param(
            _encode_file_search([b"one/two/valid"]) + b"trailing",
            "trailing bytes", id="trailing",
        ),
        pytest.param(
            _encode_file_search([b"one/twosome/valid"]),
            "outside its directory", id="outside-directory",
        ),
        pytest.param(
            b"\x00" + struct.pack("!II", 1, 4) + b"ab",
            "result is invalid", id="truncated-path",
        ),
        pytest.param(b"\x03", "result is invalid", id="unknown-tag"),
        pytest.param(b"\x02extra", "result is invalid", id="malformed-not-directory"),
        pytest.param(
            b"\x01" + struct.pack("!II", 0, 0),
            "result is invalid", id="zero-errno",
        ),
        pytest.param(
            b"\x01" + struct.pack("!II", 1, 2),
            "result is invalid", id="component-out-of-range",
        ),
    ],
)
def test_file_search_rejects_malformed_binary_reply_after_live(
    monkeypatch: pytest.MonkeyPatch, reply: bytes, error: str,
) -> None:
    request = _file_search_request(_Borrow(), "one/two", "*.txt")

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (_, search_files):
        with pytest.raises(ipc._ProtocolError, match=error):
            search_files(request)


@pytest.mark.parametrize(
    ("directory", "reply", "error_type", "error_number", "filename", "message"),
    [
        pytest.param(
            "docs/reports",
            b"\x01" + struct.pack("!II", errno.EACCES, 1),
            PermissionError, errno.EACCES, "reports", None,
            id="errno-component",
        ),
        pytest.param(
            "docs/reports",
            b"\x01" + struct.pack("!II", errno.ENOENT, 0xFFFFFFFF),
            OSError, errno.ENOENT, None, None,
            id="errno-without-component",
        ),
        pytest.param(
            "docs/reports", b"\x02", NotADirectoryError, None, None,
            "workspace path is not a directory", id="not-directory",
        ),
    ],
)
def test_file_search_rethrows_typed_physical_failure_after_live(
    monkeypatch: pytest.MonkeyPatch,
    directory: str,
    reply: bytes,
    error_type: type[Exception],
    error_number: int | None,
    filename: str | None,
    message: str | None,
) -> None:
    request = _file_search_request(_Borrow(), directory, "*.txt")

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (_, search_files):
        with pytest.raises(error_type) as failure:
            search_files(request)
    if error_number is not None:
        assert isinstance(failure.value, OSError)
        assert failure.value.errno == error_number
        assert failure.value.filename == filename
    if message is not None:
        assert str(failure.value) == message


@pytest.mark.parametrize("code", [b"denied", ipc._LEGACY_READ_FAILURE])
def test_file_search_denials_do_not_fall_back(
    monkeypatch: pytest.MonkeyPatch,
    code: bytes,
) -> None:
    request = _file_search_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (_, search_files):
        with pytest.raises(ipc.NativeFileSearchFailure) as failure:
            search_files(request)
    assert failure.value.code == code.decode("ascii")


def test_file_search_frame_limit_is_enforced_before_body_allocation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_search_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_file_search_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        peer.sendall(_HEADER.pack(ipc._PLAN, ipc._FILE_SEARCH_RESULT_LIMIT + 1))
        assert _receive(peer) == (ipc._CANCEL, b"")
        assert peer.recv(1) == b""

    with _served_file_search(monkeypatch, serve) as (_, search_files):
        with pytest.raises(ipc._ProtocolError, match="cleanup was unconfirmed"):
            search_files(request)


def test_file_search_capture_requires_its_exact_manifest_and_launcher(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    for marker in (None, "1", "sha256:" + "D" * 64, "sha256:" + "d" * 63):
        if marker is None:
            monkeypatch.delenv(ipc._FILE_SEARCH_ENV, raising=False)
        else:
            monkeypatch.setenv(ipc._FILE_SEARCH_ENV, marker)

        def forbid_capture() -> None:
            pytest.fail("invalid File search marker must not capture the Launcher")

        monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
        assert ipc.capture_launcher_file_search() is None

    manifest = "sha256:" + "d" * 64
    monkeypatch.setenv(ipc._FILE_SEARCH_ENV, manifest)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_file_search() is None


def _file_read_request(
    borrow: _Borrow,
    relative_path: str = "資料/report.txt",
    workspace: Mapping[str, Any] | None = None,
) -> ipc.NativeFileReadRequest:
    return ipc.NativeFileReadRequest(
        borrow.context,
        borrow.runtime_instance,
        borrow.deadline_monotonic,
        borrow.assert_current,
        relative_path,
        _media_workspace() if workspace is None else workspace,
    )


@contextmanager
def _served_file_read(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[tuple[str, Callable[[ipc.NativeFileReadRequest], tuple[bytes, int]]]]:
    manifest = "sha256:" + "f" * 64
    monkeypatch.setenv(ipc._FILE_READ_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_file_read()
        assert captured is not None and captured[0] == manifest
        yield captured


def _receive_file_read_request(
    peer: socket.socket, request: ipc.NativeFileReadRequest,
) -> None:
    body = os.fsencode(request.relative_path)
    tag, payload = _receive(peer)
    assert tag == ipc._START
    start = json.loads(payload)
    assert set(start) == {
        "identity", "security_epoch", "runtime_instance", "deadline_ns",
        "file_read",
    }
    assert start["runtime_instance"] == request.runtime_instance
    assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
    assert start["file_read"] == {
        "input_bytes": len(body),
        "workspace": ipc._workspace_binding_start(
            request.workspace, operation="File read",
        ),
    }
    _send(peer, ipc._BODY_READY)
    assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)


def test_file_read_sends_canonical_path_bytes_and_returns_opaque_binary(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    path = "資料\\literal/\udcff.bin"
    request = _file_read_request(_Borrow(), path)
    body = b"\x00\xff\x80contents"
    initial_size = 0x00010203

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(
            peer, ipc._PLAN,
            b"\x00" + struct.pack("!Q", initial_size) + body,
        )
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (manifest, read_file):
        assert manifest == "sha256:" + "f" * 64
        monkeypatch.delenv(ipc._FILE_READ_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert read_file(request) == (body, initial_size)


def test_file_read_accepts_dot_as_the_canonical_workspace_root(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_read_request(_Borrow(), ".")

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, b"\x00" + struct.pack("!Q", 0))
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (_, read_file):
        assert read_file(request) == (b"", 0)


@pytest.mark.parametrize(
    "path",
    [
        None, b"file.txt", "", "/absolute", "d//file", "d/../file",
        "./file", "d/.", "d/", "nul\0file", "x" * 4097,
        "😀" * 4097,
    ],
)
def test_file_read_rejects_noncanonical_path_before_connecting(
    monkeypatch: pytest.MonkeyPatch, path: Any,
) -> None:
    request = _file_read_request(_Borrow(), path)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File read path must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="File read path"):
        ipc._invoke(launcher, request, operation="file_read")


@pytest.mark.parametrize(
    ("workspace", "error"),
    [
        pytest.param({"workspace_id": "selected"}, "Workspace binding", id="missing"),
        pytest.param(
            {**_media_workspace(), "access": "read_write"},
            "Workspace binding", id="not-read-only",
        ),
    ],
)
def test_file_read_rejects_invalid_workspace_before_connecting(
    monkeypatch: pytest.MonkeyPatch, workspace: Mapping[str, Any], error: str,
) -> None:
    request = _file_read_request(_Borrow(), workspace=workspace)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid File read Workspace must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match=error):
        ipc._invoke(launcher, request, operation="file_read")


@pytest.mark.parametrize(
    ("path", "reply", "error_type", "error_number", "filename", "message"),
    [
        pytest.param(
            "docs/report.txt",
            b"\x01" + struct.pack("!II", errno.EACCES, 1),
            PermissionError, errno.EACCES, "report.txt", None,
            id="errno-component",
        ),
        pytest.param(
            "docs/report.txt",
            b"\x01" + struct.pack("!II", errno.ENOENT, 0xFFFFFFFF),
            OSError, errno.ENOENT, None, None,
            id="errno-without-filename",
        ),
        pytest.param(
            "docs/report.txt", b"\x02", PermissionError, None, None,
            "workspace path is not a regular file", id="non-regular",
        ),
        pytest.param(
            "docs/report.txt", b"\x03", ValueError, None, None,
            "file exceeds requested read budget", id="read-budget",
        ),
    ],
)
def test_file_read_rethrows_typed_physical_failure_after_live(
    monkeypatch: pytest.MonkeyPatch,
    path: str,
    reply: bytes,
    error_type: type[Exception],
    error_number: int | None,
    filename: str | None,
    message: str | None,
) -> None:
    request = _file_read_request(_Borrow(), path)

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (_, read_file):
        with pytest.raises(error_type) as failure:
            read_file(request)
    if error_number is not None:
        assert isinstance(failure.value, OSError)
        assert failure.value.errno == error_number
        assert failure.value.filename == filename
    if message is not None:
        assert str(failure.value) == message


def test_file_read_administrative_denial_does_not_become_a_fallback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _file_read_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"denied")
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (_, read_file):
        with pytest.raises(ipc.NativeFileReadFailure) as failure:
            read_file(request)
    assert failure.value.code == "denied"


def test_file_read_lifecycle_is_rechecked_after_the_live_reply(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _file_read_request(borrow)

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        reply = (
            _HEADER.pack(ipc._PLAN, 12)
            + b"\x00" + struct.pack("!Q", 3) + b"abc"
        )
        peer.sendall(reply[:_HEADER.size])
        borrow.revoked.set()
        assert _receive(peer) == (ipc._CANCEL, b"")
        peer.sendall(reply[_HEADER.size:])
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (_, read_file):
        with pytest.raises(PermissionError, match="fixture lease revoked"):
            read_file(request)


@pytest.mark.parametrize(
    ("payload", "error"),
    [
        pytest.param(b"", "result is invalid", id="empty"),
        pytest.param(b"\x00" * 8, "result is invalid", id="short-success-prefix"),
        pytest.param(
            b"\x00" + struct.pack("!Q", ipc._FILE_READ_LIMIT + 1),
            "size is invalid", id="oversized-initial-size",
        ),
        pytest.param(b"\x02extra", "result is invalid", id="malformed-kind"),
        pytest.param(
            b"\x01" + struct.pack("!II", 0, 0),
            "result is invalid", id="zero-errno",
        ),
        pytest.param(
            b"\x01" + struct.pack("!II", errno.ENOENT, 1),
            "result is invalid", id="component-out-of-range",
        ),
        pytest.param(b"\x04", "result is invalid", id="unknown-status"),
    ],
)
def test_file_read_rejects_malformed_binary_reply_after_live(
    monkeypatch: pytest.MonkeyPatch, payload: bytes, error: str,
) -> None:
    request = _file_read_request(_Borrow(), "one.txt")

    def serve(peer: socket.socket) -> None:
        _receive_file_read_request(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, payload)
        assert peer.recv(1) == b""

    with _served_file_read(monkeypatch, serve) as (_, read_file):
        with pytest.raises(ipc._ProtocolError, match=error):
            read_file(request)


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_file_read_capture_requires_its_exact_manifest_and_launcher(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    if marker is None:
        monkeypatch.delenv(ipc._FILE_READ_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._FILE_READ_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid File read marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_file_read() is None
    monkeypatch.setenv(ipc._FILE_READ_ENV, "sha256:" + "f" * 64)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_file_read() is None


def _media_inspect_request(
    borrow: _Borrow, phase: ipc.MediaInspectPhase, data: Any,
) -> ipc.NativeMediaInspectRequest:
    return ipc.NativeMediaInspectRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, phase, data, workspace=_media_workspace(),
    )


def _media_file_read_request(
    borrow: _Borrow, relative_path: str = "文書/report.txt",
) -> ipc.NativeMediaFileReadRequest:
    return ipc.NativeMediaFileReadRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, relative_path, workspace=_media_workspace(),
    )


def _media_file_stat_request(
    borrow: _Borrow, relative_path: str = "文書/report.txt",
) -> ipc.NativeMediaFileStatRequest:
    return ipc.NativeMediaFileStatRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, relative_path, workspace=_media_workspace(),
    )


@contextmanager
def _served_media_file_read(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeMediaFileReadRequest], tuple[bytes, int]]]:
    manifest = "sha256:" + "c" * 64
    monkeypatch.setenv(ipc._MEDIA_FILE_READ_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_file_read()
        assert captured is not None and captured[0] == manifest
        yield captured[1]


@contextmanager
def _served_media_file_stat(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeMediaFileStatRequest], ipc.NativeMediaFileStat]]:
    manifest = "sha256:" + "d" * 64
    monkeypatch.setenv(ipc._MEDIA_FILE_STAT_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_file_stat()
        assert captured is not None and captured[0] == manifest
        yield captured[1]


def _receive_media_file_path(
    peer: socket.socket,
    request: ipc.NativeMediaFileReadRequest | ipc.NativeMediaFileStatRequest,
    *,
    phase: str = "read-document-file",
) -> None:
    body = request.relative_path.encode()
    tag, payload = _receive(peer)
    assert tag == ipc._START
    start = json.loads(payload)
    assert set(start) == {
        "identity", "security_epoch", "runtime_instance", "deadline_ns",
        "media_inspect",
    }
    assert start["runtime_instance"] == request.runtime_instance
    assert start["media_inspect"] == {
        "phase": phase,
        "input_bytes": len(body),
        "workspace": request.workspace,
    }
    _send(peer, ipc._BODY_READY)
    assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)


@pytest.mark.parametrize(
    ("kind", "size", "modified_ns"),
    [
        pytest.param(0, 0, 0, id="zero"),
        pytest.param(1, (1 << 64) - 1, -1, id="large-file-before-epoch"),
        pytest.param(2, 0x0102030405060708, (1 << 127) - 1, id="wide-positive"),
        pytest.param(1, 17, -(1 << 127), id="wide-negative"),
    ],
)
def test_media_file_stat_preserves_exact_metadata(
    monkeypatch: pytest.MonkeyPatch, kind: int, size: int, modified_ns: int,
) -> None:
    request = _media_file_stat_request(_Borrow())
    reply = struct.pack("!BQ", kind, size) + modified_ns.to_bytes(
        16, "big", signed=True,
    )

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request, phase="stat-media-file")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_media_file_stat(monkeypatch, serve) as stat:
        monkeypatch.delenv(ipc._MEDIA_FILE_STAT_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert stat(request) == ipc.NativeMediaFileStat(kind, size, modified_ns)


@pytest.mark.parametrize(
    ("body", "size"),
    [
        pytest.param(b"", 0, id="empty"),
        pytest.param(b"\xff\xfe\x00", 0x010203, id="binary-short-read"),
        pytest.param(b"\x00" * (4 * 1024 * 1024), 4 * 1024 * 1024, id="max-reply"),
    ],
)
def test_media_file_read_preserves_binary_result_and_independent_file_size(
    monkeypatch: pytest.MonkeyPatch, body: bytes, size: int,
) -> None:
    path = "d/" + "é" * 2047
    assert len(path.encode()) == 4096
    request = _media_file_read_request(_Borrow(), path)

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, struct.pack("!Q", size) + body)
        assert peer.recv(1) == b""

    with _served_media_file_read(monkeypatch, serve) as read:
        monkeypatch.delenv(ipc._MEDIA_FILE_READ_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert read(request) == (body, size)


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_media_file_read_capture_requires_its_own_manifest(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    manifest = "sha256:" + "a" * 64
    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, manifest)
    if marker is None:
        monkeypatch.delenv(ipc._MEDIA_FILE_READ_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._MEDIA_FILE_READ_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid File Read marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_media_file_read() is None
    monkeypatch.setenv(ipc._MEDIA_FILE_READ_ENV, manifest)
    monkeypatch.delenv(ipc._MEDIA_INSPECT_ENV)
    assert ipc.capture_launcher_media_inspect() is None
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_media_file_read() is None


@pytest.mark.parametrize(
    "path",
    [
        None, b"file.txt", "", "/absolute", "d//file", "d/../file",
        "./file", "d/", "d\\file", "nul\0file", "\ud800",
        "x" * 4097, "d/" + "é" * 2047 + "x",
    ],
)
@pytest.mark.parametrize(
    "request_factory", [_media_file_read_request, _media_file_stat_request],
    ids=["read", "stat"],
)
def test_media_file_rejects_invalid_path_before_connecting(
    monkeypatch: pytest.MonkeyPatch,
    path: Any,
    request_factory: Callable[
        [_Borrow, Any], ipc.NativeMediaFileReadRequest | ipc.NativeMediaFileStatRequest
    ],
) -> None:
    request = request_factory(_Borrow(), path)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid Media File path must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="Media File path"):
        ipc._invoke(launcher, request, operation="media_inspect")


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_media_file_stat_capture_requires_its_own_manifest(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    inspect_manifest = "sha256:" + "a" * 64
    read_manifest = "sha256:" + "b" * 64
    stat_manifest = "sha256:" + "c" * 64
    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, inspect_manifest)
    monkeypatch.setenv(ipc._MEDIA_FILE_READ_ENV, read_manifest)
    if marker is None:
        monkeypatch.delenv(ipc._MEDIA_FILE_STAT_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._MEDIA_FILE_STAT_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid Media File stat marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_media_file_stat() is None

    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: launcher)
    inspect = ipc.capture_launcher_media_inspect()
    read = ipc.capture_launcher_media_file_read()
    assert inspect is not None and inspect[0] == inspect_manifest
    assert read is not None and read[0] == read_manifest

    monkeypatch.setenv(ipc._MEDIA_FILE_STAT_ENV, stat_manifest)
    monkeypatch.delenv(ipc._MEDIA_INSPECT_ENV)
    monkeypatch.delenv(ipc._MEDIA_FILE_READ_ENV)
    assert ipc.capture_launcher_media_inspect() is None
    assert ipc.capture_launcher_media_file_read() is None
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_media_file_stat() is None


@pytest.mark.parametrize(
    ("reply", "frame_size", "error"),
    [
        pytest.param(b"", None, "stat result is invalid", id="empty"),
        pytest.param(b"\x00" * 24, None, "stat result is invalid", id="short"),
        pytest.param(b"\x03" + b"\x00" * 24, None, "stat result is invalid", id="kind"),
        pytest.param(
            b"", 26, "cleanup was unconfirmed", id="oversize-header-without-body",
        ),
    ],
)
def test_media_file_stat_rejects_malformed_binary_result(
    monkeypatch: pytest.MonkeyPatch, reply: bytes, frame_size: int | None, error: str,
) -> None:
    request = _media_file_stat_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request, phase="stat-media-file")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if frame_size is None:
            _send(peer, ipc._PLAN, reply)
        else:
            peer.sendall(_HEADER.pack(ipc._PLAN, frame_size))
            assert _receive(peer) == (ipc._CANCEL, b"")
        assert peer.recv(1) == b""

    with _served_media_file_stat(monkeypatch, serve) as stat:
        with pytest.raises(ipc._ProtocolError, match=error):
            stat(request)


@pytest.mark.parametrize(
    ("stage", "tag", "payload"),
    [
        pytest.param("start", ipc._INAPPLICABLE, b"", id="inapplicable"),
        pytest.param("start", ipc._CHECK, b"", id="check-before-path"),
        pytest.param("body", ipc._PLAN, b"\x00" * 25, id="plan-before-live"),
        pytest.param("live", ipc._PUBLISH_CHECK, b"", id="publication"),
        pytest.param("live", ipc._DISPATCH_CHECK, b"", id="dispatch"),
        pytest.param("live", ipc._FAILURE, b"legacy-read-required", id="legacy-read"),
    ],
)
def test_media_file_stat_requires_live_and_refuses_effects_and_fallback(
    monkeypatch: pytest.MonkeyPatch, stage: str, tag: int, payload: bytes,
) -> None:
    request = _media_file_stat_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        if stage == "start":
            assert _receive(peer)[0] == ipc._START
        else:
            _receive_media_file_path(peer, request, phase="stat-media-file")
        if stage == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, tag, payload)
        assert _receive(peer) == (ipc._CANCEL, b"")
        if stage != "live":
            _send(peer, ipc._FAILURE, b"denied")
        assert peer.recv(1) == b""

    with _served_media_file_stat(monkeypatch, serve) as stat:
        with pytest.raises(ipc._ProtocolError):
            stat(request)


@pytest.mark.parametrize(
    ("reply", "error"),
    [
        pytest.param(b"\x00" * 7, "result length", id="short-size-prefix"),
        pytest.param(
            struct.pack("!Q", 4 * 1024 * 1024 + 1), "size is invalid",
            id="oversize-file",
        ),
    ],
)
def test_media_file_read_rejects_malformed_binary_result_after_live(
    monkeypatch: pytest.MonkeyPatch, reply: bytes, error: str,
) -> None:
    request = _media_file_read_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_media_file_read(monkeypatch, serve) as read:
        with pytest.raises(ipc._ProtocolError, match=error):
            read(request)


@pytest.mark.parametrize(
    ("stage", "tag", "payload", "frame_size"),
    [
        pytest.param("start", ipc._INAPPLICABLE, b"", None, id="inapplicable"),
        pytest.param("start", ipc._CHECK, b"", None, id="check-before-path"),
        pytest.param("body", ipc._PLAN, b"\x00" * 8, None, id="plan-before-live"),
        pytest.param("live", ipc._PUBLISH_CHECK, b"", None, id="publication"),
        pytest.param("live", ipc._DISPATCH_CHECK, b"", None, id="dispatch"),
        pytest.param(
            "live", ipc._FAILURE, b"legacy-read-required", None, id="legacy-read",
        ),
        pytest.param(
            "live", ipc._PLAN, b"", 4 * 1024 * 1024 + 9, id="oversize-frame",
        ),
    ],
)
def test_media_file_read_requires_live_and_refuses_publication_and_fallback(
    monkeypatch: pytest.MonkeyPatch, stage: str, tag: int,
    payload: bytes, frame_size: int | None,
) -> None:
    request = _media_file_read_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        if stage == "start":
            assert _receive(peer)[0] == ipc._START
        else:
            _receive_media_file_path(peer, request)
        if stage == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        if frame_size is None:
            _send(peer, tag, payload)
        else:
            peer.sendall(_HEADER.pack(tag, frame_size))
        assert _receive(peer) == (ipc._CANCEL, b"")
        if stage != "live":
            _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""

    with _served_media_file_read(monkeypatch, serve) as read:
        with pytest.raises(ipc._ProtocolError):
            read(request)


def test_media_file_read_uses_typed_failure_with_its_wire_phase(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _media_file_read_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"unavailable")
        assert peer.recv(1) == b""

    with _served_media_file_read(monkeypatch, serve) as read:
        with pytest.raises(ipc.NativeMediaInspectFailure) as failure:
            read(request)
        assert failure.value.phase == "read-document-file"
        assert failure.value.code == "unavailable"


def test_media_file_stat_uses_typed_failure_with_its_wire_phase(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _media_file_stat_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        _receive_media_file_path(peer, request, phase="stat-media-file")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"unavailable")
        assert peer.recv(1) == b""

    with _served_media_file_stat(monkeypatch, serve) as stat:
        with pytest.raises(ipc.NativeMediaInspectFailure) as failure:
            stat(request)
        assert failure.value.phase == "stat-media-file"
        assert failure.value.code == "unavailable"


@pytest.mark.parametrize("phase", ["prepare-inspection", "project-result"])
@pytest.mark.parametrize(
    "reply", [
        b"", b"not JSON",
        '{"x":1.2500,"n":900719925474099312345,"text":"日本語"}\n'.encode(),
    ],
)
def test_media_inspect_preserves_exact_raw_utf8_without_json_processing(
    monkeypatch: pytest.MonkeyPatch, phase: ipc.MediaInspectPhase, reply: bytes,
) -> None:
    borrow = _Borrow()
    body = (
        b' {"fraction":1.2500,"negative_zero":-0.0,'
        b'"integer":900719925474099312345,"workspace_id":"public-value"}\n'
    )
    request = _media_inspect_request(borrow, phase, body)
    def forbid_document_codec(*_args: object) -> None:
        pytest.fail("Media Inspect must carry opaque UTF-8 documents")

    monkeypatch.setattr(ipc, "canonical_json", forbid_document_codec)
    monkeypatch.setattr(ipc, "_decode_plan", forbid_document_codec)

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "media_inspect",
        }
        assert start["media_inspect"] == {
            "phase": phase, "input_bytes": len(body), "workspace": request.workspace,
        }
        assert start["runtime_instance"] == borrow.runtime_instance
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    manifest = "sha256:" + "c" * 64
    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, manifest)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_inspect()
        assert captured is not None and captured[0] == manifest
        monkeypatch.delenv(ipc._MEDIA_INSPECT_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert captured[1](request) == reply.decode("utf-8")
    assert ipc.MEDIA_INSPECT_MINIMUM_MEMORY == ipc.MINIMUM_PREPARE_MEMORY


@pytest.mark.parametrize("phase", ["prepare-inspection", "project-result"])
def test_media_inspect_exact_byte_limits_do_not_copy_or_reencode_input(
    phase: ipc.MediaInspectPhase,
) -> None:
    limit = (
        64 * 1024 if phase == "prepare-inspection"
        else 6 * 4 * 1024 * 1024 + 64 * 1024
    )
    body = b"x" * limit
    request = _media_inspect_request(_Borrow(), phase, body)
    assert ipc._media_inspect_input(request, lambda: 1.0) is body
    start = json.loads(ipc._start_payload(request, 1, body_input_bytes=limit))
    assert start["media_inspect"] == {
        "phase": phase, "input_bytes": limit, "workspace": request.workspace,
    }
    with pytest.raises(ipc._ProtocolError, match="Media Inspect phase or input size"):
        ipc._media_inspect_input(replace(request, input=body + b"x"), lambda: 1.0)
    for invalid_size in (True, 0, -1, limit + 1):
        with pytest.raises(
            ipc._ProtocolError, match="Media Inspect phase or input size",
        ):
            ipc._start_payload(request, 1, body_input_bytes=invalid_size)


@pytest.mark.parametrize(
    "changes",
    [
        {"extra": "extra"},
        {"workspace_id": "a" * 129},
        {"workspace_id": "é"},
        {"workspace_id": "a/b"},
        {"access": "read_write"},
        {"mount_revision": "1"},
        {"mount_revision": -1},
        {"root_st_dev": True},
        {"root_st_ino": 1.0},
        {"root_st_ino": 1 << 64},
        {"canonical_root": "relative"},
        {"canonical_root": "/nul\0path"},
        {"canonical_root": "/\ud800"},
        {"canonical_root": "/" + "é" * 2048},
        {"root_identity": "b" * 63},
        {"root_identity": "B" * 64},
    ],
)
def test_media_inspect_rejects_invalid_workspace_metadata(
    changes: Mapping[str, Any],
) -> None:
    request = _media_inspect_request(_Borrow(), "prepare-inspection", b"{}")
    with pytest.raises(ipc._ProtocolError, match="Media Inspect Workspace binding"):
        ipc._start_payload(
            replace(request, workspace={**request.workspace, **changes}),
            1,
            body_input_bytes=2,
        )


@pytest.mark.parametrize(
    "request_factory",
    [
        pytest.param(
            lambda borrow: _media_inspect_request(borrow, "prepare-inspection", b"{}"),
            id="media_inspect",
        ),
        pytest.param(_media_file_read_request, id="media_file_read"),
        pytest.param(_media_file_stat_request, id="media_file_stat"),
    ],
)
def test_media_inspect_requires_every_workspace_field(
    request_factory: Callable[
        [_Borrow],
        ipc.NativeMediaInspectRequest
        | ipc.NativeMediaFileReadRequest
        | ipc.NativeMediaFileStatRequest,
    ],
) -> None:
    request = request_factory(_Borrow())
    for missing in request.workspace:
        incomplete = dict(request.workspace)
        del incomplete[missing]
        with pytest.raises(ipc._ProtocolError, match="Media Inspect Workspace binding"):
            ipc._start_payload(
                replace(request, workspace=incomplete), 1, body_input_bytes=2,
            )


def test_media_inspect_accepts_workspace_metadata_at_wire_bounds() -> None:
    request = _media_inspect_request(_Borrow(), "prepare-inspection", b"{}")
    workspace = {
        **request.workspace,
        "workspace_id": "a" + ":" * 127,
        "canonical_root": "/" + "é" * 2047 + "a",
        "mount_revision": 0,
    }
    start = ipc._start_payload(
        replace(request, workspace=workspace), 1, body_input_bytes=2,
    )
    assert json.loads(start)["media_inspect"]["workspace"] == workspace


def test_media_inspect_utf8_keeps_split_codepoints_and_live_checks() -> None:
    body = b"x" * (64 * 1024 - 1) + "日本語".encode()
    request = _media_inspect_request(_Borrow(), "project-result", body)
    assert ipc._media_inspect_input(request, lambda: 1.0) is body
    checks = 0

    def revoked() -> float:
        nonlocal checks
        checks += 1
        if checks == 3:
            raise PermissionError("fixture lease revoked during UTF-8 validation")
        return 1.0

    with pytest.raises(PermissionError, match="during UTF-8 validation"):
        ipc._media_inspect_input(request, revoked)
    assert checks == 3


@pytest.mark.parametrize(
    "marker", [None, "1", "sha256:" + "A" * 64, "sha256:" + "a" * 63],
)
def test_media_inspect_capture_requires_its_own_manifest(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    monkeypatch.setenv(ipc._MCP_GATEWAY_ENV, "sha256:" + "a" * 64)
    if marker is None:
        monkeypatch.delenv(ipc._MEDIA_INSPECT_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, marker)

    def forbid_capture() -> None:
        pytest.fail("invalid Media Inspect marker must not capture the Launcher")

    monkeypatch.setattr(ipc, "_capture_launcher", forbid_capture)
    assert ipc.capture_launcher_media_inspect() is None
    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, "sha256:" + "a" * 64)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_media_inspect() is None


@pytest.mark.parametrize(
    ("phase", "body"),
    [
        (None, b"{}"), ([], b"{}"), ("prepare", b"{}"),
        ("prepare-inspection", {}), ("prepare-inspection", "{}"),
        ("prepare-inspection", bytearray(b"{}")),
        ("prepare-inspection", b""), ("prepare-inspection", b"\xff"),
        ("project-result", b"\xe2\x82"),
    ],
)
def test_media_inspect_rejects_invalid_raw_input_before_connecting(
    monkeypatch: pytest.MonkeyPatch, phase: Any, body: Any,
) -> None:
    request = _media_inspect_request(_Borrow(), phase, body)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid Media Inspect input must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    with pytest.raises(ipc._ProtocolError, match="Media Inspect"):
        ipc._invoke(launcher, request, operation="media_inspect")


def test_media_inspect_cannot_borrow_another_operation_or_request_role(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _media_inspect_request(borrow, "prepare-inspection", b"{}")
    other = _mcp_gateway_request(borrow, "prepare-call", {})
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("unrelated role must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    for operation in (
        "provider_prepare", "mcp_gateway", "shell_policy", "conversation_complete",
        "workflow_messages", "turn_start", "turn_cancellation", "guidance_stop",
    ):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, request, operation=operation)
    for wrong in (borrow, other):
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            ipc._invoke(launcher, wrong, operation="media_inspect")


@pytest.mark.parametrize("loss", ["missing-guard", "revocation", "deadline"])
def test_media_inspect_requires_current_lifetime_before_connecting(
    monkeypatch: pytest.MonkeyPatch, loss: str,
) -> None:
    borrow = _Borrow(lifetime=-1.0 if loss == "deadline" else 3.0)
    request = _media_inspect_request(borrow, "prepare-inspection", b"{}")
    if loss == "missing-guard":
        request = replace(request, assert_current=None)
    elif loss == "revocation":
        borrow.revoked.set()
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")

    def forbid_connect(*_args: object) -> None:
        pytest.fail("invalid Media Inspect lifetime must not connect")

    monkeypatch.setattr(ipc, "_connect_launcher", forbid_connect)
    expected = {
        "missing-guard": TypeError,
        "revocation": PermissionError,
        "deadline": TimeoutError,
    }[loss]
    with pytest.raises(expected):
        ipc._invoke(launcher, request, operation="media_inspect")


@pytest.mark.parametrize(
    ("stage", "tag", "payload", "oversize"),
    [
        ("start", ipc._CHECK, b"", False),
        ("start", ipc._INAPPLICABLE, b"", False),
        ("start", ipc._BODY_READY, b"unexpected", False),
        ("body", ipc._PLAN, b"raw result without live proof", False),
        ("live", ipc._BODY_READY, b"", False),
        ("live", ipc._PUBLISH_CHECK, b"", False),
        ("live", ipc._DISPATCH_CHECK, b"", False),
        ("live", ipc._PLAN, b"", True),
    ],
)
def test_media_inspect_requires_live_body_order_and_refuses_effect_permissions(
    monkeypatch: pytest.MonkeyPatch, stage: str, tag: int, payload: bytes,
    oversize: bool,
) -> None:
    request = _media_inspect_request(_Borrow(), "prepare-inspection", b"{}")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if stage != "start":
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        if stage == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        if oversize:
            peer.sendall(_HEADER.pack(tag, 6 * 4 * 1024 * 1024 + 64 * 1024 + 1))
        else:
            _send(peer, tag, payload)
        assert _receive(peer) == (ipc._CANCEL, b"")
        if (
            not oversize and tag not in (ipc._PUBLISH_CHECK, ipc._DISPATCH_CHECK)
            and not (tag == ipc._BODY_READY and payload)
        ):
            _send(peer, ipc._FAILURE, b"denied")
            assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_inspect()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError):
            captured[1](request)


def test_media_inspect_rejects_invalid_utf8_result_after_worker_drains(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _media_inspect_request(_Borrow(), "project-result", b"{}")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, b"\xff")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_inspect()
        assert captured is not None
        with pytest.raises(ipc._ProtocolError, match="result is not UTF-8"):
            captured[1](request)


@pytest.mark.parametrize("loss", ["revocation", "deadline"])
@pytest.mark.parametrize(
    "file_read",
    [
        pytest.param(False, id="media_inspect"),
        pytest.param(True, id="media_file_read"),
    ],
)
def test_media_inspect_discards_and_drains_partial_result_after_lifetime_loss(
    monkeypatch: pytest.MonkeyPatch, loss: str, file_read: bool,
) -> None:
    borrow = _Borrow()
    if file_read:
        request = _media_file_read_request(borrow)
        reply = struct.pack("!Q", 17) + b"\xff\x00"
    else:
        request = _media_inspect_request(borrow, "project-result", b"{}")
        reply = b'{"exact":1.2500}'
    split = 3
    triggered = threading.Event()
    expired = threading.Event()
    monotonic_ns = ipc.time.monotonic_ns
    numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
    deadline_ns = numerator * 10**9 // denominator
    receive_into = ipc._Exchange._receive_into

    def receive_with_loss(
        self: ipc._Exchange, buffer: bytearray, wait_seconds: Callable[[], float],
    ) -> None:
        def check() -> float:
            if (
                not triggered.is_set() and self.frame_payload is not None
                and self.frame_header[0] == ipc._PLAN and self.frame_received >= split
            ):
                triggered.set()
                if loss == "revocation":
                    borrow.revoked.set()
                else:
                    expired.set()
            return wait_seconds()

        return receive_into(self, buffer, check)

    monkeypatch.setattr(ipc._Exchange, "_receive_into", receive_with_loss)
    monkeypatch.setattr(
        ipc.time, "monotonic_ns",
        lambda: deadline_ns + 1 if expired.is_set() else monotonic_ns(),
    )

    def serve(peer: socket.socket) -> None:
        if isinstance(request, ipc.NativeMediaFileReadRequest):
            _receive_media_file_path(peer, request)
        else:
            assert _receive(peer)[0] == ipc._START
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        peer.sendall(_HEADER.pack(ipc._PLAN, len(reply)) + reply[:split])
        assert _receive(peer) == (ipc._CANCEL, b"")
        peer.sendall(reply[split:])
        assert peer.recv(1) == b""

    expected = PermissionError if loss == "revocation" else TimeoutError
    if isinstance(request, ipc.NativeMediaFileReadRequest):
        with _served_media_file_read(monkeypatch, serve) as read:
            with pytest.raises(expected):
                read(request)
    else:
        monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, "sha256:" + "a" * 64)
        with _served(monkeypatch, serve):
            captured = ipc.capture_launcher_media_inspect()
            assert captured is not None
            with pytest.raises(expected):
                captured[1](request)
    assert triggered.is_set()


@pytest.mark.parametrize("phase", ["prepare-inspection", "project-result"])
def test_media_inspect_typed_failure_preserves_phase_and_has_no_fallback(
    monkeypatch: pytest.MonkeyPatch, phase: ipc.MediaInspectPhase,
) -> None:
    request = _media_inspect_request(_Borrow(), phase, b"{}")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, b"{}")
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"invalid")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._MEDIA_INSPECT_ENV, "sha256:" + "a" * 64)
    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_media_inspect()
        assert captured is not None
        with pytest.raises(ipc.NativeMediaInspectFailure) as failure:
            captured[1](request)
        assert failure.value.phase == phase
        assert failure.value.code == "invalid"


@pytest.mark.parametrize(
    ("operation", "value", "publication", "lose_reply"),
    [
        ("admit", None, False, False),
        ("recover-source", {"request": {"turn_id": "calendar:one"}}, False, False),
        ("has-source", False, False, False),
        ("finish", {"status": "completed"}, True, False),
        ("finish", {"status": "completed"}, True, True),
    ],
)
def test_scheduled_source_ledger_is_funded_and_fences_publication(
    monkeypatch: pytest.MonkeyPatch,
    operation: ipc.ScheduledSourceLedgerOperation, value: Any,
    publication: bool, lose_reply: bool,
) -> None:
    borrow = _Borrow()
    caller = "calendar-manual"
    request = ipc.NativeScheduledSourceLedgerRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        caller=caller,
        operation=operation,
        input={"key": "occurrence"},
    )
    body = ipc.canonical_json(dict(request.input))

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        assert json.loads(payload)["scheduled_source_ledger"] == {
            "caller": caller, "operation": operation, "input_bytes": len(body),
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if publication:
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        if lose_reply:
            _send(peer, ipc._FAILURE, ipc._PUBLICATION_UNCONFIRMED)
        else:
            _send(peer, ipc._PLAN, ipc.canonical_json({"value": value}))

    monkeypatch.setenv(ipc._SCHEDULED_SOURCE_LEDGER_ENV, "1")
    monkeypatch.setenv(ipc._SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS[caller], "1")
    monkeypatch.delenv(ipc._SCHEDULED_SOURCE_LEDGER_ROLE_MARKERS["calendar"], raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_scheduled_source_ledger("calendar") is None
        invoke = ipc.capture_launcher_scheduled_source_ledger(caller)
        assert invoke is not None
        if lose_reply:
            with pytest.raises(ipc.HostPublicationUnconfirmed):
                invoke(request)
        else:
            assert invoke(request) == {"value": value}


_JOB_STATUS_ROW = b'{"status":"running","amount":NaN,"fraction":1.5}'


def _job_dispatch_status_request(
    borrow: _Borrow, operation: ipc.JobDispatchStatusOperation = "read",
) -> ipc.NativeJobDispatchStatusRequest:
    value = {"key": "calendar-status:one"}
    if operation == "settle":
        value.update({
            "observed": base64.b64encode(_JOB_STATUS_ROW).decode("ascii"),
            "status": "completed",
            "result": base64.b64encode(b'{"ok":true}').decode("ascii"),
        })
    return ipc.NativeJobDispatchStatusRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        operation=operation,
        input=value,
        mark_publication_possible=(lambda: None) if operation == "settle" else None,
    )


@contextmanager
def _served_job_dispatch_status(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[
    [ipc.NativeJobDispatchStatusRequest], bytes | None | ipc.NativeJobDispatchStatusFinal,
]]:
    monkeypatch.setenv(ipc._JOB_DISPATCH_STATUS_ENV, "1")
    with _served(monkeypatch, serve):
        invoke = ipc.capture_launcher_job_dispatch_status()
        assert invoke is not None
        yield invoke


@pytest.mark.parametrize("marker", [None, "", "0", "true", "2"])
def test_job_dispatch_status_capture_requires_exact_launcher_marker(
    monkeypatch: pytest.MonkeyPatch, marker: str | None,
) -> None:
    if marker is None:
        monkeypatch.delenv(ipc._JOB_DISPATCH_STATUS_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._JOB_DISPATCH_STATUS_ENV, marker)
    monkeypatch.setattr(
        ipc, "_capture_launcher",
        lambda: pytest.fail("disabled status transport must not capture Launcher"),
    )
    assert ipc.capture_launcher_job_dispatch_status() is None


@pytest.mark.parametrize(("operation", "row"), [
    ("read", None), ("read", _JOB_STATUS_ROW), ("settle", _JOB_STATUS_ROW),
])
def test_job_dispatch_status_exchanges_canonical_body_and_opaque_original_row(
    monkeypatch: pytest.MonkeyPatch,
    operation: ipc.JobDispatchStatusOperation, row: bytes | None,
) -> None:
    request = _job_dispatch_status_request(_Borrow(), operation)
    marks: list[bool] = []
    if operation == "settle":
        request = replace(request, mark_publication_possible=lambda: marks.append(True))
    body = ipc.canonical_json(dict(request.input))

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "job_dispatch_status",
        }
        assert start["job_dispatch_status"] == {
            "operation": operation, "input_bytes": len(body),
        }
        assert start["identity"]["profile_id"] == request.context.profile_id
        assert start["runtime_instance"] == request.runtime_instance
        assert start["deadline_ns"] <= int(request.deadline_monotonic * 10**9)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if operation == "settle":
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            assert marks == [True]
        _send(peer, ipc._PLAN, ipc.canonical_json({
            "row": None if row is None else base64.b64encode(row).decode("ascii"),
        }))

    with _served_job_dispatch_status(monkeypatch, serve) as invoke:
        assert invoke(request) == row
    assert marks == ([True] if operation == "settle" else [])


def test_job_dispatch_status_captures_read_only_native_final_row(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    row = b'{"status":"completed","result":{"text":"retained"}}'
    request = _job_dispatch_status_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (
            ipc._ORCHESTRATION_INPUT, ipc.canonical_json(dict(request.input)),
        )
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, ipc.canonical_json({
            "final": base64.b64encode(row).decode("ascii"),
        }))
        assert peer.recv(1) == b""

    with _served_job_dispatch_status(monkeypatch, serve) as invoke:
        response = invoke(request)
    assert isinstance(response, ipc.NativeJobDispatchStatusFinal)
    assert response.row == row


@pytest.mark.parametrize("value", [
    None, False, 1, [], {}, "", "Zh==", "Zg===", "Zg", "-_==", "e30=\n",
    base64.b64encode(b"x" * (256 * 1024 + 1)).decode("ascii"),
])
def test_job_dispatch_status_rejects_invalid_native_final_bytes(value: Any) -> None:
    with pytest.raises(ipc._ProtocolError):
        ipc._decode_job_dispatch_status(
            ipc.canonical_json({"final": value}), "read", publication_possible=False,
        )


@pytest.mark.parametrize("payload", [
    b'{"final":"e30=","row":null}',
    b'{"final":"e30=","extra":false}',
    b'{ "final":"e30="}',
    b'{"final":"e30=","final":"e30="}',
])
def test_job_dispatch_status_rejects_nonexact_native_final_reply(payload: bytes) -> None:
    with pytest.raises(ipc._ProtocolError):
        ipc._decode_job_dispatch_status(payload, "read", publication_possible=False)


@pytest.mark.parametrize("publication_possible", [False, True])
def test_job_dispatch_status_never_accepts_native_final_on_settlement(
    publication_possible: bool,
) -> None:
    with pytest.raises(ipc._ProtocolError):
        ipc._decode_job_dispatch_status(
            b'{"final":"e30="}', "settle",
            publication_possible=publication_possible,
        )


@pytest.mark.parametrize(("operation", "live", "failure", "error_type"), [
    ("read", False, b"requires-legacy-codec", ipc._ProtocolError),
    ("read", True, b"requires-legacy-codec", ipc.NativeJobDispatchStatusLegacyCodec),
    ("settle", True, b"requires-legacy-codec", ipc.NativeJobDispatchStatusLegacyCodec),
    ("read", True, b"denied", ipc._ProtocolError),
    ("read", True, b"limit-exceeded", ipc._ProtocolError),
    ("read", True, b"unavailable", ipc._ProtocolError),
    ("read", True, b"internal", ipc._ProtocolError),
    ("settle", True, b"publication-unconfirmed", ipc._ProtocolError),
])
def test_job_dispatch_status_only_typed_live_prepermit_codec_allows_fallback(
    monkeypatch: pytest.MonkeyPatch,
    operation: ipc.JobDispatchStatusOperation, live: bool,
    failure: bytes, error_type: type[RuntimeError],
) -> None:
    request = _job_dispatch_status_request(_Borrow(), operation)
    marks: list[bool] = []
    if operation == "settle":
        request = replace(request, mark_publication_possible=lambda: marks.append(True))

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        if live:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, failure)
        assert peer.recv(1) == b""

    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(error_type),
    ):
        invoke(request)
    assert marks == []


@pytest.mark.parametrize("terminal", [
    None,
    (ipc._FAILURE, b"requires-legacy-codec"),
    (ipc._FAILURE, b"publication-unconfirmed"),
    (ipc._FAILURE, b"denied"),
    (ipc._PLAN, b'{"row":null}'),
    (ipc._PLAN, b'{"row":"Zg==="}'),
    (ipc._PLAN, b'{"row":"Zh=="}'),
    (ipc._PLAN, b'{"row":"e30=", "extra":false}'),
    (ipc._PLAN, b'{ "row":"e30="}'),
    (ipc._PUBLISH_CHECK, b""),
])
def test_job_dispatch_status_never_falls_back_after_publication_permit(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        if terminal is not None:
            _send(peer, *terminal)
            if terminal[0] == ipc._PUBLISH_CHECK:
                assert _receive(peer) == (ipc._CANCEL, b"")
                _send(peer, ipc._FAILURE, b"cancelled")
            assert peer.recv(1) == b""

    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        invoke(_job_dispatch_status_request(_Borrow(), "settle"))


@pytest.mark.parametrize("effect", ["raise", "revoke", "legacy-codec"])
def test_job_dispatch_status_marks_publication_before_offering_permit_bytes(
    monkeypatch: pytest.MonkeyPatch, effect: str,
) -> None:
    borrow = _Borrow()
    marks: list[bool] = []

    def mark_publication_possible() -> None:
        marks.append(True)
        if effect == "raise":
            raise RuntimeError("fixture publication marker failed")
        if effect == "legacy-codec":
            raise ipc.NativeJobDispatchStatusLegacyCodec("not a wire result")
        borrow.revoked.set()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        # A failed marker or its revoked guard prevents even a permit header.
        assert _receive(peer) == (ipc._CANCEL, b"")
        assert marks == [True]
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    request = replace(
        _job_dispatch_status_request(borrow, "settle"),
        mark_publication_possible=mark_publication_possible,
    )
    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        invoke(request)
    assert marks == [True]


def test_job_dispatch_status_settlement_requires_publication_permit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, b'{"row":"e30="}')
        assert peer.recv(1) == b""

    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(ipc._ProtocolError, match="settlement proof"),
    ):
        invoke(_job_dispatch_status_request(_Borrow(), "settle"))


@pytest.mark.parametrize(("phase", "tag", "payload"), [
    ("start", ipc._CHECK, b""),
    ("start", ipc._PLAN, b'{"row":null}'),
    ("start", ipc._INAPPLICABLE, b""),
    ("body", ipc._BODY_READY, b""),
    ("live", ipc._PUBLISH_CHECK, b""),
    ("live", ipc._FAILURE, b"legacy-read-required"),
    ("live", ipc._FAILURE, b"requires-legacy-read"),
])
def test_job_dispatch_status_rejects_wrong_frames_without_legacy_fallback(
    monkeypatch: pytest.MonkeyPatch, phase: str, tag: int, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if phase != "start":
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        if phase == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, tag, payload)
        assert _receive(peer) == (ipc._CANCEL, b"")
        if tag != ipc._PUBLISH_CHECK:
            _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(ipc._ProtocolError),
    ):
        invoke(_job_dispatch_status_request(_Borrow()))


@pytest.mark.parametrize("phase", ["body", "live", "permit", "codec"])
def test_job_dispatch_status_rechecks_scope_before_every_reply_frame(
    monkeypatch: pytest.MonkeyPatch, phase: str,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if phase == "body":
            borrow.revoked.set()
        _send(peer, ipc._BODY_READY)
        if phase != "body":
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
            if phase == "live":
                borrow.revoked.set()
            _send(peer, ipc._CHECK)
            if phase not in ("body", "live"):
                assert _receive(peer) == (ipc._LIVE, b"")
                borrow.revoked.set()
                if phase == "codec":
                    _send(peer, ipc._FAILURE, b"requires-legacy-codec")
                else:
                    _send(peer, ipc._PUBLISH_CHECK)
        if phase != "codec":
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"cancelled")
        else:
            # The failure may arrive after the next guard check already failed.
            # In that case the exchange sends CANCEL while draining its proof.
            prefix = peer.recv(1)
            if prefix:
                header = prefix + _read_exact(peer, _HEADER.size - 1)
                assert _HEADER.unpack(header) == (ipc._CANCEL, 0)
        assert peer.recv(1) == b""

    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(PermissionError),
    ):
        invoke(_job_dispatch_status_request(borrow, "settle"))


@pytest.mark.parametrize(("operation", "reply_field"), [
    ("read", "row"), ("read", "final"), ("settle", "row"),
])
def test_job_dispatch_status_rechecks_scope_after_decoding_reply(
    monkeypatch: pytest.MonkeyPatch, operation: ipc.JobDispatchStatusOperation,
    reply_field: str,
) -> None:
    borrow = _Borrow()
    decode = ipc._decode_job_dispatch_status

    def decode_and_revoke(
        payload: bytes, operation: ipc.JobDispatchStatusOperation, *,
        publication_possible: bool,
    ) -> bytes | None | ipc.NativeJobDispatchStatusFinal:
        result = decode(payload, operation, publication_possible=publication_possible)
        borrow.revoked.set()
        return result

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if operation == "settle":
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        _send(peer, ipc._PLAN, ipc.canonical_json({reply_field: "e30="}))
        assert peer.recv(1) == b""

    monkeypatch.setattr(ipc, "_decode_job_dispatch_status", decode_and_revoke)
    error_type = HostPublicationUnconfirmed if operation == "settle" else PermissionError
    with (
        _served_job_dispatch_status(monkeypatch, serve) as invoke,
        pytest.raises(error_type),
    ):
        invoke(_job_dispatch_status_request(borrow, operation))


@pytest.mark.parametrize("change", [
    {"key": ""}, {"key": "bad/key"}, {"key": "a" * 257}, {"key": True},
    {"status": "other"}, {"status": True}, {"observed": "Zh=="},
    {"observed": "e30"}, {"result": "e30=\n"}, {"result": "-_=="},
    {"observed": base64.b64encode(b"x" * (256 * 1024 + 1)).decode("ascii")},
    {"result": base64.b64encode(b"x" * (64 * 1024 + 1)).decode("ascii")},
    {"extra": False},
])
def test_job_dispatch_status_rejects_invalid_input_before_connection(
    monkeypatch: pytest.MonkeyPatch, change: dict[str, Any],
) -> None:
    request = _job_dispatch_status_request(_Borrow(), "settle")
    request = replace(request, input=dict(request.input) | change)
    monkeypatch.setattr(
        ipc, "_connect_launcher",
        lambda *_: pytest.fail("invalid status request must not connect"),
    )
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")
    with pytest.raises(ipc._ProtocolError):
        ipc._invoke(launcher, request, operation="job_dispatch_status")


@pytest.mark.parametrize(("operation", "marker"), [
    ("settle", None), ("settle", True), ("read", True), ("read", lambda: None),
])
def test_job_dispatch_status_requires_settlement_marker_and_rejects_read_marker(
    monkeypatch: pytest.MonkeyPatch,
    operation: ipc.JobDispatchStatusOperation, marker: Any,
) -> None:
    request = replace(
        _job_dispatch_status_request(_Borrow(), operation),
        mark_publication_possible=marker,
    )
    monkeypatch.setattr(
        ipc, "_connect_launcher",
        lambda *_: pytest.fail("invalid publication marker must not connect"),
    )
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")
    with pytest.raises(ipc._ProtocolError):
        ipc._invoke(launcher, request, operation="job_dispatch_status")


def test_job_dispatch_status_guard_cannot_manufacture_legacy_fallback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def forged_codec() -> None:
        raise ipc.NativeJobDispatchStatusLegacyCodec("not a wire result")

    request = replace(_job_dispatch_status_request(_Borrow()), assert_current=forged_codec)
    launcher = ipc._Launcher(b"/tmp/unused", os.getppid(), "unused")
    monkeypatch.setattr(
        ipc, "_connect_launcher",
        lambda *_: pytest.fail("failed guard must not connect"),
    )
    with pytest.raises(ipc._ProtocolError, match="live guard failed"):
        ipc._invoke(launcher, request, operation="job_dispatch_status")


def test_job_dispatch_status_preserves_maximum_bounded_opaque_inputs_and_rows() -> None:
    request = _job_dispatch_status_request(_Borrow(), "settle")
    value = dict(request.input) | {
        "observed": base64.b64encode(b"x" * (256 * 1024)).decode("ascii"),
        "result": base64.b64encode(b"x" * (64 * 1024)).decode("ascii"),
    }
    body = ipc._job_dispatch_status_input(replace(request, input=value))
    assert len(body) < 448 * 1024
    reply = ipc.canonical_json({"row": value["observed"]})
    assert len(reply) < 352 * 1024
    assert ipc._decode_job_dispatch_status(
        reply, "settle", publication_possible=True,
    ) == b"x" * (256 * 1024)
    final = ipc._decode_job_dispatch_status(
        ipc.canonical_json({"final": value["observed"]}), "read",
        publication_possible=False,
    )
    assert isinstance(final, ipc.NativeJobDispatchStatusFinal)
    assert final.row == b"x" * (256 * 1024)
    with pytest.raises(ipc._ProtocolError):
        ipc._decode_job_dispatch_status(
            ipc.canonical_json({
                "row": base64.b64encode(b"x" * (256 * 1024 + 1)).decode("ascii"),
            }), "read", publication_possible=False,
        )


def _model_request(borrow: _Borrow) -> ipc.NativeModelSettingsRequest:
    return ipc.NativeModelSettingsRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
    )


@contextmanager
def _served_model_save(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeModelSaveRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        writer = ipc.model_save_from_environment()
        assert writer is not None
        yield writer


def _model_save_request(
    borrow: _Borrow, marker: Callable[[], None],
) -> ipc.NativeModelSaveRequest:
    return ipc.NativeModelSaveRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        request={
            "model_profile_id": "fixture-profile",
            "model_id": "fixture-model",
            "provider_instance_id": "fixture-provider",
            "display_name": "ローカル",
            "expected_revision": 12,
            "provider_registry_revision": 4,
            "max_output_tokens": 16,
        },
        provider={
            "revision": 4,
            "providers": [{"provider_instance_id": "fixture-provider", "enabled": True}],
        },
        mark_publication_possible=marker,
    )


_SAVE_RESULT = {
    "action": "saved",
    "store_revision": 13,
    "profile": {
        "model_profile_id": "fixture-profile",
        "model_id": "fixture-model",
        "display_name": "ローカル",
        "enabled": True,
        "parameters": {"temperature": 0.5, "max_tokens": 16},
        "metadata": {"wide": 1 << 128, "provider_connection_id": "fixture-provider"},
    },
}
_SAVE_RESULT_BYTES = json.dumps(_SAVE_RESULT, ensure_ascii=False).encode("utf-8")


def test_model_save_marker_and_live_guard_run_before_exactly_one_permit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    class SaveBorrow(_Borrow):
        def __init__(self) -> None:
            super().__init__()
            self.marked = False
            self.checked_after_marker = threading.Event()

        def mark_possible(self) -> None:
            assert threading.get_ident() == self.thread_id
            assert not self.marked
            self.marked = True

        def assert_current(self) -> None:
            super().assert_current()
            if self.marked:
                self.checked_after_marker.set()

    borrow = SaveBorrow()
    request = _model_save_request(borrow, borrow.mark_possible)

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": "a" * 32,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "model_save": {"request": request.request, "provider": request.provider},
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        assert not borrow.marked
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        assert borrow.checked_after_marker.is_set()
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, _SAVE_RESULT_BYTES)
        assert peer.recv(1) == b""

    with _served_model_save(monkeypatch, serve) as writer:
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert writer(request) == _SAVE_RESULT


def test_model_save_noop_returns_owner_result_without_publication_permission(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, _SAVE_RESULT_BYTES)
        assert peer.recv(1) == b""

    with _served_model_save(monkeypatch, serve) as writer:
        assert writer(_model_save_request(_Borrow(), _unexpected_marker)) == _SAVE_RESULT


def _unexpected_marker() -> None:
    pytest.fail("this exchange cannot grant publication permission")


@pytest.mark.parametrize("live", [False, True])
def test_model_save_compatibility_fallback_requires_live_admission(
    monkeypatch: pytest.MonkeyPatch, live: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 8, b"legacy-read-required")
        assert peer.recv(1) == b""

    expected = (
        ipc.NativeProviderRegistryRequiresLegacyRead if live else ipc._ProtocolError
    )
    with _served_model_save(monkeypatch, serve) as writer, pytest.raises(expected):
        writer(_model_save_request(_Borrow(), _unexpected_marker))


@pytest.mark.parametrize(
    "tag, payload, expected",
    [
        (10, b"", ipc.NativeProviderPrepareUnavailable),
        (8, b"conflict", ipc.NativeModelSaveFailure),
    ],
)
def test_model_save_maps_pre_permit_failures(
    monkeypatch: pytest.MonkeyPatch, tag: int, payload: bytes,
    expected: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, tag, payload)
        assert peer.recv(1) == b""

    with (
        _served_model_save(monkeypatch, serve) as writer,
        pytest.raises(expected) as failure,
    ):
        writer(_model_save_request(_Borrow(), _unexpected_marker))
    if isinstance(failure.value, ipc.NativeModelSaveFailure):
        assert failure.value.code == "conflict"


@pytest.mark.parametrize("tag, payload", [(11, b""), (12, b""), (7, _SAVE_RESULT_BYTES)])
def test_model_save_rejects_out_of_order_frames_before_live(
    monkeypatch: pytest.MonkeyPatch, tag: int, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, tag, payload)
        assert _receive(peer) == (9, b"")
        if tag != 12:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with _served_model_save(monkeypatch, serve) as writer:
        with pytest.raises(RuntimeError) as failure:
            writer(_model_save_request(_Borrow(), _unexpected_marker))
        assert not isinstance(failure.value, ipc.NativeModelSavePublicationUnconfirmed)


@pytest.mark.parametrize("list_role", [False, True])
def test_legacy_registry_roles_do_not_accept_publication_checks(
    monkeypatch: pytest.MonkeyPatch, list_role: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (9, b"")
        assert peer.recv(1) == b""

    with (
        _served(monkeypatch, serve) as planner,
        pytest.raises(RuntimeError, match="cleanup was unconfirmed"),
    ):
        if list_role:
            reader = ipc.capture_launcher_model_settings_reader()
            assert reader is not None
            reader(_model_request(_Borrow()))
        else:
            planner.plan(_Borrow())


@pytest.mark.parametrize("after_marker", [False, True])
def test_model_save_checks_revocation_before_and_after_marker(
    monkeypatch: pytest.MonkeyPatch, after_marker: bool,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        if not after_marker:
            borrow.revoked.set()
        _send(peer, 11)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    marker = borrow.revoked.set if after_marker else _unexpected_marker
    expected = (
        ipc.NativeModelSavePublicationUnconfirmed if after_marker else PermissionError
    )
    with _served_model_save(monkeypatch, serve) as writer, pytest.raises(expected):
        writer(_model_save_request(borrow, marker))


@pytest.mark.parametrize("terminal", [
    None,
    (11, b""),
    (8, b"legacy-read-required"),
    (8, b"conflict"),
    (10, b""),
    (7, b"{}"),
    (7, _SAVE_RESULT_BYTES.replace(b"0.5", b"1e999")),
    (7, _SAVE_RESULT_BYTES.replace(b'"wide":', b'"wide":1,"wide":')),
])
def test_model_save_only_confirms_a_valid_terminal_result_after_permit(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    marks = []

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        if terminal is None:
            return
        _send(peer, *terminal)
        if terminal[0] != 8:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_model_save(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeModelSavePublicationUnconfirmed),
    ):
        writer(_model_save_request(_Borrow(), lambda: marks.append(True)))
    assert marks == [True]


@pytest.mark.parametrize("revoke", [False, True])
def test_model_save_loses_guard_during_result_delivery(
    monkeypatch: pytest.MonkeyPatch, revoke: bool,
) -> None:
    borrow = _Borrow(lifetime=3 if revoke else 0.5)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        peer.sendall(_HEADER.pack(7, len(_SAVE_RESULT_BYTES)))
        if revoke:
            borrow.revoked.set()
        assert _receive(peer) == (9, b"")
        peer.sendall(_SAVE_RESULT_BYTES)
        assert peer.recv(1) == b""

    with (
        _served_model_save(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeModelSavePublicationUnconfirmed),
    ):
        writer(_model_save_request(borrow, lambda: None))


@contextmanager
def _served_ui_model_state(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeUiModelStateRequest], Mapping[str, Any]]]:
    monkeypatch.setenv(ipc._UI_MODEL_STATE_ENV, "1")
    with _served(monkeypatch, serve):
        transport = ipc.capture_launcher_ui_model_state_transport()
        assert transport is not None
        yield transport


def _ui_model_state_request(
    borrow: _Borrow,
    method: str,
    *,
    marker: Callable[[], None] | None = None,
    strategy_catalog: Mapping[str, Any] | None = None,
) -> ipc.NativeUiModelStateRequest:
    request = None if method == "read" else {
        "profile_id": "defaults",
        "kind": "strategy_reference",
        "value": "strategy.direct",
        "expected_revision": 6,
        "mutation_id": "model-state.fixture-1",
    }
    return ipc.NativeUiModelStateRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        method=method,  # type: ignore[arg-type]
        request=request,
        strategy_catalog=strategy_catalog,
        mark_publication_possible=marker,
    )


_UI_MODEL_STATE_SNAPSHOT = {
    "namespace": "sha256:" + "a" * 64,
    "revision": 6,
    "values": {"preferred_model": "model.fixture"},
}
_UI_MODEL_STATE_RECEIPT = {
    "kind": "strategy_reference",
    "value": "strategy.direct",
    "namespace": "sha256:" + "a" * 64,
    "mutation_id": "model-state.fixture-1",
    "receipt": "sha256:" + "b" * 64,
    "state_ref": "tobkiri.ui.model:sha256:" + "a" * 64,
    "revision": 7,
    "document_revision": 9,
    "idempotent_replay": False,
}


def test_ui_model_state_capture_requires_sealed_launcher_option(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with _listener() as (listener, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        monkeypatch.delenv(ipc._UI_MODEL_STATE_ENV, raising=False)
        assert ipc.capture_launcher_ui_model_state_transport() is None
        monkeypatch.setenv(ipc._UI_MODEL_STATE_ENV, "1")
        transport = ipc.capture_launcher_ui_model_state_transport()
        assert transport is not None
        assert listener.fileno() >= 0
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert ipc.capture_launcher_ui_model_state_transport() is None


def test_ui_model_state_read_uses_exact_frame_and_returns_raw_snapshot(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _ui_model_state_request(borrow, "read")
    reply = json.dumps(_UI_MODEL_STATE_SNAPSHOT, ensure_ascii=False).encode("utf-8")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "ui_model_state",
        }
        assert start["identity"] == {
            "profile_id": "defaults",
            "profile_revision": "sha256:" + "a" * 64,
            "activation_id": "activation",
            "plan_digest": "sha256:" + "b" * 64,
        }
        assert start["ui_model_state"] == {"method": "read"}
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_ui_model_state(monkeypatch, serve) as transport:
        assert transport(request) == _UI_MODEL_STATE_SNAPSHOT


def test_ui_model_state_write_uses_one_live_publication_permit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    marked: list[bool] = []
    catalog = {"strategies": [{"strategy_reference": "strategy.direct"}]}
    request = _ui_model_state_request(
        borrow, "write", marker=lambda: marked.append(True), strategy_catalog=catalog,
    )
    reply = json.dumps(_UI_MODEL_STATE_RECEIPT, ensure_ascii=False).encode("utf-8")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        start = json.loads(payload)
        assert start["ui_model_state"] == {
            "method": "write",
            "request": request.request,
            "strategy_catalog": catalog,
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        assert not marked
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert marked == [True]
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with _served_ui_model_state(monkeypatch, serve) as transport:
        assert transport(request) == _UI_MODEL_STATE_RECEIPT
    assert marked == [True]


@pytest.mark.parametrize("code", ["invalid", "denied", "conflict"])
def test_ui_model_state_preserves_typed_pre_permit_rejections(
    monkeypatch: pytest.MonkeyPatch, code: str,
) -> None:
    borrow = _Borrow()
    request = _ui_model_state_request(
        borrow, "write", marker=_unexpected_marker,
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code.encode("ascii"))
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeUiModelStateFailure) as failure,
    ):
        transport(request)
    assert failure.value.code == code


@pytest.mark.parametrize("code", ["invalid", "conflict"])
@pytest.mark.parametrize("published", [False, True])
def test_ui_model_state_plain_rejection_requires_live_prepublication_phase(
    monkeypatch: pytest.MonkeyPatch, code: str, published: bool,
) -> None:
    """Application rejections cannot prove no effects outside their live phase."""
    request = _ui_model_state_request(_Borrow(), "write", marker=lambda: None)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if published:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        _send(peer, ipc._FAILURE, code.encode("ascii"))
        assert peer.recv(1) == b""

    error_type = (
        ipc.NativeUiModelStatePublicationUnconfirmed if published else ipc._ProtocolError
    )
    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(error_type),
    ):
        transport(request)


@pytest.mark.parametrize("method", ["read", "write"])
def test_ui_model_state_corrupt_reply_is_typed_after_live_admission(
    monkeypatch: pytest.MonkeyPatch, method: str,
) -> None:
    request = _ui_model_state_request(
        _Borrow(), method, marker=_unexpected_marker if method == "write" else None,
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"settings-corrupt")
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeUiModelStateFailure) as failure,
    ):
        transport(request)
    assert failure.value.code == "settings-corrupt"


@pytest.mark.parametrize(("method", "live"), [
    ("read", False), ("write", False),
])
def test_ui_model_state_corrupt_reply_rejects_before_live_phase(
    monkeypatch: pytest.MonkeyPatch, method: str, live: bool,
) -> None:
    request = _ui_model_state_request(
        _Borrow(), method, marker=_unexpected_marker if method == "write" else None,
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if live:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"settings-corrupt")
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc._ProtocolError),
    ):
        transport(request)


@pytest.mark.parametrize("live", [False, True])
def test_ui_model_state_corrupt_reply_rejects_provider_role(
    monkeypatch: pytest.MonkeyPatch, live: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if live:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"settings-corrupt")
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served(monkeypatch, serve) as planner,
        pytest.raises(ipc._ProtocolError),
    ):
        planner.plan(_Borrow())


def test_ui_model_state_maps_legacy_read_required_after_live_admission(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _ui_model_state_request(borrow, "read")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"legacy-read-required")
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead),
    ):
        transport(request)


@pytest.mark.parametrize("code", ["recovered-conflict", "recovered-invalid"])
def test_ui_model_state_accepts_recovery_rejection_after_write_permit(
    monkeypatch: pytest.MonkeyPatch, code: str,
) -> None:
    marked: list[bool] = []
    request = _ui_model_state_request(_Borrow(), "write", marker=lambda: marked.append(True))

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert marked == [True]
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code.encode("ascii"))
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeUiModelStateFailure) as failure,
    ):
        transport(request)
    assert failure.value.code == code


def test_ui_model_state_rejects_recovery_outcome_before_write_permit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _ui_model_state_request(_Borrow(), "write", marker=_unexpected_marker)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"recovered-conflict")
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc._ProtocolError),
    ):
        transport(request)


def test_ui_model_state_marker_cannot_confirm_recovery_rejection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def marker() -> None:
        raise ipc.NativeUiModelStateFailure("recovered-conflict")

    request = _ui_model_state_request(_Borrow(), "write", marker=marker)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeUiModelStatePublicationUnconfirmed),
    ):
        transport(request)


@pytest.mark.parametrize("terminal", [None, b"settings-corrupt"])
def test_ui_model_state_write_does_not_retry_after_permit_uncertainty(
    monkeypatch: pytest.MonkeyPatch, terminal: bytes | None,
) -> None:
    borrow = _Borrow()
    marked: list[bool] = []
    request = _ui_model_state_request(
        borrow, "write", marker=lambda: marked.append(True),
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert marked == [True]
        if terminal is not None:
            _send(peer, ipc._FAILURE, terminal)
            assert peer.recv(1) == b""
        # Closing without a terminal receipt simulates a lost publication reply.

    with (
        _served_ui_model_state(monkeypatch, serve) as transport,
        pytest.raises(ipc.NativeUiModelStatePublicationUnconfirmed),
    ):
        transport(request)
    assert marked == [True]


_TURN_REFERENCE = {
    "conversation_id": "conversation-1",
    "conversation_revision": 5,
    "user_message_id": "message:" + "c" * 64,
    "assistant_message_id": "message:" + "d" * 64,
    "outcome_digest": "sha256:" + "e" * 64,
}
_TURN_DIGEST = "sha256:" + "b" * 64
_SOURCE_DIGEST = "sha256:" + "c" * 64
_STARTED_TURN = {
    "id": "turn-1", "profile_id": "defaults", "request_id": "saved-turn." + "d" * 64,
    "conversation_id": "conversation-1", "conversation_revision": 3,
    "status": "queued", "revision": 1, "input_digest": _TURN_DIGEST,
    "guidance": [], "events": [{"name": "turn.queued", "wide": 1 << 128}],
}
_SETTLED_TURN = {
    "id": "turn-1", "profile_id": "defaults", "request_id": "saved-turn.fixture",
    "conversation_id": "conversation-1", "conversation_revision": 3,
    "status": "completed", "revision": 8, "input_digest": _TURN_DIGEST,
    "result_reference": _TURN_REFERENCE, "created_at": 100, "updated_at": 200,
    "guidance": [], "events": [{"name": "turn.completed", "wide": 1 << 128}],
}


def _turn_start_request(
    borrow: _Borrow,
    marker: Callable[[], None],
    action: ipc.SavedTurnStartAction = "claim",
) -> ipc.NativeSavedTurnStartRequest:
    return ipc.NativeSavedTurnStartRequest(
        context=borrow.context, runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic, assert_current=borrow.assert_current,
        action=action, turn_id="turn-1", conversation_id="conversation-1",
        conversation_revision=3, input_digest=_TURN_DIGEST, source_digest=_SOURCE_DIGEST,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_turn_start(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
    *, caller: ipc.SavedTurnStartCaller = "saved-turn",
) -> Iterator[Callable[[ipc.NativeSavedTurnStartRequest], Mapping[str, Any]]]:
    markers = {
        "saved-turn": (ipc._SAVED_TURN_START_ENV, ipc.capture_launcher_saved_turn_start_writer),
        "side-chat": (ipc._SIDE_CHAT_START_ENV, ipc.capture_launcher_side_chat_turn_start_writer),
        "calendar": (ipc._CALENDAR_START_ENV, ipc.capture_launcher_calendar_turn_start_writer),
        "calendar-manual": (
            ipc._CALENDAR_MANUAL_START_ENV, ipc.capture_launcher_manual_calendar_turn_start_writer,
        ),
        "calendar-status": (
            ipc._CALENDAR_STATUS_START_ENV, ipc.capture_launcher_calendar_status_turn_start_writer,
        ),
    }
    marker, capture = markers[caller]
    with _served(monkeypatch, serve):
        monkeypatch.setenv(marker, "1")
        writer = capture()
        assert writer is not None
        yield writer


def test_turn_start_capture_requires_managed_endpoint_and_exact_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._SAVED_TURN_START_ENV, raising=False)
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    assert ipc.capture_launcher_saved_turn_start_writer() is None
    monkeypatch.setenv(ipc._SAVED_TURN_START_ENV, "1")
    assert ipc.capture_launcher_saved_turn_start_writer() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/missing")
    with pytest.raises(ipc._ProtocolError, match="launch binding is invalid"):
        ipc.capture_launcher_saved_turn_start_writer()
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        assert ipc.capture_launcher_saved_turn_start_writer() is not None
        for invalid_value in ("0", "true", " 1"):
            monkeypatch.setenv(ipc._SAVED_TURN_START_ENV, invalid_value)
            assert ipc.capture_launcher_saved_turn_start_writer() is None


def _saved_input_request(
    borrow: _Borrow, marker: Callable[[], None] | None = None,
    *, bind: bool = False,
) -> ipc.NativeSavedInputRequest:
    source = {"request": {
        "turn_id": "turn-1", "conversation_id": "conv-1", "conversation_revision": 42,
        "content": "保存する内容 🧪",
        "tool_selection": {"mode": "manual", "scope": "conversation", "include": []},
    }}
    accepted = {"request": {**source["request"], "task_context": {
        "version": "tobkiri.saved-task-context.v1",
        "source_id": "source-1", "conversation_id": "conv-1",
        "recipient_id": "conversation:conv-1", "input_id": "turn-1",
        "source_revision": 3, "generation": 8,
        "items": [{"id": "first", "kind": "todo", "body": "確認する"}],
    }}} if bind else None
    return ipc.NativeSavedInputRequest(
        context=borrow.context, runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        source=source, accepted=accepted, mark_publication_possible=marker,
    )


@contextmanager
def _served_saved_input(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
    caller: ipc.SavedInputCaller = "saved-turn",
) -> Iterator[Callable[[ipc.NativeSavedInputRequest], Mapping[str, Any]]]:
    marker = {
        "saved-turn": ipc._SAVED_INPUT_ENV,
        "calendar": ipc._CALENDAR_SAVED_INPUT_ENV,
        "calendar-manual": ipc._CALENDAR_MANUAL_SAVED_INPUT_ENV,
        "calendar-status": ipc._CALENDAR_STATUS_SAVED_INPUT_ENV,
    }[caller]
    monkeypatch.setenv(marker, "1")
    with _served(monkeypatch, serve):
        writer = ipc.capture_launcher_saved_input_writer(caller)
        assert writer is not None
        yield writer


def test_saved_input_capture_requires_exact_managed_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_INPUT_ENV, "1")
    assert ipc.capture_launcher_saved_input_writer() is None
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        assert ipc.capture_launcher_saved_input_writer() is not None
        for value in ("0", "true", " 1"):
            monkeypatch.setenv(ipc._SAVED_INPUT_ENV, value)
            assert ipc.capture_launcher_saved_input_writer() is None


def test_calendar_saved_input_capture_requires_its_own_marker_and_caller(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._CALENDAR_SAVED_INPUT_ENV, raising=False)
    monkeypatch.delenv(ipc._CALENDAR_MANUAL_SAVED_INPUT_ENV, raising=False)
    monkeypatch.delenv(ipc._CALENDAR_STATUS_SAVED_INPUT_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_INPUT_ENV, "1")
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        ordinary = ipc.capture_launcher_saved_input_writer()
        assert ordinary is not None
        assert ipc.capture_launcher_saved_input_writer("calendar") is None
        monkeypatch.delenv(ipc._SAVED_INPUT_ENV)
        monkeypatch.setenv(ipc._CALENDAR_SAVED_INPUT_ENV, "1")
        calendar = ipc.capture_launcher_saved_input_writer("calendar")
        assert calendar is not None
        assert ipc.capture_launcher_saved_input_writer() is None
        assert ipc.capture_launcher_saved_input_writer("calendar-manual") is None
        monkeypatch.delenv(ipc._CALENDAR_SAVED_INPUT_ENV)
        monkeypatch.setenv(ipc._CALENDAR_MANUAL_SAVED_INPUT_ENV, "1")
        manual = ipc.capture_launcher_saved_input_writer("calendar-manual")
        assert manual is not None
        assert ipc.capture_launcher_saved_input_writer("calendar") is None
        assert ipc.capture_launcher_saved_input_writer("calendar-status") is None
        monkeypatch.delenv(ipc._CALENDAR_MANUAL_SAVED_INPUT_ENV)
        monkeypatch.setenv(ipc._CALENDAR_STATUS_SAVED_INPUT_ENV, "1")
        status = ipc.capture_launcher_saved_input_writer("calendar-status")
        assert status is not None
        assert ipc.capture_launcher_saved_input_writer("calendar") is None
        assert ipc.capture_launcher_saved_input_writer("calendar-manual") is None
        request = _saved_input_request(_Borrow())
        for writer, caller in ((calendar, "saved-turn"), (ordinary, "calendar"),
                               (calendar, "calendar-manual"), (manual, "calendar"),
                               (calendar, "calendar-status"), (status, "calendar"),
                               (status, "calendar-manual")):
            with pytest.raises(ipc._ProtocolError, match="caller differs"):
                writer(replace(request, caller=caller))


@pytest.mark.parametrize("caller", ["saved-turn", "calendar", "calendar-manual", "calendar-status"])
@pytest.mark.parametrize("mode", ["restore", "bind", "replay"])
def test_saved_input_sends_original_once_in_funded_canonical_body(
    monkeypatch: pytest.MonkeyPatch, mode: str, caller: ipc.SavedInputCaller,
) -> None:
    marked = threading.Event()
    request = replace(
        _saved_input_request(_Borrow(), marked.set, bind=mode != "restore"),
        caller=caller,
    )
    projection = None
    if request.accepted is not None:
        projection = {
            "accepted_digest": ipc.canonical_digest(request.accepted),
            "context": {
                "kind": "tobkiri.saved.input-projection.v1",
                "task_context": request.accepted["request"]["task_context"],
                "resolved_chat_references": None,
                "target_settings": {
                    "tool_selection": request.source["request"]["tool_selection"],
                },
            },
        }
    body = ipc.canonical_json({"source": request.source, "projection": projection})
    # A competing binder can win before this request acquires the SQLite lock.
    result = {"accepted": request.source if mode == "replay" else request.accepted}

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        assert tag == ipc._START
        start = json.loads(start)
        assert start["saved_input"] == {
            "mode": "restore" if mode == "restore" else "bind",
            "input_bytes": len(body),
            **({"caller": caller} if caller != "saved-turn" else {}),
        }
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "saved_input",
        }
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        assert body.count("保存する内容 🧪".encode()) == 1
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if mode == "bind":
            assert not marked.is_set()
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            assert marked.is_set()
        _send(peer, ipc._PLAN, ipc.canonical_json(result))

    with _served_saved_input(monkeypatch, serve, caller) as writer:
        assert writer(request) == result
    assert marked.is_set() is (mode == "bind")


def _fund_saved_input(peer: socket.socket) -> None:
    assert _receive(peer)[0] == ipc._START
    _send(peer, ipc._BODY_READY)
    assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
    _send(peer, ipc._CHECK)
    assert _receive(peer) == (ipc._LIVE, b"")


@pytest.mark.parametrize("reply", [
    b'{"accepted":null,"extra":true}', b'{ "accepted":null}',
    b'{"accepted":null,"accepted":null}', b'{"accepted":{"request":{}}}',
    b'{"accepted":{"request":{"content":"changed","conversation_id":"conv-1",'
    b'"conversation_revision":42,"turn_id":"turn-1"}}}',
])
def test_saved_input_restore_rejects_noncanonical_or_rebound_result(
    monkeypatch: pytest.MonkeyPatch, reply: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PLAN, reply)
        assert peer.recv(1) == b""

    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(ipc._ProtocolError, match="input result is invalid"),
    ):
        writer(_saved_input_request(_Borrow()))


def test_saved_input_restore_rejects_publication_request(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._CANCEL, b"")
        assert peer.recv(1) == b""

    def mark() -> None:
        pytest.fail("Restore cannot mark publication possible")

    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(ipc._ProtocolError),
    ):
        writer(_saved_input_request(_Borrow(), mark))


@pytest.mark.parametrize("live", [False, True])
def test_saved_input_only_recognizes_legacy_codec_failure_after_live(
    monkeypatch: pytest.MonkeyPatch, live: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        if live:
            _fund_saved_input(peer)
        else:
            assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._FAILURE, ipc._LEGACY_READ_FAILURE)

    expected = (
        ipc.NativeProviderRegistryRequiresLegacyRead if live else ipc._ProtocolError
    )
    with _served_saved_input(monkeypatch, serve) as writer, pytest.raises(expected):
        writer(_saved_input_request(_Borrow(), lambda: None, bind=True))


@pytest.mark.parametrize(
    "reply", [None, b"legacy-read-required", b"publication-unconfirmed"],
)
def test_saved_input_bind_preserves_publication_uncertainty(
    monkeypatch: pytest.MonkeyPatch, reply: bytes | None,
) -> None:
    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        if reply is not None:
            _send(peer, ipc._FAILURE, reply)

    marked = threading.Event()
    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        writer(_saved_input_request(_Borrow(), marked.set, bind=True))
    assert marked.is_set()


def test_saved_input_bind_keeps_large_inline_images_within_a_single_body() -> None:
    request = _saved_input_request(_Borrow(), lambda: None, bind=True)
    assert request.accepted is not None
    images = []
    for octet in (b"A", b"B"):
        raw = b"\x89PNG\r\n\x1a\n" + octet * (1024 * 1024 - 8)
        url = "data:image/png;base64," + base64.b64encode(raw).decode("ascii")
        images.append({"type": "image_url", "image_url": {"url": url}})
    content = [{"type": "text", "text": "test"}, *images]
    request.source["request"]["content"] = content
    request.accepted["request"]["content"] = content
    body, _, _ = ipc._saved_input_body(request)
    assert ipc.MAX_CANONICAL_JSON_BYTES // 2 < len(body) < ipc.MAX_CANONICAL_JSON_BYTES
    for image in images:
        assert body.count(image["image_url"]["url"].encode("ascii")) == 1


def test_saved_input_bind_rejects_null_result(monkeypatch: pytest.MonkeyPatch) -> None:
    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PLAN, b'{"accepted":null}')

    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(ipc._ProtocolError, match="input result is invalid"),
    ):
        writer(_saved_input_request(_Borrow(), lambda: None, bind=True))


def test_saved_input_bind_rejects_a_different_projection_after_publication(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    request = _saved_input_request(_Borrow(), lambda: None, bind=True)

    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        _send(peer, ipc._PLAN, ipc.canonical_json({"accepted": request.source}))

    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        writer(request)


def test_saved_input_checks_guard_again_after_marking_publication(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        _fund_saved_input(peer)
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")

    with (
        _served_saved_input(monkeypatch, serve) as writer,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        writer(_saved_input_request(borrow, borrow.revoked.set, bind=True))


def test_side_chat_turn_start_uses_separate_admission_and_exact_caller(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(ipc._SAVED_TURN_START_ENV, "1")
    monkeypatch.delenv(ipc._SIDE_CHAT_START_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: object())
    assert ipc.capture_launcher_saved_turn_start_writer() is not None
    assert ipc.capture_launcher_side_chat_turn_start_writer() is None
    monkeypatch.delenv(ipc._SAVED_TURN_START_ENV)
    monkeypatch.setenv(ipc._SIDE_CHAT_START_ENV, "1")
    assert ipc.capture_launcher_saved_turn_start_writer() is None
    assert ipc.capture_launcher_side_chat_turn_start_writer() is not None
    ordinary = _turn_start_request(_Borrow(), lambda: None)
    linked = replace(ordinary, caller="side-chat")
    assert "caller" not in ipc._turn_start_payload(ordinary)
    assert ipc._turn_start_payload(linked) == {
        **ipc._turn_start_payload(ordinary), "caller": "side-chat",
    }
    with pytest.raises(ipc._ProtocolError):
        ipc._turn_start_payload(replace(ordinary, caller="forged"))  # type: ignore[arg-type]


def test_calendar_turn_start_capture_rejects_other_callers_before_transport(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._CALENDAR_START_ENV, raising=False)
    monkeypatch.delenv(ipc._CALENDAR_MANUAL_START_ENV, raising=False)
    monkeypatch.delenv(ipc._CALENDAR_STATUS_START_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_TURN_START_ENV, "1")
    monkeypatch.setenv(ipc._SIDE_CHAT_START_ENV, "1")
    monkeypatch.setattr(ipc, "_capture_launcher", object)
    assert ipc.capture_launcher_calendar_turn_start_writer() is None
    monkeypatch.setenv(ipc._CALENDAR_START_ENV, "1")
    calendar = ipc.capture_launcher_calendar_turn_start_writer()
    assert ipc.capture_launcher_manual_calendar_turn_start_writer() is None
    monkeypatch.delenv(ipc._CALENDAR_START_ENV)
    monkeypatch.setenv(ipc._CALENDAR_MANUAL_START_ENV, "1")
    manual = ipc.capture_launcher_manual_calendar_turn_start_writer()
    assert ipc.capture_launcher_calendar_turn_start_writer() is None
    assert ipc.capture_launcher_calendar_status_turn_start_writer() is None
    monkeypatch.delenv(ipc._CALENDAR_MANUAL_START_ENV)
    monkeypatch.setenv(ipc._CALENDAR_STATUS_START_ENV, "1")
    status = ipc.capture_launcher_calendar_status_turn_start_writer()
    assert ipc.capture_launcher_calendar_turn_start_writer() is None
    assert ipc.capture_launcher_manual_calendar_turn_start_writer() is None
    ordinary = ipc.capture_launcher_saved_turn_start_writer()
    side_chat = ipc.capture_launcher_side_chat_turn_start_writer()
    assert all(writer is not None for writer in (calendar, manual, ordinary, side_chat, status))
    request = _turn_start_request(_Borrow(), _unexpected_marker)
    scheduled = replace(request, caller="calendar")
    linked = replace(request, caller="side-chat")
    triggered = replace(request, caller="calendar-manual")
    recovered = replace(request, caller="calendar-status")
    key = "schedule:lease-id"
    for calendar_request in (scheduled, triggered, recovered):
        assert ipc._turn_start_payload(replace(calendar_request, calendar_source_key=key)) == {
            **ipc._turn_start_payload(calendar_request), "calendar_source_key": key,
        }
    for invalid in ("", "a ", "a\u00e9", "a" * 257, "-lease"):
        with pytest.raises(ipc._ProtocolError, match="inputs are invalid"):
            ipc._turn_start_payload(replace(scheduled, calendar_source_key=invalid))
    for other in (request, linked):
        with pytest.raises(ipc._ProtocolError, match="inputs are invalid"):
            ipc._turn_start_payload(replace(other, calendar_source_key=key))
    for writer, borrow in ((calendar, request), (calendar, linked),
                           (ordinary, scheduled), (side_chat, scheduled),
                           (calendar, triggered), (manual, scheduled),
                           (calendar, recovered), (status, scheduled), (status, triggered)):
        assert writer is not None
        with pytest.raises(ipc._ProtocolError, match="caller differs from capture"):
            writer(borrow)


@pytest.mark.parametrize("action", ["begin", "claim"])
@pytest.mark.parametrize("published", [False, True])
@pytest.mark.parametrize("caller", ["saved-turn", "calendar", "calendar-manual", "calendar-status"])
def test_turn_start_sends_exact_binding_and_preserves_raw_owner_row(
    monkeypatch: pytest.MonkeyPatch, action: ipc.SavedTurnStartAction, published: bool,
    caller: ipc.SavedTurnStartCaller,
) -> None:
    borrow = _Borrow()
    marks: list[bool] = []
    guarded_after_marker = threading.Event()
    source_key = "schedule:lease-id" if caller != "saved-turn" else None

    def guard() -> None:
        borrow.assert_current()
        if marks:
            guarded_after_marker.set()

    request = replace(
        _turn_start_request(borrow, lambda: marks.append(True), action),
        assert_current=guard,
        caller=caller,
        calendar_source_key=source_key,
    )
    status = "queued" if action == "begin" and published else "running"
    row = dict(_STARTED_TURN, status=status, details="会話")
    encoded = json.dumps(row, ensure_ascii=False).encode()
    row["details"] += "x" * (1024 * 1024 - len(encoded))
    encoded = json.dumps(row, ensure_ascii=False).encode()
    assert len(encoded) == 1024 * 1024
    claimed = action == "claim" and published
    response = b'{"claimed":' + json.dumps(claimed).encode() + b',"turn":' + encoded + b'}'

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "turn_start": {
                **({"caller": caller} if caller != "saved-turn" else {}),
                **({"calendar_source_key": source_key} if source_key is not None else {}),
                "action": action, "turn_id": "turn-1", "conversation_id": "conversation-1",
                "conversation_revision": 3, "input_digest": _TURN_DIGEST,
                "source_digest": _SOURCE_DIGEST,
            },
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        assert not marks
        if published:
            _send(peer, 11)
            assert _receive(peer) == (12, b"")
            assert marks == [True] and guarded_after_marker.is_set()
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, response)
        assert peer.recv(1) == b""

    with _served_turn_start(monkeypatch, serve, caller=caller) as writer:
        marker = {
            "saved-turn": ipc._SAVED_TURN_START_ENV,
            "calendar": ipc._CALENDAR_START_ENV,
            "calendar-manual": ipc._CALENDAR_MANUAL_START_ENV,
            "calendar-status": ipc._CALENDAR_STATUS_START_ENV,
        }[caller]
        monkeypatch.delenv(marker)
        assert writer(request) == {"claimed": claimed, "turn": row}
    assert marks == ([True] if published else [])


@pytest.mark.parametrize("change", [
    {"action": "reconcile"}, {"turn_id": "é"}, {"turn_id": "a" * 257},
    {"conversation_id": "a/b"}, {"conversation_revision": 0},
    {"conversation_revision": True}, {"conversation_revision": 1 << 53},
    {"input_digest": "sha256:" + "A" * 64}, {"source_digest": "absent"},
])
def test_turn_start_rejects_out_of_contract_fields_before_start(
    change: dict[str, Any],
) -> None:
    request = replace(_turn_start_request(_Borrow(), _unexpected_marker), **change)
    with pytest.raises(ipc._ProtocolError, match="saved Turn start inputs are invalid"):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize("live, code, exception", [
    (False, b"legacy-read-required", ipc._ProtocolError),
    (True, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
    (True, b"conflict", ipc.NativeSavedTurnStartFailure),
    (True, b"invalid", ipc.NativeSavedTurnStartFailure),
    (True, b"not-found", ipc.NativeSavedTurnStartFailure),
    (True, b"unavailable", ipc.NativeSavedTurnStartFailure),
])
def test_turn_start_distinguishes_fallback_from_typed_failure(
    monkeypatch: pytest.MonkeyPatch, live: bool, code: bytes,
    exception: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 8, code)
        assert peer.recv(1) == b""

    with _served_turn_start(monkeypatch, serve) as writer, pytest.raises(exception) as exc:
        writer(_turn_start_request(_Borrow(), _unexpected_marker))
    if isinstance(exc.value, ipc.NativeSavedTurnStartFailure):
        assert exc.value.code == code.decode("ascii")


@pytest.mark.parametrize("action, permitted, claimed, exception", [
    ("claim", False, True, ipc._ProtocolError),
    ("begin", True, True, HostPublicationUnconfirmed),
    ("claim", True, False, HostPublicationUnconfirmed),
])
def test_turn_start_rejects_claimed_results_that_mismatch_the_action_or_permit(
    monkeypatch: pytest.MonkeyPatch, action: ipc.SavedTurnStartAction, permitted: bool,
    claimed: bool, exception: type[RuntimeError],
) -> None:
    marks: list[bool] = []
    row = dict(_STARTED_TURN, status="running" if action == "claim" else "queued")
    payload = json.dumps({"claimed": claimed, "turn": row}).encode()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        if permitted:
            _send(peer, 11)
            assert _receive(peer) == (12, b"")
        _send(peer, 7, payload)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with _served_turn_start(monkeypatch, serve) as writer, pytest.raises(exception):
        writer(_turn_start_request(_Borrow(), lambda: marks.append(True), action))
    assert marks == ([True] if permitted else [])


@pytest.mark.parametrize("code", [b"legacy-read-required", b"unavailable", None])
def test_turn_start_never_retries_after_permission_when_the_reply_is_unconfirmed(
    monkeypatch: pytest.MonkeyPatch, code: bytes | None,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        if code is not None:
            _send(peer, 8, code)
            assert peer.recv(1) == b""

    with (
        _served_turn_start(monkeypatch, serve) as writer,
        pytest.raises(HostPublicationUnconfirmed),
    ):
        writer(_turn_start_request(_Borrow(), marked.set))
    assert marked.is_set()


def test_turn_start_rejects_an_over_limit_reply_before_reading_its_body(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        peer.sendall(_HEADER.pack(7, 1024 * 1024 + 129))
        assert _receive(peer) == (9, b"")

    with (
        _served_turn_start(monkeypatch, serve) as writer,
        pytest.raises(ipc._ProtocolError, match="cleanup was unconfirmed"),
    ):
        writer(_turn_start_request(_Borrow(), _unexpected_marker))


@pytest.mark.parametrize("change", [
    {"id": "other"}, {"profile_id": "other"}, {"conversation_id": "other"},
    {"conversation_revision": 3.0}, {"input_digest": _SOURCE_DIGEST},
])
def test_turn_start_checks_owner_row_binding_without_normalizing(
    change: dict[str, Any],
) -> None:
    request = _turn_start_request(_Borrow(), _unexpected_marker, "begin")
    row = dict(_STARTED_TURN, **change)
    payload = json.dumps({"claimed": False, "turn": row}).encode()
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_turn_start(payload, request, publication_possible=False)


def _turn_cancellation_request(
    borrow: _Borrow,
    marker: Callable[[], None],
    action: ipc.SavedTurnCancellationAction = "request",
) -> ipc.NativeSavedTurnCancellationRequest:
    return ipc.NativeSavedTurnCancellationRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        turn_id="turn-1",
        action=action,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_turn_cancellation(
    monkeypatch: pytest.MonkeyPatch,
    serve: Callable[[socket.socket], None],
) -> Iterator[
    Callable[[ipc.NativeSavedTurnCancellationRequest], Mapping[str, Any]]
]:
    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._TURN_CANCELLATION_ENV, "1")
        writer = ipc.capture_launcher_saved_turn_cancellation_writer()
        assert writer is not None
        yield writer


def _guidance_stop_request(
    borrow: _Borrow,
    marker: Callable[[], None],
    expected_active_turn_id: str | None = "child-turn",
) -> ipc.NativeGuidanceStopRequest:
    return ipc.NativeGuidanceStopRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        turn_id="turn-1",
        expected_active_turn_id=expected_active_turn_id,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_guidance_stop(
    monkeypatch: pytest.MonkeyPatch,
    serve: Callable[[socket.socket], None],
) -> Iterator[
    Callable[[ipc.NativeGuidanceStopRequest], Mapping[str, Any] | None]
]:
    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._GUIDANCE_STOP_ENV, "1")
        writer = ipc.capture_launcher_guidance_stop_writer()
        assert writer is not None
        yield writer


def _cancellation_owner_row(
    *, status: str = "running", request_event: bool = True,
) -> dict[str, Any]:
    events = [
        {"sequence": 0, "name": "turn.queued", "at": 100, "details": {}},
        {
            "sequence": 1,
            "name": "turn.running",
            "at": 150,
            "details": {"phase": "saved_execution_claimed"},
        },
    ]
    revision = 2
    updated_at = 150
    if status == "waiting":
        events.append(
            {"sequence": len(events), "name": "turn.waiting", "at": 175, "details": {}}
        )
        revision += 1
        updated_at = 175
    if request_event:
        events.append({
            "sequence": len(events),
            "name": "turn.cancellation_requested",
            "at": 200,
            "details": {"phase": "nested_cancellation_requested"},
        })
        revision += 1
        updated_at = 200
    if status == "cancelled":
        events.append({
            "sequence": len(events),
            "name": "turn.cancelled",
            "at": 225,
            "details": {"phase": "nested_cancellation_confirmed"},
        })
        revision += 1
        updated_at = 225
    return {
        "id": "turn-1",
        "request_id": "saved-turn." + "d" * 64,
        "profile_id": "defaults",
        "conversation_id": "conversation-1",
        "conversation_revision": 3,
        "input_digest": _TURN_DIGEST,
        "status": status,
        "revision": revision,
        "created_at": 100,
        "updated_at": updated_at,
        "guidance": [],
        "handoff": None,
        "result_reference": None,
        "error": None,
        "events": events,
        "legacy_opaque": {"wide_integer": 1 << 128, "wide_float": 1.25e+200},
    }


def test_turn_cancellation_capture_requires_exact_opt_in_and_managed_endpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._TURN_CANCELLATION_ENV, raising=False)
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    assert ipc.capture_launcher_saved_turn_cancellation_writer() is None
    monkeypatch.setenv(ipc._TURN_CANCELLATION_ENV, "1")
    assert ipc.capture_launcher_saved_turn_cancellation_writer() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/missing")
    with pytest.raises(ipc._ProtocolError, match="launch binding is invalid"):
        ipc.capture_launcher_saved_turn_cancellation_writer()
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        assert ipc.capture_launcher_saved_turn_cancellation_writer() is not None
        for invalid_value in ("0", "true", " 1"):
            monkeypatch.setenv(ipc._TURN_CANCELLATION_ENV, invalid_value)
            assert ipc.capture_launcher_saved_turn_cancellation_writer() is None


@pytest.mark.parametrize(
    "change",
    [
        {"action": "cancel"},
        {"turn_id": "é"},
        {"turn_id": "a" * 257},
        {"mark_publication_possible": None},
    ],
)
def test_turn_cancellation_rejects_invalid_inputs_before_start(
    change: dict[str, Any],
) -> None:
    request = replace(
        _turn_cancellation_request(_Borrow(), _unexpected_marker), **change
    )
    with pytest.raises(
        ipc._ProtocolError, match="saved Turn cancellation inputs are invalid"
    ):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize(
    ("action", "published", "status", "request_event"),
    [
        ("request", True, "running", True),
        ("request", False, "waiting", True),
        ("confirm", True, "cancelled", True),
        # The legacy confirm operation treats cancelled as a replay even if
        # the original row has no cancellation-request event.
        ("confirm", False, "cancelled", False),
    ],
)
def test_turn_cancellation_uses_live_permit_and_preserves_raw_owner_row(
    monkeypatch: pytest.MonkeyPatch,
    action: ipc.SavedTurnCancellationAction,
    published: bool,
    status: str,
    request_event: bool,
) -> None:
    borrow = _Borrow()
    marks: list[bool] = []
    guard_after_marker = threading.Event()

    def guard() -> None:
        borrow.assert_current()
        if marks:
            guard_after_marker.set()

    request = replace(
        _turn_cancellation_request(borrow, lambda: marks.append(True), action),
        assert_current=guard,
    )
    row = _cancellation_owner_row(status=status, request_event=request_event)
    response = json.dumps(row, ensure_ascii=False).encode()

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "turn_cancellation": {"turn_id": "turn-1", "action": action},
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if published:
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            assert marks == [True] and guard_after_marker.is_set()
        _send(peer, ipc._PLAN, response)
        assert peer.recv(1) == b""

    with _served_turn_cancellation(monkeypatch, serve) as writer:
        assert writer(request) == row
    assert marks == ([True] if published else [])


@pytest.mark.parametrize(
    ("live", "code", "exception"),
    [
        (False, b"legacy-read-required", ipc._ProtocolError),
        (True, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        (True, b"conflict", ipc.NativeSavedTurnCancellationFailure),
        (True, b"invalid", ipc.NativeSavedTurnCancellationFailure),
        (True, b"not-found", ipc.NativeSavedTurnCancellationFailure),
        (True, b"limit-exceeded", ipc.NativeSavedTurnCancellationFailure),
        (True, b"cancelled", ipc.NativeSavedTurnCancellationFailure),
        (True, b"internal", ipc.NativeSavedTurnCancellationFailure),
        (True, b"unavailable", ipc.NativeSavedTurnCancellationFailure),
    ],
)
def test_turn_cancellation_only_allows_legacy_fallback_after_live_before_permit(
    monkeypatch: pytest.MonkeyPatch,
    live: bool,
    code: bytes,
    exception: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if live:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)
        assert peer.recv(1) == b""

    with (
        _served_turn_cancellation(monkeypatch, serve) as writer,
        pytest.raises(exception) as failure,
    ):
        writer(_turn_cancellation_request(_Borrow(), _unexpected_marker))
    if isinstance(failure.value, ipc.NativeSavedTurnCancellationFailure):
        assert failure.value.code == code.decode("ascii")


@pytest.mark.parametrize(
    "code", [b"legacy-read-required", b"publication-unconfirmed", None]
)
def test_turn_cancellation_never_falls_back_or_confirms_after_permit_without_row(
    monkeypatch: pytest.MonkeyPatch,
    code: bytes | None,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        if code is not None:
            _send(peer, ipc._FAILURE, code)

    with (
        _served_turn_cancellation(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeSavedTurnCancellationPublicationUnconfirmed),
    ):
        writer(_turn_cancellation_request(_Borrow(), marked.set))
    assert marked.is_set()


def test_turn_cancellation_malformed_owner_reply_after_permit_is_unconfirmed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        malformed = _cancellation_owner_row()
        malformed["id"] = "other"
        _send(peer, ipc._PLAN, json.dumps(malformed).encode())
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_turn_cancellation(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeSavedTurnCancellationPublicationUnconfirmed),
    ):
        writer(_turn_cancellation_request(_Borrow(), marked.set))
    assert marked.is_set()


@pytest.mark.parametrize(
    ("action", "change"),
    [
        ("request", {"id": "other"}),
        ("request", {"profile_id": "other"}),
        ("request", {"status": "completed"}),
        ("request", {"events": []}),
        ("confirm", {"status": "running"}),
    ],
)
def test_turn_cancellation_rejects_results_that_do_not_prove_the_requested_row(
    action: ipc.SavedTurnCancellationAction,
    change: dict[str, Any],
) -> None:
    request = _turn_cancellation_request(_Borrow(), _unexpected_marker, action)
    row = {**_cancellation_owner_row(), **change}
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_turn_cancellation(json.dumps(row).encode(), request)


def test_guidance_stop_capture_requires_exact_opt_in_and_managed_endpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._GUIDANCE_STOP_ENV, raising=False)
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    assert ipc.capture_launcher_guidance_stop_writer() is None
    monkeypatch.setenv(ipc._GUIDANCE_STOP_ENV, "1")
    assert ipc.capture_launcher_guidance_stop_writer() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/missing")
    with pytest.raises(ipc._ProtocolError, match="launch binding is invalid"):
        ipc.capture_launcher_guidance_stop_writer()
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        monkeypatch.setattr(ipc.os, "getppid", os.getpid)
        assert ipc.capture_launcher_guidance_stop_writer() is not None
        for invalid_value in ("0", "true", " 1"):
            monkeypatch.setenv(ipc._GUIDANCE_STOP_ENV, invalid_value)
            assert ipc.capture_launcher_guidance_stop_writer() is None


@pytest.mark.parametrize("change", [
    {"turn_id": "é"},
    {"turn_id": "a" * 257},
    {"expected_active_turn_id": "child/turn"},
    {"expected_active_turn_id": True},
    {"mark_publication_possible": None},
])
def test_guidance_stop_rejects_invalid_inputs_before_start(
    change: dict[str, Any],
) -> None:
    request = replace(
        _guidance_stop_request(_Borrow(), _unexpected_marker), **change,
    )
    with pytest.raises(ipc._ProtocolError, match="guidance stop inputs are invalid"):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize(
    ("expected_active", "reply", "published"),
    [
        (
            "child-turn",
            {"active_turn_id": "child-turn", "cancelled_guidance": 0},
            False,
        ),
        ("child-turn", {"active_turn_id": "child-turn", "cancelled_guidance": 2}, True),
        (None, {"active_turn_id": None, "cancelled_guidance": 3}, True),
        (None, None, False),
    ],
)
def test_guidance_stop_sends_bound_target_and_accepts_only_permitted_results(
    monkeypatch: pytest.MonkeyPatch,
    expected_active: str | None,
    reply: dict[str, Any] | None,
    published: bool,
) -> None:
    borrow = _Borrow()
    marks: list[bool] = []
    guard_after_marker = threading.Event()

    def guard() -> None:
        borrow.assert_current()
        if marks:
            guard_after_marker.set()

    request = replace(
        _guidance_stop_request(borrow, lambda: marks.append(True), expected_active),
        assert_current=guard,
    )
    response = b"null" if reply is None else json.dumps(reply).encode()

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "guidance_stop": {
                "turn_id": "turn-1",
                "expected_active_turn_id": expected_active,
            },
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        if published:
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            assert marks == [True] and guard_after_marker.is_set()
        _send(peer, ipc._PLAN, response)
        assert peer.recv(1) == b""

    with _served_guidance_stop(monkeypatch, serve) as writer:
        assert writer(request) == reply
    assert marks == ([True] if published else [])


@pytest.mark.parametrize(
    ("expected_active", "reply", "published"),
    [
        ("child-turn", None, False),
        (None, {"active_turn_id": None, "cancelled_guidance": 0}, False),
        (
            "other-child",
            {"active_turn_id": "child-turn", "cancelled_guidance": 0},
            False,
        ),
        ("child-turn", {"active_turn_id": "child-turn"}, False),
        (None, {"active_turn_id": None, "cancelled_guidance": 1}, False),
        (
            "child-turn",
            {"active_turn_id": "child-turn", "cancelled_guidance": 1},
            False,
        ),
        ("child-turn", {"active_turn_id": "child-turn", "cancelled_guidance": 0,
                         "extra": True}, False),
        (
            "child-turn",
            {"active_turn_id": "child-turn", "cancelled_guidance": True},
            False,
        ),
        (
            "child-turn",
            {"active_turn_id": "child-turn", "cancelled_guidance": -1},
            False,
        ),
        (
            "child-turn",
            {"active_turn_id": "child-turn", "cancelled_guidance": 1 << 64},
            False,
        ),
        ("child-turn", {"active_turn_id": None, "cancelled_guidance": 0}, True),
        (None, None, True),
    ],
)
def test_guidance_stop_rejects_results_outside_exact_target_and_permit(
    expected_active: str | None,
    reply: dict[str, Any] | None,
    published: bool,
) -> None:
    request = _guidance_stop_request(_Borrow(), _unexpected_marker, expected_active)
    payload = b"null" if reply is None else json.dumps(reply).encode()
    with pytest.raises(
        ipc._ProtocolError, match="guidance stop owner result is invalid",
    ):
        ipc._decode_guidance_stop(payload, request, publication_possible=published)


def test_guidance_stop_accepts_the_u64_count_boundary() -> None:
    request = _guidance_stop_request(_Borrow(), _unexpected_marker, None)
    result = ipc._decode_guidance_stop(
        json.dumps({
            "active_turn_id": None,
            "cancelled_guidance": ipc._U64_MAX,
        }).encode(),
        request,
        publication_possible=True,
    )
    assert result == {
        "active_turn_id": None,
        "cancelled_guidance": ipc._U64_MAX,
    }


def test_guidance_stop_requires_the_raw_null_plan_bytes() -> None:
    request = _guidance_stop_request(_Borrow(), _unexpected_marker, None)
    with pytest.raises(
        ipc._ProtocolError, match="guidance stop owner result is invalid",
    ):
        ipc._decode_guidance_stop(b" null ", request, publication_possible=False)


@pytest.mark.parametrize(
    ("live", "code", "exception"),
    [
        (False, b"legacy-read-required", ipc._ProtocolError),
        (True, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        (True, b"conflict", ipc.NativeSavedTurnCancellationFailure),
        (True, b"invalid", ipc.NativeSavedTurnCancellationFailure),
        (True, b"not-found", ipc.NativeSavedTurnCancellationFailure),
        (True, b"limit-exceeded", ipc.NativeSavedTurnCancellationFailure),
        (True, b"cancelled", ipc.NativeSavedTurnCancellationFailure),
        (True, b"internal", ipc.NativeSavedTurnCancellationFailure),
        (True, b"unavailable", ipc.NativeSavedTurnCancellationFailure),
    ],
)
def test_guidance_stop_allows_only_explicit_prepermit_legacy_fallback(
    monkeypatch: pytest.MonkeyPatch,
    live: bool,
    code: bytes,
    exception: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if live:
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)
        assert peer.recv(1) == b""

    with (
        _served_guidance_stop(monkeypatch, serve) as writer,
        pytest.raises(exception) as failure,
    ):
        writer(_guidance_stop_request(_Borrow(), _unexpected_marker))
    if isinstance(failure.value, ipc.NativeSavedTurnCancellationFailure):
        assert failure.value.code == code.decode("ascii")


@pytest.mark.parametrize("terminal", [
    (ipc._FAILURE, b"legacy-read-required"),
    (ipc._FAILURE, b"publication-unconfirmed"),
    (ipc._PLAN, b"null"),
    None,
])
def test_guidance_stop_never_falls_back_or_accepts_noop_after_permit(
    monkeypatch: pytest.MonkeyPatch,
    terminal: tuple[int, bytes] | None,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        if terminal is not None:
            _send(peer, *terminal)

    with (
        _served_guidance_stop(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeSavedTurnCancellationPublicationUnconfirmed),
    ):
        writer(_guidance_stop_request(_Borrow(), marked.set, None))
    assert marked.is_set()


def test_guidance_stop_malformed_published_reply_is_unconfirmed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        _send(peer, ipc._PLAN, b'{"active_turn_id":"wrong-child","cancelled_guidance":1}')
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_guidance_stop(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeSavedTurnCancellationPublicationUnconfirmed),
    ):
        writer(_guidance_stop_request(_Borrow(), marked.set, None))
    assert marked.is_set()


def _settlement_request(
    borrow: _Borrow, marker: Callable[[], None],
) -> ipc.NativeSavedTurnSettlementRequest:
    return ipc.NativeSavedTurnSettlementRequest(
        context=borrow.context, runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic, assert_current=borrow.assert_current,
        caller="saved-turn", turn_id="turn-1", input_digest=_TURN_DIGEST,
        expected_revision=None, result_reference=_TURN_REFERENCE,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_turn_settlement(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeSavedTurnSettlementRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        writer = ipc.capture_launcher_saved_turn_settlement_writer()
        assert writer is not None
        yield writer


@pytest.mark.parametrize("replay", [False, True])
@pytest.mark.parametrize("side_chat", [False, True])
def test_turn_settlement_sends_only_the_bound_reference_and_preserves_the_owner_row(
    monkeypatch: pytest.MonkeyPatch, replay: bool, side_chat: bool,
) -> None:
    borrow = _Borrow()
    marked = threading.Event()
    checked = threading.Event()

    def guard() -> None:
        borrow.assert_current()
        if marked.is_set():
            checked.set()

    request = replace(_settlement_request(borrow, marked.set), assert_current=guard)
    if side_chat:
        request = replace(
            request,
            caller="side-chat-reconcile" if replay else "side-chat-turn",
            expected_revision=7 if replay else None,
        )
    elif replay:
        request = replace(request, caller="saved-reconcile", expected_revision=7)
    owner_row = dict(_SETTLED_TURN, details="")
    row_bytes = json.dumps(owner_row).encode()
    owner_row["details"] = "x" * (1024 * 1024 - len(row_bytes))
    row_bytes = json.dumps(owner_row).encode()
    assert len(row_bytes) == 1024 * 1024

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": "a" * 32,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "turn_settlement": {
                "caller": request.caller, "turn_id": "turn-1",
                "input_digest": _TURN_DIGEST, "expected_revision": request.expected_revision,
                "result_reference": json.dumps(_TURN_REFERENCE, separators=(",", ":")),
            },
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        assert not marked.is_set()
        if not replay:
            _send(peer, 11)
            assert _receive(peer) == (12, b"")
            assert marked.is_set() and checked.is_set()
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, row_bytes)
        assert peer.recv(1) == b""

    with _served_turn_settlement(monkeypatch, serve) as writer:
        assert writer(request) == owner_row
    assert marked.is_set() is (not replay)


@pytest.mark.parametrize("change", [
    {"caller": "shell"}, {"caller": "saved-reconcile"},
    {"caller": "side-chat-reconcile"}, {"caller": "side-chat"},
    {"turn_id": "a" * 257}, {"turn_id": "été"}, {"turn_id": "a/b"},
    {"input_digest": "sha256:" + "A" * 64},
    {"expected_revision": True}, {"expected_revision": 0},
    {"expected_revision": 1 << 64},
    {"result_reference": {"non-finite": math.inf}},
    {"result_reference": {"payload": "é" * 1024}},
])
def test_turn_settlement_rejects_invalid_inputs_before_start(change: dict[str, Any]) -> None:
    request = replace(_settlement_request(_Borrow(), _unexpected_marker), **change)
    with pytest.raises(ipc._ProtocolError):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize("live, tag, body, error_type", [
    (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
    (False, 8, b"legacy-read-required", ipc._ProtocolError),
    (True, 8, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
    (True, 8, b"conflict", ipc.NativeSavedTurnSettlementFailure),
    (True, 8, b"unavailable", ipc.NativeSavedTurnSettlementFailure),
])
def test_turn_settlement_distinguishes_only_explicit_fallback_from_failure(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, body: bytes,
    error_type: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, body)
        assert peer.recv(1) == b""

    with _served_turn_settlement(monkeypatch, serve) as writer, pytest.raises(error_type) as exc:
        writer(_settlement_request(_Borrow(), _unexpected_marker))
    if isinstance(exc.value, ipc.NativeSavedTurnSettlementFailure):
        assert exc.value.code == body.decode()


@pytest.mark.parametrize("terminal", [
    None, (8, b"legacy-read-required"), (8, b"conflict"), (11, b""),
    (7, json.dumps(dict(_SETTLED_TURN, id="another-turn")).encode()),
    (7, json.dumps({"turn": _SETTLED_TURN}).encode()),
])
def test_turn_settlement_never_retries_after_possible_publication(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    marks = []

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        if terminal is not None:
            _send(peer, *terminal)
            if terminal[0] != 8:
                assert _receive(peer) == (9, b"")
                if terminal[0] == 11:
                    return  # Closing without acknowledgement leaves cleanup unconfirmed.
                _send(peer, 8, b"cancelled")
            assert peer.recv(1) == b""

    with (
        _served_turn_settlement(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeSavedTurnSettlementPublicationUnconfirmed),
    ):
        writer(_settlement_request(_Borrow(), lambda: marks.append(True)))
    assert marks == [True]


_CONFIRMATION_TERMINAL = {
    key: _SETTLED_TURN[key]
    for key in (
        "id", "profile_id", "conversation_id", "status", "revision",
        "conversation_revision", "input_digest", "result_reference",
    )
} | {"request_id": "saved-turn." + "a" * 64}
_CONFIRMATION_RESULT = {
    "confirmed": True,
    "conversation_id": "conversation-1",
    "conversation_revision": 8,
    "store_revision": 12,
}


def _confirmation_request(
    borrow: _Borrow,
    marker: Callable[[], None],
    caller: ipc.SavedTurnOrigin = "saved-turn",
) -> ipc.NativeConversationConfirmationRequest:
    return ipc.NativeConversationConfirmationRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        caller=caller,
        terminal=_CONFIRMATION_TERMINAL,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_confirmation(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeConversationConfirmationRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        writer = ipc.capture_launcher_conversation_confirmation_writer()
        assert writer is not None
        yield writer


@pytest.mark.parametrize(
    "caller", ["saved-turn", "saved-reconcile", "side-chat-turn", "side-chat-reconcile"],
)
@pytest.mark.parametrize("confirmed, publish", [(True, True), (True, False), (False, False)])
def test_conversation_confirmation_binds_terminal_and_permits_only_publication(
    monkeypatch: pytest.MonkeyPatch,
    caller: ipc.SavedTurnOrigin,
    confirmed: bool,
    publish: bool,
) -> None:
    borrow = _Borrow()
    marked = threading.Event()
    checked = threading.Event()
    expected = dict(_CONFIRMATION_RESULT, confirmed=confirmed)

    def guard() -> None:
        borrow.assert_current()
        if marked.is_set():
            checked.set()

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "conversation_confirmation": {
                "caller": caller,
                "terminal": _CONFIRMATION_TERMINAL,
            },
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        assert not marked.is_set()
        if publish:
            _send(peer, 11)
            assert _receive(peer) == (12, b"")
            assert marked.is_set() and checked.is_set()
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(expected).encode().ljust(16 * 1024, b" "))
        assert peer.recv(1) == b""

    request = replace(_confirmation_request(borrow, marked.set, caller), assert_current=guard)
    with _served_confirmation(monkeypatch, serve) as writer:
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert writer(request) == expected
    assert marked.is_set() is publish


@pytest.mark.parametrize("terminal_change", [
    {"events": []}, {"id": "a/b"}, {"profile_id": "wrong-profile"},
    {"conversation_id": "x" * 257}, {"request_id": "saved-turn.foo"},
    {"status": "running"}, {"revision": True}, {"revision": 2},
    {"conversation_revision": 1 << 64}, {"input_digest": "sha256:" + "A" * 64},
    {"result_reference": {}}, {"result_reference": dict(_TURN_REFERENCE, payload="text")},
    {"result_reference": dict(_TURN_REFERENCE, outcome_digest=math.inf)},
    {"result_reference": dict(_TURN_REFERENCE, conversation_revision=4)},
])
def test_conversation_confirmation_rejects_invalid_terminal_before_start(
    terminal_change: dict[str, Any],
) -> None:
    request = replace(
        _confirmation_request(_Borrow(), _unexpected_marker),
        terminal=_CONFIRMATION_TERMINAL | terminal_change,
    )
    with pytest.raises(ipc._ProtocolError, match="inputs are invalid"):
        ipc._start_payload(request, 1)


def test_conversation_confirmation_restricts_caller_and_entire_start_frame() -> None:
    borrow = _Borrow()
    request = _confirmation_request(borrow, _unexpected_marker)
    with pytest.raises(ipc._ProtocolError, match="inputs are invalid"):
        ipc._start_payload(replace(request, caller="saved-orchestration"), 1)
    context = SimpleNamespace(**vars(borrow.context) | {"activation_id": "雪" * 8192})
    with pytest.raises(ipc._ProtocolError, match="request exceeds its bound"):
        ipc._start_payload(replace(request, context=context), 1)


@pytest.mark.parametrize("live, tag, body, error_type", [
    (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
    (False, 8, b"requires-legacy-read", ipc._ProtocolError),
    (True, 8, b"requires-legacy-read", ipc.NativeProviderRegistryRequiresLegacyRead),
    (True, 8, b"legacy-read-required", ipc._ProtocolError),
    (False, 8, b"unavailable", ipc.NativeConversationConfirmationFailure),
    (True, 8, b"denied", ipc.NativeConversationConfirmationFailure),
    (True, 8, b"publication-unconfirmed", ipc._ProtocolError),
])
def test_conversation_confirmation_classifies_prepermit_failures(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, body: bytes,
    error_type: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, body)
        if body == b"legacy-read-required":
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_confirmation(monkeypatch, serve) as writer,
        pytest.raises(error_type) as failure,
    ):
        writer(_confirmation_request(_Borrow(), _unexpected_marker))
    if isinstance(failure.value, ipc.NativeConversationConfirmationFailure):
        assert failure.value.code == body.decode("ascii")


@pytest.mark.parametrize("terminal", [
    None, (8, b"publication-unconfirmed"), (8, b"requires-legacy-read"),
    (11, b""), (7, json.dumps(dict(_CONFIRMATION_RESULT, confirmed=False)).encode()),
])
def test_conversation_confirmation_requires_proof_after_permit(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    marks: list[bool] = []

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        if terminal is not None:
            _send(peer, *terminal)
            if terminal[0] != 8:
                assert _receive(peer) == (9, b"")
                _send(peer, 8, b"cancelled")
            assert peer.recv(1) == b""

    with (
        _served_confirmation(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeConversationConfirmationPublicationUnconfirmed),
    ):
        writer(_confirmation_request(_Borrow(), lambda: marks.append(True)))
    assert marks == [True]


def test_conversation_confirmation_rechecks_guard_after_marker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_confirmation(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeConversationConfirmationPublicationUnconfirmed),
    ):
        writer(_confirmation_request(borrow, borrow.revoked.set))


@pytest.mark.parametrize("change", [
    {"extra": False}, {"confirmed": 1}, {"conversation_id": "another"},
    {"conversation_revision": 0}, {"conversation_revision": 8.0},
    {"store_revision": -1}, {"store_revision": True}, {"store_revision": 1 << 64},
])
def test_conversation_confirmation_rejects_invalid_owner_result(
    change: dict[str, Any],
) -> None:
    request = _confirmation_request(_Borrow(), _unexpected_marker)
    result = json.dumps(_CONFIRMATION_RESULT | change).encode()
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_confirmation(result, request, publication_possible=False)


_APPEND_MESSAGE = {
    "id": "message:" + "c" * 64,
    "role": "assistant",
    "content": "応答",
    "parent_id": "message:" + "d" * 64,
}
_APPEND_REQUEST = {
    "conversation_id": "fixture-conversation",
    "expected_conversation_revision": 4,
    "message": _APPEND_MESSAGE,
    "saved_input": {"request": {
        "turn_id": "fixture-turn",
        "conversation_id": "fixture-conversation",
        "conversation_revision": 3,
        "content": "入力",
    }},
}
_APPEND_RESULT = {
    "action": "message_appended",
    "message": _APPEND_MESSAGE | {"sequence_number": 3},
    "conversation_revision": 5,
    "store_revision": 25,
}


def _append_request(
    borrow: _Borrow, marker: Callable[[], None],
) -> ipc.NativeConversationAppendRequest:
    return ipc.NativeConversationAppendRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        request=_APPEND_REQUEST,
        mark_publication_possible=marker,
    )


@contextmanager
def _served_append(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeConversationAppendRequest], Mapping[str, Any]]]:
    monkeypatch.setenv(ipc._APPEND_ENV, "1")
    with _served(monkeypatch, serve):
        writer = ipc.capture_launcher_conversation_append_writer()
        assert writer is not None
        yield writer


@pytest.mark.parametrize("start_hint", [None, "", "0", "true"])
def test_conversation_append_requires_exact_version_hint(
    monkeypatch: pytest.MonkeyPatch, start_hint: str | None,
) -> None:
    if start_hint is None:
        monkeypatch.delenv(ipc._APPEND_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._APPEND_ENV, start_hint)
    monkeypatch.setenv(ipc._SOCKET_ENV, "invalid-endpoint")
    assert ipc.capture_launcher_conversation_append_writer() is None


def test_side_chat_append_uses_separate_admission_and_exact_caller(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(ipc._APPEND_ENV, "1")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: object())
    assert ipc.capture_launcher_conversation_append_writer() is not None
    assert ipc.capture_launcher_side_chat_conversation_append_writer() is None
    monkeypatch.delenv(ipc._APPEND_ENV)
    monkeypatch.setenv(ipc._SIDE_CHAT_APPEND_ENV, "1")
    assert ipc.capture_launcher_conversation_append_writer() is None
    assert ipc.capture_launcher_side_chat_conversation_append_writer() is not None
    ordinary = _append_request(_Borrow(), lambda: None)
    linked = replace(ordinary, caller="side-chat")
    assert ipc._conversation_append_payload(ordinary) == {"request": _APPEND_REQUEST}
    assert ipc._conversation_append_payload(linked) == {
        "caller": "side-chat",
        "request": _APPEND_REQUEST,
    }
    with pytest.raises(ipc._ProtocolError):
        ipc._conversation_append_payload(replace(ordinary, caller="forged"))  # type: ignore[arg-type]


def test_conversation_append_binds_full_start_and_permits_one_mib_result(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    marked = threading.Event()
    checked = threading.Event()
    one_mib = 1024 * 1024

    def guard() -> None:
        borrow.assert_current()
        if marked.is_set():
            checked.set()

    numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
    deadline_ns = numerator * 1_000_000_000 // denominator
    base = replace(_append_request(borrow, marked.set), assert_current=guard)
    fill = one_mib - len(ipc._start_payload(base, deadline_ns))
    content = _APPEND_MESSAGE["content"] + "雪" * (fill // 3) + "a" * (fill % 3)
    message = _APPEND_MESSAGE | {"content": content}
    request = replace(base, request=_APPEND_REQUEST | {"message": message})
    result = _APPEND_RESULT | {
        "message": _APPEND_RESULT["message"] | {"content": content},
    }
    owner_result = json.dumps(result, ensure_ascii=False).encode().ljust(one_mib, b" ")
    assert len(owner_result) == one_mib

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 13
        assert len(payload) == one_mib
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": deadline_ns,
            "conversation_append": {"request": request.request},
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        assert not marked.is_set()
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        assert marked.is_set() and checked.is_set()
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, owner_result)
        assert peer.recv(1) == b""

    with _served_append(monkeypatch, serve) as writer:
        monkeypatch.delenv(ipc._OWNER_ENV)
        monkeypatch.delenv(ipc._APPEND_ENV)
        assert writer(request) == result


def test_conversation_append_oversize_falls_back_before_sending_start(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    context = SimpleNamespace(**(vars(borrow.context) | {"activation_id": "雪" * 4096}))
    base = replace(_append_request(borrow, _unexpected_marker), context=context)
    numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
    deadline_ns = numerator * 1_000_000_000 // denominator
    fill = 1024 * 1024 - len(ipc._start_payload(base, deadline_ns)) + 1
    message = _APPEND_MESSAGE | {"content": _APPEND_MESSAGE["content"] + "x" * fill}
    request = replace(base, request=_APPEND_REQUEST | {"message": message})

    def serve(peer: socket.socket) -> None:
        assert peer.recv(1) == b""

    with (
        _served_append(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead, match="request bound"),
    ):
        writer(request)


@pytest.mark.parametrize("change", [
    {"operation": "append_saved"},
    {"conversation_id": "invalid/id"},
    {"expected_conversation_revision": True},
    {"message": {"id": "other"}},
    {"saved_input": None},
    {"saved_input": {"request": {"conversation_id": "different", "turn_id": "turn"}}},
])
def test_conversation_append_rejects_invalid_inputs_before_start(
    change: dict[str, Any],
) -> None:
    request = replace(
        _append_request(_Borrow(), _unexpected_marker),
        request=_APPEND_REQUEST | change,
    )
    with pytest.raises(ipc._ProtocolError, match="inputs are invalid"):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize("live, tag, body, error_type", [
    (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
    (False, 8, b"requires-legacy-read", ipc._ProtocolError),
    (False, 8, b"unavailable", ipc.NativeConversationAppendFailure),
    (True, 8, b"requires-legacy-read", ipc.NativeProviderRegistryRequiresLegacyRead),
    (True, 8, b"legacy-read-required", ipc._ProtocolError),
    (True, 8, b"conflict", ipc.NativeConversationAppendFailure),
    (True, 8, b"invalid", ipc.NativeConversationAppendFailure),
    (True, 8, b"not-found", ipc.NativeConversationAppendFailure),
    (True, 8, b"publication-unconfirmed", ipc._ProtocolError),
    (True, 7, json.dumps(_APPEND_RESULT).encode(), ipc._ProtocolError),
])
def test_conversation_append_classifies_failures_before_permit(
    monkeypatch: pytest.MonkeyPatch,
    live: bool,
    tag: int,
    body: bytes,
    error_type: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 13
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, body)
        if tag == 7 or body == b"legacy-read-required":
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_append(monkeypatch, serve) as writer,
        pytest.raises(error_type) as failure,
    ):
        writer(_append_request(_Borrow(), _unexpected_marker))
    if isinstance(failure.value, ipc.NativeConversationAppendFailure):
        assert failure.value.code == body.decode("ascii")


@pytest.mark.parametrize("terminal", [
    None,
    (8, b"requires-legacy-read"),
    (8, b"publication-unconfirmed"),
    (8, b"conflict"),
    (11, b""),
    (7, json.dumps(_APPEND_RESULT | {"conversation_revision": 4}).encode()),
])
def test_conversation_append_is_unconfirmed_after_permit_without_bound_result(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    marks: list[bool] = []

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 13
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        if terminal is not None:
            _send(peer, *terminal)
            if terminal[0] != 8:
                assert _receive(peer) == (9, b"")
                _send(peer, 8, b"cancelled")
            assert peer.recv(1) == b""

    with (
        _served_append(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeConversationAppendPublicationUnconfirmed),
    ):
        writer(_append_request(_Borrow(), lambda: marks.append(True)))
    assert marks == [True]


def test_conversation_append_checks_guard_after_marker_before_permit(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 13
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_append(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeConversationAppendPublicationUnconfirmed),
    ):
        writer(_append_request(borrow, borrow.revoked.set))


def test_conversation_append_above_one_mib_result_is_unconfirmed_at_header(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    marked = threading.Event()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 13
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 11)
        assert _receive(peer) == (12, b"")
        peer.sendall(_HEADER.pack(7, 1024 * 1024 + 1))
        assert _receive(peer) == (9, b"")
        assert peer.recv(1) == b""

    with (
        _served_append(monkeypatch, serve) as writer,
        pytest.raises(ipc.NativeConversationAppendPublicationUnconfirmed),
    ):
        writer(_append_request(_Borrow(), marked.set))
    assert marked.is_set()


@pytest.mark.parametrize("change", [
    {"extra": None},
    {"action": "saved"},
    {"message": _APPEND_MESSAGE | {"id": "message:" + "e" * 64}},
    {"message": _APPEND_MESSAGE | {"role": "user"}},
    {"message": _APPEND_MESSAGE | {"content": "different"}},
    {"conversation_revision": 5.0},
    {"conversation_revision": 6},
    {"store_revision": True},
    {"store_revision": 0},
    {"store_revision": 1 << 64},
])
def test_conversation_append_rejects_unbound_owner_result(change: dict[str, Any]) -> None:
    payload = json.dumps(_APPEND_RESULT | change).encode()
    request = _append_request(_Borrow(), _unexpected_marker)
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_append(payload, request)


def test_model_settings_reader_sends_only_its_role_and_accepts_one_mib_result(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    request = _model_request(borrow)
    result = {"profiles": [], "count": 0, "registry_revision": 12}
    response = json.dumps(result).encode("utf-8").ljust(1024 * 1024, b" ")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": "a" * 32,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "model_list": {},
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, response)

    with _served_model_settings(monkeypatch, serve) as reader:
        monkeypatch.setenv(ipc._SOCKET_ENV, "/invalidated-after-capture")
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert reader(request) == result


def test_captured_registry_callables_reject_requests_for_the_other_role(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        planner = ipc.capture_launcher_provider_prepare_planner()
        reader = ipc.capture_launcher_model_settings_reader()
        writer = ipc.model_save_from_environment()
        assert planner is not None
        assert reader is not None
        assert writer is not None
        save_request = _model_save_request(_Borrow(), _unexpected_marker)
        with pytest.raises(RuntimeError, match="request role is invalid"):
            planner.plan(_model_request(_Borrow()))
        with pytest.raises(RuntimeError, match="request role is invalid"):
            planner.plan(save_request)
        with pytest.raises(RuntimeError, match="request role is invalid"):
            reader(_Borrow())
        with pytest.raises(RuntimeError, match="request role is invalid"):
            reader(save_request)
        with pytest.raises(RuntimeError, match="request role is invalid"):
            writer(_model_request(_Borrow()))


@pytest.mark.parametrize("save", [False, True])
def test_model_settings_start_still_uses_the_16_kib_bound(
    monkeypatch: pytest.MonkeyPatch, save: bool,
) -> None:
    borrow = _Borrow()
    identity = vars(borrow.context) | {"profile_id": "p" * (16 * 1024)}
    borrow.context = SimpleNamespace(**identity)

    def serve(peer: socket.socket) -> None:
        assert peer.recv(1) == b""

    with (
        _served(monkeypatch, serve),
        pytest.raises(RuntimeError, match="request exceeds its bound"),
    ):
        if save:
            writer = ipc.model_save_from_environment()
            assert writer is not None
            writer(_model_save_request(borrow, _unexpected_marker))
        else:
            reader = ipc.capture_launcher_model_settings_reader()
            assert reader is not None
            reader(_model_request(borrow))


def test_model_settings_revocation_waits_for_cleanup_confirmation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        pending_check = _HEADER.pack(2, 0)
        peer.sendall(pending_check[:2])
        borrow.revoked.set()
        assert _receive(peer) == (9, b"")
        peer.sendall(pending_check[2:])
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with _served_model_settings(monkeypatch, serve) as reader:
        with pytest.raises(PermissionError, match="fixture lease revoked"):
            reader(_model_request(borrow))


def test_model_settings_result_above_one_mib_cancels_at_header(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        peer.sendall(_HEADER.pack(7, 1024 * 1024 + 1))
        assert _receive(peer) == (9, b"")
        assert peer.recv(1) == b""

    with _served_model_settings(monkeypatch, serve) as reader:
        with pytest.raises(RuntimeError, match="cleanup was unconfirmed"):
            reader(_model_request(_Borrow()))


@pytest.mark.parametrize("apply", [False, True])
def test_registry_limit_allows_fallback_after_a_live_checkpoint(
    monkeypatch: pytest.MonkeyPatch, apply: bool,
) -> None:
    borrow = _Borrow()
    if apply:
        borrow.frozen_plan = {"expected_revision": 42}

    def serve(peer: socket.socket) -> None:
        tag, data = _receive(peer)
        assert tag == 1
        frame = json.loads(data)
        assert frame.get("apply") == borrow.frozen_plan
        assert ("apply" in frame) is apply
        assert "plan" not in frame
        assert "key_value" not in frame["request"]
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 8, b"legacy-read-required")
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
            planner.plan(borrow)


@pytest.mark.parametrize("apply", [False, True])
@pytest.mark.parametrize("tag, size", [(4, 0), (5, 2), (6, 0), (7, 16 * 1024 + 1)])
def test_obsolete_document_tags_and_oversized_results_cancel_the_exchange(
    monkeypatch: pytest.MonkeyPatch, apply: bool, tag: int, size: int,
) -> None:
    borrow = _Borrow()
    if apply:
        borrow.frozen_plan = {"expected_revision": 42}

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        # The Host must reject the header without waiting for the claimed body.
        peer.sendall(_HEADER.pack(tag, size))
        assert _receive(peer) == (9, b"")
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(RuntimeError, match="cleanup was unconfirmed"):
            planner.plan(borrow)


def test_captured_launcher_borrow_preserves_raw_request_and_checks_liveness(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    plan = {"expected_revision": 42, "endpoint": "http://127.0.0.1:11434/v1"}

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": "a" * 32,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "request": {
                "connection-name": "fixture",
                "endpoint": "http://127.0.0.1:11434/v1/",
                "catalog-provider-id": "fixture-id",
                "display-name": "ローカル",
                "capabilities": ["ai.stream", "ai.generate"],
            },
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(plan).encode())

    with _served(monkeypatch, serve) as planner:
        monkeypatch.setenv(ipc._SOCKET_ENV, "/invalidated-after-capture")
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert planner.plan(borrow) == plan


def test_result_before_a_live_checkpoint_is_rejected(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 7, b"{}")
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(RuntimeError, match="frame is out of order"):
            planner.plan(_Borrow())


def test_size_fallback_requires_a_live_checkpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 8, b"legacy-read-required")

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(RuntimeError, match="failed") as error:
            planner.plan(_Borrow())
        assert not isinstance(error.value, ipc.NativeProviderRegistryRequiresLegacyRead)


@pytest.mark.parametrize("work_started", [False, True])
def test_inapplicable_can_decline_only_before_a_live_checkpoint(
    monkeypatch: pytest.MonkeyPatch, work_started: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if work_started:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 10)
        if work_started:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")

    with _served(monkeypatch, serve) as planner:
        if work_started:
            with pytest.raises(RuntimeError, match="frame is out of order") as error:
                planner.plan(_Borrow())
            assert not isinstance(error.value, ipc.NativeProviderPrepareUnavailable)
        else:
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                planner.plan(_Borrow())


def test_revocation_cancels_once_across_a_fragmented_live_checkpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        pending_check = _HEADER.pack(2, 0)
        peer.sendall(pending_check[:2])
        borrow.revoked.set()
        assert _receive(peer) == (9, b"")
        peer.sendall(pending_check[2:])
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(PermissionError, match="fixture lease revoked"):
            planner.plan(borrow)


@pytest.mark.parametrize("terminal", [None, (7, b"{}"), (8, b"unexpected")])
def test_deadline_discards_late_plan_and_requires_cleanup_proof(
    monkeypatch: pytest.MonkeyPatch, terminal: tuple[int, bytes] | None,
) -> None:
    borrow = _Borrow(lifetime=0.25)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        assert _receive(peer) == (9, b"")
        if terminal is not None:
            _send(peer, *terminal)

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(RuntimeError, match="cleanup was unconfirmed"):
            planner.plan(borrow)


def test_deadline_keeps_original_failure_after_cancel_cleanup(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow(lifetime=0.25)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")

    with _served(monkeypatch, serve) as planner:
        with pytest.raises(TimeoutError, match="deadline elapsed"):
            planner.plan(borrow)


@pytest.mark.parametrize(
    "operation", [
        "provider", "model-resolve", "saved-receipt", "turn-read", "turn-settlement",
        "conversation-confirmation",
    ],
)
def test_real_child_rejects_socket_owned_by_a_different_same_uid_process(
    operation: str,
) -> None:
    runtime = Path(__file__).resolve().parents[1]
    child_code = """
import sys
import time
from types import SimpleNamespace
from core_runtime import native_provider_prepare_ipc
borrow = SimpleNamespace(
    deadline_monotonic=time.monotonic() + 4, assert_current=lambda: None,
)
if sys.argv[1] == "model-resolve":
    invoke = native_provider_prepare_ipc.capture_launcher_model_resolve_reader()
    borrow = native_provider_prepare_ipc.NativeModelResolveRequest(
        None, "a" * 32, borrow.deadline_monotonic, borrow.assert_current,
        "generate", "fixture",
    )
elif sys.argv[1] == "saved-receipt":
    invoke = native_provider_prepare_ipc.capture_launcher_saved_receipt_reader()
    borrow = native_provider_prepare_ipc.NativeSavedReceiptRequest(
        None, "a" * 32, borrow.deadline_monotonic, borrow.assert_current,
        "saved-turn", "fixture",
    )
elif sys.argv[1] == "turn-read":
    invoke = native_provider_prepare_ipc.capture_launcher_saved_turn_reader()
    borrow = native_provider_prepare_ipc.NativeSavedTurnReadRequest(
        None, "a" * 32, borrow.deadline_monotonic, borrow.assert_current,
        "saved-reconcile", "fixture",
    )
elif sys.argv[1] == "turn-settlement":
    invoke = native_provider_prepare_ipc.capture_launcher_saved_turn_settlement_writer()
    borrow = native_provider_prepare_ipc.NativeSavedTurnSettlementRequest(
        None, "a" * 32, borrow.deadline_monotonic, borrow.assert_current,
        "saved-turn", "fixture", "sha256:" + "b" * 64, None, {}, lambda: None,
    )
elif sys.argv[1] == "conversation-confirmation":
    invoke = native_provider_prepare_ipc.capture_launcher_conversation_confirmation_writer()
    borrow = native_provider_prepare_ipc.NativeConversationConfirmationRequest(
        context=None, runtime_instance="a" * 32,
        deadline_monotonic=borrow.deadline_monotonic, assert_current=borrow.assert_current,
        caller="saved-turn", terminal={}, mark_publication_possible=lambda: None,
    )
else:
    planner = native_provider_prepare_ipc.capture_launcher_provider_prepare_planner()
    invoke = planner.plan
try:
    invoke(borrow)
except PermissionError as error:
    if str(error) != 'native Provider preparation peer could not be verified':
        raise
else:
    raise AssertionError('substituted socket owner was authenticated')
"""
    server_code = """
import socket
import sys
with socket.socket(socket.AF_UNIX) as listener:
    listener.settimeout(5)
    listener.bind(sys.argv[1])
    listener.listen(1)
    print('ready', flush=True)
    peer, _ = listener.accept()
    with peer:
        peer.settimeout(5)
        assert peer.recv(1) == b'', 'untrusted server received data'
"""
    with tempfile.TemporaryDirectory(dir="/tmp") as root:
        address = str(Path(root) / "substitute.sock")
        environment = os.environ | {
            ipc._SOCKET_ENV: address, ipc._OWNER_ENV: _owner(),
            ipc._SAVED_TURN_READ_ENV: "1",
        }
        with subprocess.Popen(
            [sys.executable, "-B", "-c", server_code, address],
            stdout=subprocess.PIPE,
        ) as server:
            try:
                assert server.stdout is not None
                assert server.stdout.readline() == b"ready\n"
                subprocess.run(
                    [sys.executable, "-B", "-c", child_code, operation],
                    env=environment, cwd=runtime, timeout=6, check=True,
                )
                assert server.wait(timeout=6) == 0
            finally:
                if server.poll() is None:
                    server.kill()


@pytest.mark.parametrize(
    "role", (*ipc._SAVED_LOCAL_CHAT_ROLES, *ipc.GATEWAY_PROVIDER_SNAPSHOT_ROLES.values()),
)
def test_provider_snapshot_receives_the_original_owner_reply(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ProviderSnapshotRole,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role,
    )
    expected = {
        "version": "rumi.provider-registry.store.v1",
        "profile_id": borrow.context.profile_id,
        "revision": 1 << 140,
        "providers": [{"metadata": {"weight": 0.25, "note": "接続" * 6000}}],
    }

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == 1
        assert json.loads(frame)["provider_snapshot"] == {"role": role}
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(expected, ensure_ascii=False).encode())
        assert peer.recv(1) == b""

    monkeypatch.delenv(ipc._PROVIDER_SNAPSHOT_ENV, raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_provider_snapshot_reader() is None
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "1")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None
        assert not reader.supports_gateway
        if role in ipc.GATEWAY_PROVIDER_SNAPSHOT_ROLES.values():
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "2")
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and reader.supports_gateway
        assert reader(request) == expected


@pytest.mark.parametrize("delivery", ("generate", "stream"))
@pytest.mark.parametrize(
    ("side_chat", "quote", "version"),
    [
        (False, False, 9), (False, False, 10), (False, False, 11),
        (True, False, 10), (True, False, 11),
        (False, True, 11), (True, True, 11),
        (False, False, 12), (True, False, 12), (False, True, 12), (True, True, 12),
    ],
)
def test_gateway_provider_health_uses_the_opaque_read_frame(
    monkeypatch: pytest.MonkeyPatch, delivery: str, side_chat: bool, quote: bool, version: int,
) -> None:
    borrow = _Borrow()
    kind = f"quote-{delivery}" if quote else delivery
    role = ipc.GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, kind]
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role,
    )
    expected = {"providers": [
        {"provider_instance_id": "fixture", "status": "available",
         "observed_at": 1_901_234_567.125, "verified": True},
        {"provider_instance_id": "unverified", "status": "unknown",
         "observed_at": None, "verified": False},
    ]}

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == ipc._START
        start = json.loads(frame)
        assert start.keys() == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns", "provider_snapshot",
        }
        prefix = "side-chat-" if side_chat else ""
        assert start["provider_snapshot"] == {"role": f"{prefix}gateway-health-{kind}"}
        assert start["identity"]["profile_id"] == borrow.context.profile_id
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "15")
        assert ipc.capture_launcher_provider_snapshot_reader() is None
        minimum = 11 if quote else 10 if side_chat else 9
        for older in range(8, minimum):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, str(older))
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and reader.supports_model_access_projection
            assert reader.supports_gateway_health is (older >= 9)
            assert reader.supports_side_chat_gateway_health is (older >= 10)
            assert not reader.supports_gateway_quote_health
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, str(version))
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_gateway_health
        assert reader.supports_model_access_projection
        assert reader.supports_side_chat_gateway_health is (version >= 10)
        assert reader.supports_gateway_quote_health is (version >= 11)
        assert reader.supports_workflow_health is (version == 12)
        assert reader(request) == expected


@pytest.mark.parametrize(
    "role,result",
    [
        ("gateway-generate", {"providers": []}),
        ("side-chat-gateway-quote-stream", {"providers": []}),
        ("gateway-health-generate", {
            "version": "rumi.provider-registry.store.v1",
            "profile_id": "defaults", "revision": 0, "providers": [],
        }),
        ("side-chat-gateway-health-stream", {"providers": [
            {"provider_instance_id": "fixture", "status": "available",
             "observed_at": True, "verified": True},
        ]}),
        ("gateway-health-quote-generate", {
            "version": "rumi.provider-registry.store.v1",
            "profile_id": "defaults", "revision": 0, "providers": [],
        }),
        ("workflow-health-text", {
            "version": "rumi.provider-registry.store.v1",
            "profile_id": "defaults", "revision": 0, "providers": [],
        }),
        ("conversation-complete-health", {
            "version": "rumi.provider-registry.store.v1",
            "profile_id": "defaults", "revision": 0, "providers": [],
        }),
    ],
)
def test_gateway_health_rejects_results_outside_the_owner_shape(role, result) -> None:
    with pytest.raises(ipc._ProtocolError, match="snapshot result is invalid"):
        ipc._decode_provider_snapshot(json.dumps(result).encode(), "defaults", role)


@pytest.mark.parametrize("role", ("workflow-health-text", "workflow-health-messages"))
@pytest.mark.parametrize("entry", ipc.WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES)
@pytest.mark.parametrize(
    "version", ("12", "12-health-only", "13", "13-health-only", "14", "14-health-only"),
)
def test_workflow_provider_health_carries_the_exact_entry(
    monkeypatch: pytest.MonkeyPatch,
    role: ipc.WorkflowProviderHealthRole,
    entry: ipc.WorkflowSnapshotEntry,
    version: str,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role, workflow_entry=entry,
    )
    expected = {"providers": [
        {"provider_instance_id": "fixture", "status": "available",
         "observed_at": 1_901_234_567.125, "verified": True},
    ]}

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == ipc._START
        assert json.loads(frame)["provider_snapshot"] == {"role": role, "entry": entry}
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "11")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_workflow_adapter
        assert reader.supports_gateway_quote_health and not reader.supports_workflow_health
        with pytest.raises(ipc.NativeProviderPrepareUnavailable):
            reader(request)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, version)
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None
        assert reader.supports_gateway_quote_health and reader.supports_workflow_health
        assert reader.supports_workflow_adapter is (not version.endswith("-health-only"))
        if version.endswith("-health-only"):
            assert not reader.supports_gateway and not reader.supports_workflow
            for raw_role, raw_entry in [("generate", None), ("workflow-text", entry)]:
                raw_request = ipc.NativeProviderSnapshotRequest(
                    borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
                    borrow.assert_current, raw_role, workflow_entry=raw_entry,
                )
                with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                    reader(raw_request)
        assert reader(request) == expected


@pytest.mark.parametrize("version", ("13", "13-health-only", "14", "14-health-only"))
def test_conversation_complete_health_carries_only_the_exact_role(
    monkeypatch: pytest.MonkeyPatch, version: str,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, ipc.CONVERSATION_COMPLETE_HEALTH_ROLE,
    )
    expected = {"providers": [
        {"provider_instance_id": "fixture", "status": "available",
         "observed_at": 1_901_234_567.125, "verified": True},
    ]}

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == ipc._START
        start = json.loads(frame)
        assert start.keys() == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns", "provider_snapshot",
        }
        assert start["provider_snapshot"] == {"role": "conversation-complete-health"}
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        for older in ("12", "12-health-only"):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, older)
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and reader.supports_workflow_health
            assert not reader.supports_conversation_complete_health
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
        for unknown in ("11-health-only", "15-health-only"):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, unknown)
            assert ipc.capture_launcher_provider_snapshot_reader() is None
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, version)
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_conversation_complete_health
        assert reader.supports_raw_snapshot is (not version.endswith("-health-only"))
        assert reader(request) == expected


@pytest.mark.parametrize("role", ("reviewer-health-quote", "reviewer-health-generate"))
@pytest.mark.parametrize("version", ("14", "14-health-only"))
def test_reviewer_health_sends_the_exact_role_without_review_material(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ReviewerHealthRole, version: str,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role,
    )
    expected = {"providers": [
        {"provider_instance_id": "configured-reviewer", "status": "unavailable",
         "observed_at": 1_901_234_567.125, "verified": True},
    ]}

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == ipc._START
        start = json.loads(frame)
        assert start.keys() == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns", "provider_snapshot",
        }
        assert start["provider_snapshot"] == {"role": role}
        assert start["identity"]["profile_id"] == borrow.context.profile_id
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        for older in ("13", "13-health-only"):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, older)
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and reader.supports_conversation_complete_health
            assert not reader.supports_reviewer_health
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)

        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, version)
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_reviewer_health
        assert reader.supports_gateway_quote_health and reader.supports_workflow_health
        assert reader.supports_conversation_complete_health
        assert reader.supports_raw_snapshot is (version == "14")
        if version == "14-health-only":
            for raw_role, entry in (
                ("generate", None), ("gateway-quote-generate", None),
                ("workflow-text", "run.advance"), ("model-access-read", None),
            ):
                raw_request = replace(request, role=raw_role, workflow_entry=entry)
                with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                    reader(raw_request)
        assert reader(request) == expected


@pytest.mark.parametrize("role", ("reviewer-health-quote", "reviewer-health-generate"))
@pytest.mark.parametrize("result", [
    {"version": "rumi.provider-registry.store.v1", "profile_id": "defaults",
     "revision": 0, "providers": []},
    {"providers": [{"provider_instance_id": "fixture", "status": "available",
                    "observed_at": 1, "verified": True,
                    "credential_handle": "credential:fixture"}]},
])
def test_reviewer_health_rejects_raw_or_unredacted_results(
    role: ipc.ReviewerHealthRole, result: dict[str, Any],
) -> None:
    with pytest.raises(ipc._ProtocolError, match="snapshot result is invalid"):
        ipc._decode_provider_snapshot(json.dumps(result).encode(), "defaults", role)


@pytest.mark.parametrize("role", ipc._WORKFLOW_PROVIDER_SNAPSHOT_ROLES)
@pytest.mark.parametrize("entry", ipc.WORKFLOW_PROVIDER_SNAPSHOT_ENTRIES)
def test_workflow_provider_snapshot_carries_the_exact_entry(
    monkeypatch: pytest.MonkeyPatch,
    role: ipc.WorkflowProviderSnapshotRole,
    entry: ipc.WorkflowSnapshotEntry,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role, workflow_entry=entry,
    )
    result = {
        "version": "rumi.provider-registry.store.v1",
        "profile_id": borrow.context.profile_id,
        "revision": 1,
        "providers": [{"display_name": "ローカル", "metadata": {"cost": 0.125}}],
    }

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == 1
        assert json.loads(frame)["provider_snapshot"] == {"role": role, "entry": entry}
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(result).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "4")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and not reader.supports_workflow
        with pytest.raises(ipc.NativeProviderPrepareUnavailable):
            reader(request)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "5")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_workflow and reader.supports_query
        assert not reader.supports_workflow_adapter
        if role in ipc._WORKFLOW_ADAPTER_PROVIDER_SNAPSHOT_ROLES:
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "6")
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and reader.supports_workflow_adapter
            assert reader.supports_workflow and reader.supports_query
        assert reader(request) == result


@pytest.mark.parametrize("role", ipc._MODEL_ACCESS_PROVIDER_SNAPSHOT_ROLES)
def test_model_access_provider_snapshot_is_a_v7_raw_borrow(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelAccessProviderSnapshotRole,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role,
    )
    result = {
        "version": "rumi.provider-registry.store.v1",
        "profile_id": borrow.context.profile_id,
        "revision": 1,
        "providers": [{"metadata": {"cost": 0.125}}],
    }

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == 1
        assert json.loads(frame)["provider_snapshot"] == {"role": role}
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(result).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        for version in ("4", "6"):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, version)
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None and not reader.supports_model_access
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "7")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_model_access
        assert reader.supports_workflow_adapter and reader.supports_query
        assert reader(request) == result


@pytest.mark.parametrize(("role", "entry"), [
    ("workflow-text", None), ("workflow-messages", "run.get"), ("generate", "run.advance"),
    ("workflow-text-adapter", None), ("workflow-messages-adapter", "run.resume"),
    ("model-access-catalog", "run.advance"),
    ("workflow-health-text", None), ("workflow-health-messages", "run.get"),
    ("workflow-health-audio-transcribe", "run.advance"),
    ("workflow-health-text-adapter", "run.step.resume"),
    ("conversation-complete-health", "run.advance"),
    ("conversation-complete-health-stream", None),
    ("reviewer-health-quote", "run.advance"),
    ("reviewer-health-generate", "run.step.resume"),
    ("reviewer-health-stream", None),
])
def test_workflow_provider_snapshot_rejects_mismatched_entry(role, entry) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role, workflow_entry=entry,
    )
    with pytest.raises(ipc._ProtocolError, match="snapshot role"):
        ipc._start_payload(request, 1)


@pytest.mark.parametrize("phase", ["policy", "prepare-catalog", "project-catalog"])
def test_model_access_projection_v8_uses_the_funded_read_only_body(
    monkeypatch: pytest.MonkeyPatch, phase: ipc.ModelAccessProjectionPhase,
) -> None:
    borrow = _Borrow()
    identity = "connection/work"
    role = "model-access-read" if phase == "policy" else "model-access-catalog"
    request = {"phase": phase, "provider_instance_id": identity}
    snapshot = {
        "version": "rumi.provider-registry.store.v1", "profile_id": borrow.context.profile_id,
        "revision": 1, "providers": [],
    }
    if phase == "policy":
        reply = {
            "profile_id": borrow.context.profile_id, "provider_instance_id": identity,
            "registry_revision": 1, "model_access": None, "native_capability": None,
        }
    elif phase == "prepare-catalog":
        request["discovery_filters"] = {"output_modalities": ["text"]}
        reply = {"result": {"provider_id": "openrouter"}, "snapshot": snapshot}
    else:
        request["catalog"] = {"models": []}
        reply = {"snapshot": snapshot, "result": {
            "profile_id": borrow.context.profile_id, "provider_instance_id": identity,
            "models": [], "status": "live",
        }}
    projection = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic, borrow.assert_current,
        role, model_access_projection=request,
    )

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == 1
        start = json.loads(frame)
        assert "provider_snapshot" not in start
        _send(peer, 14)
        tag, data = _receive(peer)
        assert tag == 15 and json.loads(data) == request
        assert start["model_access_projection"] == {"phase": phase, "input_bytes": len(data)}
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(reply).encode())
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "7")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and not reader.supports_model_access_projection
        with pytest.raises(ipc.NativeProviderPrepareUnavailable):
            reader(projection)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "8")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_model_access_projection
        assert reader(projection) == reply


@pytest.mark.parametrize("field", ["wide", "nonfinite", "surrogate"])
def test_model_access_projection_rejects_incompatible_input_before_sending(field: str) -> None:
    value = {
        "wide": "界" * ipc._OWNER_RESULT_LIMIT,
        "nonfinite": float("nan"),
        "surrogate": "\ud800",
    }[field]
    with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead, match="Model Access input"):
        ipc._model_access_projection_input({
            "phase": "project-catalog", "provider_instance_id": "connection/work",
            "catalog": {"ignored": value},
        })


def test_model_access_catalog_pages_keep_order_and_projection_fields(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(ipc, "_MODEL_ACCESS_CATALOG_PAGE_BYTES", 480)
    rows = [{
        "provider_id": "openrouter", "provider_model_id": f"vendor/{index}",
        "display_name": f"モデル {index}", "unused": "x" * ipc._OWNER_RESULT_LIMIT,
    } for index in range(6)]
    request = {
        "phase": "project-catalog",
        "provider_instance_id": "connection/work",
        "catalog": {
            "models": rows,
            "inventory": {"openrouter": {
                "source": "openrouter_models_api", "stale": False, "unused": "x",
            }},
            "providers": [{"provider_id": "openrouter", "unused": "x"}],
            "unused": "x" * ipc._OWNER_RESULT_LIMIT,
        },
    }
    batches = list(ipc._model_access_catalog_pages(request))
    assert len(batches) > 1
    observed = []
    for page in batches:
        assert len(ipc._model_access_projection_input(page)) <= 480
        catalog = page["catalog"]
        assert catalog["inventory"] == {
            "openrouter": {"source": "openrouter_models_api", "stale": False},
        }
        assert catalog["providers"] == [{"provider_id": "openrouter"}]
        assert catalog.keys() == {"inventory", "providers", "models"}
        observed.extend(catalog["models"])
    assert observed == [
        {key: value for key, value in row.items() if key != "unused"} for row in rows
    ]


def test_model_access_catalog_pages_keep_a_live_empty_result() -> None:
    request = {
        "phase": "project-catalog",
        "provider_instance_id": "connection/work",
        "catalog": {"models": [None, "ignored"], "unused": "irrelevant data"},
    }
    calls = []

    def project(page):
        calls.append(page)
        return {"snapshot": {"revision": 2}, "result": {"status": "live", "models": []}}

    assert ipc.project_model_access_catalog_pages(request, project) == {
        "snapshot": {"revision": 2}, "result": {"status": "live", "models": []},
    }
    assert calls == [{**request, "catalog": {"models": []}}]


@pytest.mark.parametrize("role", ipc._PROJECTED_PROVIDER_SNAPSHOT_ROLES)
@pytest.mark.parametrize("unexpected_field", [None, "credential_handle", "endpoint"])
def test_provider_snapshot_settings_role_only_accepts_the_public_view(
    monkeypatch: pytest.MonkeyPatch,
    role: ipc.ProjectedProviderSnapshotRole,
    unexpected_field: str | None,
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, role,
    )
    row = {
        "provider_instance_id": "provider/one", "display_name": "ローカル",
        "enabled": True, "credential_status": "not_required",
        "health_status": "verified", "reachability": "available",
        "observed_at": 108, "adapter_id": "local-openai-compatible",
    }
    if unexpected_field is not None:
        row[unexpected_field] = "unexpected value"
    result = {"revision": 2, "providers": [row]}

    def serve(peer: socket.socket) -> None:
        tag, frame = _receive(peer)
        assert tag == 1
        assert json.loads(frame)["provider_snapshot"] == {"role": role}
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(result, ensure_ascii=False).encode())
        if unexpected_field is not None:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with _served(monkeypatch, serve):
        query_role = role in ipc._QUERY_PROVIDER_SNAPSHOT_ROLES
        for old_version in (("1", "2", "3") if query_role else ("1", "2")):
            monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, old_version)
            reader = ipc.capture_launcher_provider_snapshot_reader()
            assert reader is not None
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                reader(request)
        monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "4" if query_role else "3")
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None and reader.supports_gateway and reader.supports_projected
        assert reader.supports_query is query_role
        if unexpected_field is not None:
            with pytest.raises(ipc._ProtocolError):
                reader(request)
        else:
            assert reader(request) == result


@pytest.mark.parametrize(
    ("live", "tag", "response", "error"),
    [
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"legacy-read-required", ipc._ProtocolError),
        (True, 8, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        (True, 8, b"denied", ipc._ProtocolError),
        (True, 7, b'{"version":"rumi.provider-registry.store.v1","profile_id":"other",'
         b'"revision":0,"providers":[]}', ipc._ProtocolError),
    ],
)
def test_provider_snapshot_only_falls_back_on_authenticated_compatibility(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, response: bytes,
    error: type[RuntimeError],
) -> None:
    borrow = _Borrow()
    request = ipc.NativeProviderSnapshotRequest(
        borrow.context, borrow.runtime_instance, borrow.deadline_monotonic,
        borrow.assert_current, "side-chat-stream",
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, response)
        if tag == 7:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._PROVIDER_SNAPSHOT_ENV, "1")
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_provider_snapshot_reader()
        assert reader is not None
        with pytest.raises(error) as failure:
            reader(request)
        if tag == 7:
            assert str(failure.value) == "native Provider snapshot result is invalid"


def _conversation_get_request(
    borrow: _Borrow,
    caller: ipc.ConversationGetCaller = "shell",
    receive_presentation: (
        Callable[[Mapping[str, Any], Mapping[str, Any]], None] | None
    ) = None,
) -> ipc.NativeConversationGetRequest:
    return ipc.NativeConversationGetRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        caller=caller,
        conversation_id="conversation-1",
        receive_presentation=receive_presentation,
    )


def _conversation_list_request(borrow: _Borrow) -> ipc.NativeConversationListRequest:
    return ipc.NativeConversationListRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
    )


def _conversation_get_sidecar(
    profile_id: str = "defaults",
) -> tuple[dict[str, Any], dict[str, Any]]:
    owner = {
        "conversation": {
            "id": "conversation-1",
            "model_reference": "provider/model",
            "count": 1 << 140,
            "metadata": {"rank": 1, "signed_zero": -0.0},
            "messages": [
                {
                    "id": "message-1",
                    "role": "assistant",
                    "status": "complete",
                    "content": "created",
                    "metadata": {"large_value": 1 << 130},
                    "tool_logs": [
                        {
                            "tool_name": "coding_file_create",
                            "result": {"created": True, "path": "demo.txt"},
                            "file_edit_receipt": {"profile_id": "forged"},
                        },
                        {
                            "tool_name": "coding_file_write",
                            "result": {"created": True, "path": "other.txt"},
                        },
                        "opaque-log",
                    ],
                },
                {
                    "id": "message-2",
                    "role": "user",
                    "content": "read this",
                    "tool_logs": None,
                },
            ],
        },
    }
    record = owner["conversation"]
    presentation = deepcopy(record)
    presentation["model"] = record["model_reference"]
    for message in presentation["messages"]:
        message["conversation_id"] = record["id"]
    logs = presentation["messages"][0]["tool_logs"]
    logs[0].pop("file_edit_receipt")
    logs[1]["file_edit_receipt"] = {
        "profile_id": profile_id,
        "receipt_id": "file-edit:fixture",
        "status": "committed",
    }
    return owner, presentation


@contextmanager
def _served_conversation_read(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[ipc._LauncherConversationGet]:
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_conversation_get_reader()
        assert reader is not None
        yield reader


@pytest.mark.parametrize("caller", ["shell", "saved-turn", "saved-orchestration"])
def test_conversation_get_uses_closed_role_and_opaque_bounded_owner_json(
    monkeypatch: pytest.MonkeyPatch, caller: ipc.ConversationGetCaller,
) -> None:
    borrow = _Borrow()
    request = _conversation_get_request(borrow, caller)
    expected = {
        "conversation": {
            "id": request.conversation_id,
            "metadata": {"probability": 0.25, "huge_id": 1 << 140},
            "messages": [{"content": "会話", "metadata": {"linked": ["parent"]}}],
        },
    }
    response = json.dumps(expected, ensure_ascii=False).encode("utf-8")
    response = response.ljust(1024 * 1024, b" ")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "conversation_get": {
                "caller": caller,
                "conversation_id": request.conversation_id,
            },
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, response)
        assert peer.recv(1) == b""

    with _served_conversation_read(monkeypatch, serve) as reader:
        assert reader(request) == expected


def test_conversation_list_sends_empty_role_and_preserves_owner_snapshot(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    expected = {
        "version": "rumi.conversation-store.v1",
        "profile_id": borrow.context.profile_id,
        "revision": 1 << 70,
        "conversations": [
            {"id": "a", "metadata": {"probability": 0.25, "large_value": 1 << 140}},
            {"id": "b", "messages": [{"content": "会話"}]},
        ],
        "migration": {"opaque": "保管"},
    }

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "conversation_list": {},
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        response = json.dumps(expected, ensure_ascii=False).encode("utf-8")
        _send(peer, 7, response.ljust(1024 * 1024, b" "))
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "3-list-only")
    with _served_conversation_read(monkeypatch, serve) as reader:
        monkeypatch.delenv(ipc._LINKED_CONVERSATION_READ_ENV)
        assert reader(_conversation_list_request(borrow)) == expected


@pytest.mark.parametrize(
    "invalid_fields",
    [
        {"version": "other"}, {"profile_id": "other"},
        {"conversations": {}}, {"extra": True},
    ],
)
def test_conversation_list_rejects_invalid_snapshot_fields(
    invalid_fields: dict[str, Any],
) -> None:
    snapshot = {
        "version": "rumi.conversation-store.v1", "profile_id": "defaults",
        "revision": 0, "conversations": [], "migration": None,
    }
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_list_response(
            json.dumps({**snapshot, **invalid_fields}).encode(),
            "defaults",
            presentation_requested=False,
        )


def test_conversation_list_leaves_legacy_revision_and_row_validation_to_http() -> None:
    snapshot = {
        "version": "rumi.conversation-store.v1", "profile_id": "defaults",
        "revision": "legacy", "conversations": [None], "migration": None,
    }
    decoded, presentation = ipc._decode_conversation_list_response(
        json.dumps(snapshot).encode(), "defaults", presentation_requested=False,
    )
    assert decoded == snapshot
    assert presentation is None


def _conversation_list_sidecar() -> tuple[dict[str, Any], dict[str, Any]]:
    owner = {
        "version": "rumi.conversation-store.v1",
        "profile_id": "defaults",
        "revision": 1 << 70,
        "conversations": [
            {
                "id": "conversation-a",
                "type": "chat",
                "model_reference": "provider/model",
                "metadata": {"rank": 1, "signed_zero": -0.0},
            },
            {"id": "conversation-b", "model_reference": ""},
        ],
        "migration": {"state": "unchanged"},
    }
    presentation = {
        "conversations": [
            {**deepcopy(row), "model": row.get("model_reference", "")}
            for row in owner["conversations"]
        ],
        "total": len(owner["conversations"]),
        "store_revision": owner["revision"],
    }
    return owner, presentation


def test_conversation_get_projection_preserves_owner_and_display_delta() -> None:
    owner, presentation = _conversation_get_sidecar()
    payload = json.dumps({
        "owner": owner,
        "presentation": presentation,
    }).encode()

    decoded_owner, decoded_presentation = ipc._decode_conversation_get_response(
        payload,
        "defaults",
        presentation_requested=True,
    )

    assert decoded_owner == owner
    assert decoded_owner["conversation"]["count"] == 1 << 140
    assert (
        decoded_owner["conversation"]["messages"][0]["metadata"]["large_value"]
        == 1 << 130
    )
    assert math.copysign(
        1.0, decoded_presentation["metadata"]["signed_zero"],
    ) == -1.0
    assert decoded_presentation == presentation
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_get_response(
            payload,
            "defaults",
            presentation_requested=False,
        )


@pytest.mark.parametrize(
    "defect",
    [
        "model_alias",
        "record_extra",
        "message_value",
        "signed_zero",
        "receipt_profile",
        "receipt_outside_log",
        "receipt_on_existing_receipt",
        "receipt_on_non_object_log",
        "presentation_extra",
    ],
)
def test_conversation_get_presentation_rejects_projection_drift(defect: str) -> None:
    owner, presentation = _conversation_get_sidecar()
    if defect == "model_alias":
        presentation["model"] = "other/model"
    elif defect == "record_extra":
        presentation["created"] = True
    elif defect == "message_value":
        presentation["messages"][0]["metadata"]["large_value"] = True
    elif defect == "signed_zero":
        presentation["metadata"]["signed_zero"] = 0.0
    elif defect == "receipt_profile":
        presentation["messages"][0]["tool_logs"][1]["file_edit_receipt"][
            "profile_id"
        ] = "other-profile"
    elif defect == "receipt_outside_log":
        presentation["file_edit_receipt"] = {
            "profile_id": "defaults",
        }
    elif defect == "receipt_on_existing_receipt":
        presentation["messages"][0]["tool_logs"][0]["file_edit_receipt"] = {
            "profile_id": "defaults",
        }
    elif defect == "receipt_on_non_object_log":
        presentation["messages"][0]["tool_logs"][2] = {
            "file_edit_receipt": {"profile_id": "defaults"},
        }
    else:
        presentation["extra"] = True
    payload = json.dumps({"owner": owner, "presentation": presentation}).encode()

    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_get_response(
            payload,
            "defaults",
            presentation_requested=True,
        )


def test_conversation_get_presentation_rejects_profile_mismatch() -> None:
    owner, presentation = _conversation_get_sidecar("other-profile")
    payload = json.dumps({"owner": owner, "presentation": presentation}).encode()

    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_get_response(
            payload,
            "defaults",
            presentation_requested=True,
        )


def test_conversation_get_presentation_is_requested_and_delivered_after_live_reply(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    owner, presentation = _conversation_get_sidecar()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = _conversation_get_request(
        borrow,
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        assert json.loads(payload)["conversation_get"] == {
            "caller": "shell",
            "conversation_id": request.conversation_id,
            "presentation": "conversation_record",
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps({
            "owner": owner,
            "presentation": presentation,
        }).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "5")
    with _served_conversation_read(monkeypatch, serve) as reader:
        monkeypatch.delenv(ipc._LINKED_CONVERSATION_READ_ENV)
        assert reader(request) == owner
    assert callbacks == [(owner, presentation)]


def test_conversation_get_presentation_callback_waits_for_live_guard(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    owner, presentation = _conversation_get_sidecar()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = _conversation_get_request(
        borrow,
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )
    decode = ipc._decode_conversation_get_response

    def decode_and_revoke(
        payload: bytes,
        profile_id: str,
        *,
        presentation_requested: bool,
    ) -> tuple[dict[str, Any], dict[str, Any] | None]:
        result = decode(
            payload,
            profile_id,
            presentation_requested=presentation_requested,
        )
        borrow.revoked.set()
        return result

    monkeypatch.setattr(ipc, "_decode_conversation_get_response", decode_and_revoke)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps({
            "owner": owner,
            "presentation": presentation,
        }).encode())
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "5")
    with (
        _served_conversation_read(monkeypatch, serve) as reader,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        reader(request)
    assert callbacks == []


def test_conversation_get_presentation_is_omitted_for_legacy_peer(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    owner, _ = _conversation_get_sidecar()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = _conversation_get_request(
        borrow,
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )

    def serve(peer: socket.socket) -> None:
        _, payload = _receive(peer)
        assert json.loads(payload)["conversation_get"] == {
            "caller": "shell",
            "conversation_id": request.conversation_id,
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(owner).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "4")
    with _served_conversation_read(monkeypatch, serve) as reader:
        assert reader(request) == owner
    assert callbacks == []


def test_conversation_get_presentation_rejects_non_shell_and_linked_requests(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher = ipc._Launcher(b"/fixture.sock", 2, "darwin:2:1:000000")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: launcher)
    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "5")
    reader = ipc.capture_launcher_conversation_get_reader()
    assert reader is not None and reader.supports_get_presentation
    callback = lambda _owner, _display: None
    linked = replace(
        _conversation_get_request(_Borrow(), "saved-orchestration", callback),
        linked_parent=ipc.NativeConversationLinkedParent("reuse", "a" * 32),
    )
    saved_turn = _conversation_get_request(_Borrow(), "saved-turn", callback)
    for request in (linked, saved_turn):
        with pytest.raises(
            ipc._ProtocolError,
            match="Conversation GET presentation request is invalid",
        ):
            reader(request)


def test_conversation_list_presentation_sidecar_preserves_owner_and_alias() -> None:
    owner, presentation = _conversation_list_sidecar()
    payload = json.dumps({
        "owner": owner, "presentation": presentation,
    }).encode()

    decoded_owner, decoded_presentation = ipc._decode_conversation_list_response(
        payload, "defaults", presentation_requested=True,
    )

    assert decoded_owner == owner
    assert decoded_presentation == presentation
    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_list_response(
            payload, "defaults", presentation_requested=False,
        )


@pytest.mark.parametrize(
    "defect", [
        "total", "revision", "row", "alias", "field_type", "signed_zero",
        "presentation_extra",
    ],
)
def test_conversation_list_presentation_sidecar_rejects_projection_drift(
    defect: str,
) -> None:
    owner, presentation = _conversation_list_sidecar()
    if defect == "total":
        presentation["total"] = True
    elif defect == "revision":
        presentation["store_revision"] += 1
    elif defect == "row":
        presentation["conversations"][0]["metadata"] = {"rank": 2}
    elif defect == "alias":
        presentation["conversations"][0]["model"] = "other/model"
    elif defect == "signed_zero":
        presentation["conversations"][0]["metadata"]["signed_zero"] = 0.0
    elif defect == "presentation_extra":
        presentation["extra"] = True
    else:
        # Python equality treats True and 1 as equal; sidecar validation must not.
        presentation["conversations"][0]["metadata"]["rank"] = True
    payload = json.dumps({
        "owner": owner, "presentation": presentation,
    }).encode()

    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_list_response(
            payload, "defaults", presentation_requested=True,
        )


def test_conversation_list_presentation_sidecar_rejects_extra_wrapper_fields() -> None:
    owner, presentation = _conversation_list_sidecar()
    payload = json.dumps({
        "owner": owner, "presentation": presentation, "extra": True,
    }).encode()

    with pytest.raises(ipc._ProtocolError, match="owner result is invalid"):
        ipc._decode_conversation_list_response(
            payload, "defaults", presentation_requested=True,
        )


def test_conversation_list_presentation_is_requested_and_delivered_after_live_reply(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    owner, presentation = _conversation_list_sidecar()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = replace(
        _conversation_list_request(borrow),
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        assert json.loads(payload)["conversation_list"] == {
            "presentation": "conversation_list",
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps({
            "owner": owner, "presentation": presentation,
        }).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "4")
    with _served_conversation_read(monkeypatch, serve) as reader:
        assert reader(request) == owner
    assert callbacks == [(owner, presentation)]


def test_conversation_list_presentation_callback_waits_for_live_guard(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    owner, presentation = _conversation_list_sidecar()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = replace(
        _conversation_list_request(borrow),
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )
    decode = ipc._decode_conversation_list_response

    def decode_and_revoke(
        payload: bytes,
        profile_id: str,
        *,
        presentation_requested: bool,
    ) -> tuple[dict[str, Any], dict[str, Any] | None]:
        result = decode(
            payload, profile_id, presentation_requested=presentation_requested,
        )
        borrow.revoked.set()
        return result

    monkeypatch.setattr(ipc, "_decode_conversation_list_response", decode_and_revoke)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps({
            "owner": owner, "presentation": presentation,
        }).encode())
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "4")
    with (
        _served_conversation_read(monkeypatch, serve) as reader,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        reader(request)
    assert callbacks == []


def test_conversation_list_callback_is_skipped_for_unsupported_peer_and_fallback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    callbacks: list[tuple[Mapping[str, Any], Mapping[str, Any]]] = []
    request = replace(
        _conversation_list_request(borrow),
        receive_presentation=lambda raw, projected: callbacks.append((raw, projected)),
    )
    owner, _ = _conversation_list_sidecar()

    def serve_raw(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        assert json.loads(payload)["conversation_list"] == {}
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(owner).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "3")
    with _served_conversation_read(monkeypatch, serve_raw) as reader:
        assert reader(request) == owner
    assert callbacks == []

    def serve_raw_with_opt_in(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == ipc._START
        assert json.loads(payload)["conversation_list"] == {
            "presentation": "conversation_list",
        }
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(owner).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "4")
    with _served_conversation_read(monkeypatch, serve_raw_with_opt_in) as reader:
        assert reader(request) == owner
    assert callbacks == []

    def serve_fallback(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, b"legacy-read-required")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "4")
    with (
        _served_conversation_read(monkeypatch, serve_fallback) as reader,
        pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead),
    ):
        reader(request)
    assert callbacks == []


@pytest.mark.parametrize(
    ("version", "linked", "recheck", "listing", "get_presentation"),
    [
        (None, False, False, False, False),
        ("1", True, False, False, False),
        ("2", True, True, False, False),
        ("3", True, True, True, False),
        ("3-list-only", False, False, True, False),
        ("4", True, True, True, False),
        ("4-list-only", False, False, True, False),
        ("5", True, True, True, True),
        ("5-list-only", False, False, True, True),
    ],
)
def test_conversation_read_negotiates_presentations_independently_of_linked_modes(
    monkeypatch: pytest.MonkeyPatch, version: str | None,
    linked: bool, recheck: bool, listing: bool, get_presentation: bool,
) -> None:
    launcher = ipc._Launcher(b"/fixture.sock", 2, "darwin:2:1:000000")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: launcher)
    if version is None:
        monkeypatch.delenv(ipc._LINKED_CONVERSATION_READ_ENV, raising=False)
    else:
        monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, version)
    reader = ipc.capture_launcher_conversation_get_reader()
    assert reader is not None
    assert reader.supports_linked_parent is linked
    assert reader.supports_linked_recheck is recheck
    assert reader.supports_list is listing
    assert reader.supports_list_presentation == (
        version in ("4", "4-list-only", "5", "5-list-only")
    )
    assert reader.supports_get_presentation is get_presentation
    if not listing:
        with pytest.raises(ipc._ProtocolError, match="list is unavailable"):
            reader(_conversation_list_request(_Borrow()))


@pytest.mark.parametrize(
    ("version", "mode", "identifier"),
    [
        ("1", "retain", "child"), ("1", "reuse", "parent"),
        ("2", "retain-for-recheck", "child"), ("2", "reuse", "parent"),
        ("2", "recheck-child", "child"), ("2", "recheck-parent", "parent"),
        ("3", "recheck-parent", "parent"),
        ("5", "recheck-parent", "parent"),
    ],
)
def test_linked_conversation_get_sends_only_the_selected_id_and_nonce(
    monkeypatch: pytest.MonkeyPatch, version: str, mode: str, identifier: str,
) -> None:
    nonce = "ab" * 16
    request = replace(
        _conversation_get_request(_Borrow(), "saved-orchestration"),
        conversation_id=identifier,
        linked_parent=ipc.NativeConversationLinkedParent(mode, nonce),
    )
    expected = {"conversation": {"id": identifier, "messages": []}}

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        assert json.loads(payload)["conversation_get"] == {
            "caller": "saved-orchestration",
            "conversation_id": identifier,
            "linked_parent": {"mode": mode, "nonce": nonce},
        }
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, version)
    with _served_conversation_read(monkeypatch, serve) as reader:
        # Capture the opt-in once with the managed Launcher endpoint.
        monkeypatch.delenv(ipc._LINKED_CONVERSATION_READ_ENV)
        assert reader(request) == expected


@pytest.mark.parametrize(
    ("caller", "identifier", "mode", "nonce"),
    [
        ("shell", "child", "retain", "a" * 32),
        ("saved-turn", "parent", "reuse", "a" * 32),
        ("saved-orchestration", "nested/path", "retain", "a" * 32),
        ("saved-orchestration", "parent", "reuse", "A" * 32),
        ("saved-orchestration", "child", "retain", "a" * 31),
        ("saved-orchestration", "child", "unknown", "a" * 32),
    ],
)
def test_linked_conversation_get_rejects_unclosed_start(
    caller: str, identifier: str, mode: str, nonce: str,
) -> None:
    request = replace(
        _conversation_get_request(_Borrow(), caller),
        conversation_id=identifier,
        linked_parent=ipc.NativeConversationLinkedParent(mode, nonce),
    )
    with pytest.raises(ipc._ProtocolError, match="linked Conversation GET inputs"):
        ipc._start_payload(request, 1)


def test_linked_conversation_get_requires_managed_launch_capture_and_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    launcher = ipc._Launcher(b"/fixture.sock", 2, "darwin:2:1:000000")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: launcher)
    monkeypatch.delenv(ipc._LINKED_CONVERSATION_READ_ENV, raising=False)
    ordinary = ipc.capture_launcher_conversation_get_reader()
    assert ordinary is not None and ordinary.supports_linked_parent is False
    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "1")
    linked = ipc.capture_launcher_conversation_get_reader()
    assert linked is not None and linked.supports_linked_parent is True
    assert linked.supports_linked_recheck is False
    request = replace(
        _conversation_get_request(_Borrow(), "saved-orchestration"),
        linked_parent=ipc.NativeConversationLinkedParent("retain", "a" * 32),
    )
    with pytest.raises(ipc._ProtocolError, match="linked Conversation GET is unavailable"):
        ordinary(request)
    recheck = replace(
        request, linked_parent=ipc.NativeConversationLinkedParent("recheck-child", "a" * 32),
    )
    with pytest.raises(ipc._ProtocolError, match="linked Conversation recheck is unavailable"):
        linked(recheck)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    assert ipc.capture_launcher_conversation_get_reader() is None


@pytest.mark.parametrize(
    ("live", "tag", "payload", "expected"),
    [
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"legacy-read-required", ipc._ProtocolError),
        (
            True, 8, b"legacy-read-required",
            ipc.NativeProviderRegistryRequiresLegacyRead,
        ),
        (True, 8, b"not-found", ipc.NativeConversationGetFailure),
        (True, 8, b"invalid", ipc.NativeConversationGetFailure),
        (True, 8, b"denied", ipc.NativeConversationGetFailure),
        (True, 8, b"internal", ipc._ProtocolError),
        (True, 10, b"", ipc._ProtocolError),
    ],
)
@pytest.mark.parametrize("listing", [False, True])
def test_conversation_read_distinguishes_authenticated_fallback_and_owner_failure(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, payload: bytes,
    expected: type[RuntimeError], listing: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, payload)
        if live and tag == 10:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "3")
    borrow = _Borrow()
    request = (
        _conversation_list_request(borrow) if listing
        else _conversation_get_request(borrow)
    )
    with (
        _served_conversation_read(monkeypatch, serve) as reader,
        pytest.raises(expected) as failure,
    ):
        reader(request)
    if isinstance(failure.value, ipc.NativeConversationGetFailure):
        assert failure.value.code == payload.decode("ascii")


@pytest.mark.parametrize(
    ("tag", "size", "payload"),
    [
        (7, 1024 * 1024 + 1, b""),
        (7, None, b'{"conversation":{"value":1e999}}'),
        (7, None, b'{"conversation":{"value":0,"value":1}}'),
        (7, None, b'{"conversation":[],"extra":true}'),
        (11, 0, b""),
    ],
)
def test_conversation_get_rejects_malformed_results_and_publication(
    monkeypatch: pytest.MonkeyPatch, tag: int, size: int | None, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        length = len(payload) if size is None else size
        peer.sendall(_HEADER.pack(tag, length) + payload)
        assert _receive(peer) == (9, b"")
        if size is None:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    message = "owner result is invalid" if size is None else "cleanup was unconfirmed"
    with (
        _served_conversation_read(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match=message),
    ):
        reader(_conversation_get_request(_Borrow()))


@pytest.mark.parametrize("tag", [ipc._PLAN, ipc._PUBLISH_CHECK])
def test_conversation_list_rejects_overflow_and_publication(
    monkeypatch: pytest.MonkeyPatch, tag: int,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        size = (1024 * 1024 + 1) if tag == ipc._PLAN else 0
        peer.sendall(_HEADER.pack(tag, size))
        assert _receive(peer) == (ipc._CANCEL, b"")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._LINKED_CONVERSATION_READ_ENV, "3")
    with (
        _served_conversation_read(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError),
    ):
        reader(_conversation_list_request(_Borrow()))


def _saved_receipt_request(
    borrow: _Borrow,
    caller: ipc.SavedTurnOrigin = "saved-turn",
    turn_id: str = "turn-1",
) -> ipc.NativeSavedReceiptRequest:
    return ipc.NativeSavedReceiptRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        caller=caller,
        turn_id=turn_id,
    )


@contextmanager
def _served_saved_receipt(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeSavedReceiptRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_saved_receipt_reader()
        assert reader is not None
        yield reader


@pytest.mark.parametrize(
    ("caller", "turn_id", "receipt"),
    [
        ("saved-turn", "", None),
        ("saved-reconcile", " ../もの \n ", {}),
        ("side-chat-turn", "child-turn", {"conversation_id": "child"}),
        ("side-chat-reconcile", "child-turn", {"conversation_id": "child"}),
        (
            "saved-turn", "\0" * ipc.SAVED_RECEIPT_MAX_ID_CHARS,
            {"extra": ["会話", {"zero": -0.0, "wide": 1 << 145}]},
        ),
    ],
)
def test_saved_receipt_preserves_raw_turn_id_and_original_owner_values(
    monkeypatch: pytest.MonkeyPatch,
    caller: ipc.SavedTurnOrigin,
    turn_id: str,
    receipt: dict[str, Any] | None,
) -> None:
    borrow = _Borrow()
    request = _saved_receipt_request(borrow, caller, turn_id)
    expected = {"receipt": receipt}
    response = json.dumps(expected, ensure_ascii=False).encode("utf-8")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert len(payload) <= 16 * 1024
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "conversation_receipt": {"caller": caller, "turn_id": turn_id},
        }
        for _ in range(2):
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, response.ljust(1024 * 1024, b" "))
        assert peer.recv(1) == b""

    with _served_saved_receipt(monkeypatch, serve) as reader:
        monkeypatch.setenv(ipc._SOCKET_ENV, "/invalidated-after-capture")
        monkeypatch.delenv(ipc._OWNER_ENV)
        actual = reader(request)
        assert actual == expected
        assert json.dumps(actual, ensure_ascii=False).encode("utf-8") == response


@pytest.mark.parametrize(
    ("caller", "turn_id"),
    [
        ("shell", "turn-1"),
        ("saved-orchestration", "turn-1"),
        ("side-chat", "turn-1"),
        ("side-chat-reconcile", "a" * (ipc.SAVED_RECEIPT_MAX_ID_CHARS + 1)),
        ("saved-turn", "a" * (ipc.SAVED_RECEIPT_MAX_ID_CHARS + 1)),
        ("saved-reconcile", 42),
    ],
)
def test_saved_receipt_rejects_open_callers_and_unbounded_inputs(
    monkeypatch: pytest.MonkeyPatch, caller: ipc.SavedReceiptCaller, turn_id: str,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert peer.recv(1) == b""

    with (
        _served_saved_receipt(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match="Saved Receipt lookup inputs are invalid"),
    ):
        reader(_saved_receipt_request(_Borrow(), caller, turn_id))


def test_saved_receipt_reader_requires_the_correct_request_type(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        reader = ipc.capture_launcher_saved_receipt_reader()
        planner = ipc.capture_launcher_provider_prepare_planner()
        assert reader is not None
        assert planner is not None
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            reader(_conversation_get_request(_Borrow()))
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            planner.plan(_saved_receipt_request(_Borrow()))


@pytest.mark.parametrize(
    ("live", "tag", "payload", "expected"),
    [
        (False, 7, b'{"receipt":null}', ipc._ProtocolError),
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"legacy-read-required", ipc._ProtocolError),
        (False, 8, b"not-found", ipc._ProtocolError),
        (True, 8, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        (True, 8, b"not-found", ipc.NativeSavedReceiptFailure),
        (True, 8, b"invalid", ipc.NativeSavedReceiptFailure),
        (True, 8, b"denied", ipc.NativeSavedReceiptFailure),
        (True, 8, b"internal", ipc._ProtocolError),
        (True, 10, b"", ipc._ProtocolError),
    ],
)
def test_saved_receipt_distinguishes_compatibility_and_owner_failure(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, payload: bytes,
    expected: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, payload)
        if (tag == 7 and not live) or (tag == 10 and live):
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_saved_receipt(monkeypatch, serve) as reader,
        pytest.raises(expected) as failure,
    ):
        reader(_saved_receipt_request(_Borrow()))
    if isinstance(failure.value, ipc.NativeSavedReceiptFailure):
        assert failure.value.code == payload.decode("ascii")


@pytest.mark.parametrize(
    ("tag", "size", "payload"),
    [
        (7, 1024 * 1024 + 1, b""),
        (7, None, b'{"receipt":{"bad_utf8":"\xff"}}'),
        (7, None, b'{"receipt":{"non_finite":1e999}}'),
        (7, None, b'{"receipt":{"duplicate":0,"duplicate":1}}'),
        (7, None, b'{"receipt":null,"extra":true}'),
        (7, None, b'{"receipt":[]}'),
        (7, None, b'{"receipt":false}'),
        (7, None, b'{"owner_result":"{}"}'),
        (11, 0, b""),
    ],
)
def test_saved_receipt_rejects_malformed_results_and_publication(
    monkeypatch: pytest.MonkeyPatch, tag: int, size: int | None, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        length = len(payload) if size is None else size
        peer.sendall(_HEADER.pack(tag, length) + payload)
        assert _receive(peer) == (9, b"")
        if size is None:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    message = "owner result is invalid" if size is None else "cleanup was unconfirmed"
    with (
        _served_saved_receipt(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match=message),
    ):
        reader(_saved_receipt_request(_Borrow()))


def _saved_turn_read_request(
    borrow: _Borrow,
    caller: ipc.SavedTurnOrigin = "saved-turn",
    turn_id: str = "turn-1",
) -> ipc.NativeSavedTurnReadRequest:
    return ipc.NativeSavedTurnReadRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        caller=caller,
        turn_id=turn_id,
    )


@contextmanager
def _served_saved_turn_read(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeSavedTurnReadRequest], dict[str, Any] | None]]:
    monkeypatch.setenv(ipc._SAVED_TURN_READ_ENV, "1")
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_saved_turn_reader()
        assert reader is not None
        yield reader


def test_saved_turn_read_capture_requires_managed_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_TURN_READ_ENV, "1")
    assert ipc.capture_launcher_saved_turn_reader() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setenv(ipc._SAVED_TURN_READ_ENV, "true")
    assert ipc.capture_launcher_saved_turn_reader() is None
    monkeypatch.delenv(ipc._SAVED_TURN_READ_ENV)
    assert ipc.capture_launcher_saved_turn_reader() is None
    monkeypatch.setenv(ipc._SAVED_TURN_READ_ENV, "1")
    reader = ipc.capture_launcher_saved_turn_reader()
    assert reader is not None
    with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
        reader(_saved_receipt_request(_Borrow()))


@pytest.mark.parametrize(
    ("caller", "turn_id", "present"),
    [
        ("saved-turn", "absent", False),
        ("saved-reconcile", "もの\x1c/🧪", True),
        ("saved-turn", "🧪" * ipc.SAVED_TURN_READ_MAX_ID_CHARS, True),
        ("side-chat-turn", "side-turn", True),
        ("side-chat-reconcile", "side-reconcile", True),
    ],
)
def test_saved_turn_read_preserves_owner_values_through_the_bounded_wire(
    monkeypatch: pytest.MonkeyPatch,
    caller: ipc.SavedTurnOrigin,
    turn_id: str,
    present: bool,
) -> None:
    borrow = _Borrow()
    expected = {
        "id": turn_id,
        "profile_id": borrow.context.profile_id,
        "extra": ["会話", {"zero": -0.0, "wide": 1 << 145}],
    } if present else None
    response = json.dumps(expected, ensure_ascii=False).encode("utf-8")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "turn_read": {"caller": caller, "turn_id": turn_id},
        }
        for _ in range(2):
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, response.ljust(1024 * 1024, b" "))
        assert peer.recv(1) == b""

    with _served_saved_turn_read(monkeypatch, serve) as reader:
        monkeypatch.delenv(ipc._SAVED_TURN_READ_ENV)
        monkeypatch.setenv(ipc._SOCKET_ENV, "/invalidated-after-capture")
        monkeypatch.delenv(ipc._OWNER_ENV)
        actual = reader(_saved_turn_read_request(borrow, caller, turn_id))
        assert actual == expected
        assert json.dumps(actual, ensure_ascii=False).encode("utf-8") == response


@pytest.mark.parametrize(
    ("caller", "turn_id"),
    [
        ("shell", "turn-1"),
        ("saved-turn", ""),
        ("saved-turn", "turn-1\x1c"),
        ("saved-reconcile", "\u3000turn-1"),
        ("saved-turn", "🧪" * (ipc.SAVED_TURN_READ_MAX_ID_CHARS + 1)),
        ("saved-reconcile", "\ud800"),
        ("saved-reconcile", 42),
    ],
)
def test_saved_turn_read_rejects_open_callers_and_invalid_identifiers(
    caller: ipc.SavedReceiptCaller, turn_id: str,
) -> None:
    with pytest.raises(ipc._ProtocolError, match="saved Turn read inputs are invalid"):
        ipc._start_payload(_saved_turn_read_request(_Borrow(), caller, turn_id), 1)


@pytest.mark.parametrize(
    ("live", "tag", "payload", "expected"),
    [
        (False, 7, b"null", ipc._ProtocolError),
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"legacy-read-required", ipc._ProtocolError),
        (False, 8, b"invalid", ipc._ProtocolError),
        (True, 8, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        (True, 8, b"not-found", ipc.NativeSavedTurnReadFailure),
        (True, 8, b"invalid", ipc.NativeSavedTurnReadFailure),
        (True, 8, b"denied", ipc.NativeSavedTurnReadFailure),
        (True, 8, b"limit-exceeded", ipc.NativeSavedTurnReadFailure),
        (True, 8, b"internal", ipc.NativeSavedTurnReadFailure),
        (True, 10, b"", ipc._ProtocolError),
    ],
)
def test_saved_turn_read_distinguishes_proven_fallback_from_failures(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, payload: bytes,
    expected: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, payload)
        if (tag == 7 and not live) or (tag == 10 and live):
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_saved_turn_read(monkeypatch, serve) as reader,
        pytest.raises(expected) as failure,
    ):
        reader(_saved_turn_read_request(_Borrow()))
    if isinstance(failure.value, ipc.NativeSavedTurnReadFailure):
        assert failure.value.code == payload.decode("ascii")


@pytest.mark.parametrize(
    ("tag", "size", "payload"),
    [
        (7, 1024 * 1024 + 1, b""),
        (7, None, b'[]'),
        (7, None, b'{"turn":null}'),
        (7, None, b'{"id":"other","profile_id":"defaults"}'),
        (7, None, b'{"id":"turn-1","profile_id":"other"}'),
        (7, None, b'{"id":"turn-1","profile_id":"defaults","extra":1e999}'),
        (7, None, b'{"id":"turn-1","id":"turn-1","profile_id":"defaults"}'),
        (11, 0, b""),
    ],
)
def test_saved_turn_read_rejects_malformed_results_and_publication(
    monkeypatch: pytest.MonkeyPatch, tag: int, size: int | None, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        length = len(payload) if size is None else size
        peer.sendall(_HEADER.pack(tag, length) + payload)
        assert _receive(peer) == (9, b"")
        if size is None:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    message = "owner result is invalid" if size is None else "cleanup was unconfirmed"
    with (
        _served_saved_turn_read(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match=message),
    ):
        reader(_saved_turn_read_request(_Borrow()))


def _saved_orchestration_request(
    borrow: _Borrow, step_input: Mapping[str, Any],
) -> ipc.NativeSavedOrchestrationRequest:
    return ipc.NativeSavedOrchestrationRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        input=step_input,
    )


@contextmanager
def _served_saved_orchestration(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
    *, caller: ipc.SavedOrchestrationCaller = "saved-turn",
) -> Iterator[Callable[[ipc.NativeSavedOrchestrationRequest], Mapping[str, Any]]]:
    marker, value, capture = _SAVED_ORCHESTRATION_CAPTURES[caller]
    monkeypatch.setenv(marker, value)
    with _served(monkeypatch, serve):
        step = capture()
        assert step is not None
        yield step


_ORCHESTRATION_MANIFEST = "sha256:" + "a" * 64
_SAVED_ORCHESTRATION_CAPTURES = {
    "saved-turn": (
        ipc._SAVED_ORCHESTRATION_ENV, "1", ipc.capture_launcher_saved_orchestration_step,
    ),
    "calendar": (
        ipc._CALENDAR_SAVED_ORCHESTRATION_ENV, _ORCHESTRATION_MANIFEST,
        ipc.capture_launcher_calendar_saved_orchestration_step,
    ),
    "calendar-manual": (
        ipc._CALENDAR_MANUAL_SAVED_ORCHESTRATION_ENV, _ORCHESTRATION_MANIFEST,
        ipc.capture_launcher_manual_calendar_saved_orchestration_step,
    ),
    "calendar-status": (
        ipc._CALENDAR_STATUS_SAVED_ORCHESTRATION_ENV, _ORCHESTRATION_MANIFEST,
        ipc.capture_launcher_calendar_status_saved_orchestration_step,
    ),
}


@contextmanager
def _served_ai_routing(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
    *, stream_result: bool = False,
) -> Iterator[Callable[[ipc.NativeAiRoutingRequest], Mapping[str, Any]]]:
    if stream_result:
        monkeypatch.setenv(ipc._AI_STREAM_RESULT_ENV, "1")
        capture = ipc.capture_launcher_ai_stream_result_normalizer
    else:
        monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
        capture = ipc.capture_launcher_ai_routing_evaluator
    with _served(monkeypatch, serve):
        evaluate = capture()
        assert evaluate is not None
        yield evaluate


def _ai_routing_request(
    borrow: _Borrow, role: ipc.ModelResolveRole = "generate",
    payload: Mapping[str, Any] | None = None,
) -> ipc.NativeAiRoutingRequest:
    return ipc.NativeAiRoutingRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        role=role,
        input=payload if payload is not None else {"decision_time": 100.25},
    )


def _ai_stream_request(borrow: _Borrow) -> ipc.NativeAiRoutingRequest:
    return replace(_ai_routing_request(borrow, "stream", {
        "request_id": " stream.fixture ",
        "provider_attempt": 2,
        "value": {"events": [{"type": "finish", "usage": {"cost": 6.5}}]},
    }), stream_result=True)


_STREAM_RESULT = {"events": [{
    "request_id": "stream.fixture", "sequence": 0, "type": "finish",
    "delta": None, "tool_intent": None, "usage": {"cost": 6.5},
    "finish_reason": None, "error_code": None, "provider_attempt": 2,
}]}


def _ai_gateway_result_fixture(
    role: ipc.ModelResolveRole,
) -> tuple[ipc.NativeAiRoutingRequest, dict[str, Any]]:
    candidate = {
        "model_id": "模型", "provider_instance_id": "provider.fixture",
        "catalog_provider_instance_id": "catalog.fixture", "catalog_revision": "r1",
    }
    value = {"output": ["例", 2**70, 0.125, -0.0], "finish_reason": "stop"}
    payload = {
        "role": role, "value": value, "request_id": "request.fixture",
        "candidate": candidate,
    }
    result = {
        "status": "ok", "request_id": payload["request_id"],
        "model_id": candidate["model_id"], "provider_instance_id": "provider.fixture",
        **value, "tool_intents": [],
    }
    if role == "stream":
        additions = {
            "tool_intents": [],
            "events": [{"type": "finish", "finish_reason": "stop"}],
            "attempts": [{"attempt": 1, "error_code": "unavailable"}],
        }
        payload.update(additions)
        result.update(additions, delivery_mode="buffered")
    else:
        result.update(
            candidate, pricing_revision="r1", usage={},
            usage_provenance="provider_reported",
        )
    return replace(
        _ai_routing_request(_Borrow(), role, payload), gateway_result=True,
    ), result


@pytest.mark.parametrize(
    ("role", "reviewer"), [("generate", False), ("stream", False), ("generate", True)],
    ids=["saved-generate", "saved-stream", "reviewer-generate"],
)
def test_ai_gateway_result_uses_its_own_route_and_preserves_lossless_json(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole, reviewer: bool,
) -> None:
    borrow, result = _ai_gateway_result_fixture(role)
    capture_saved = ipc.capture_launcher_ai_gateway_result_projector
    capture_reviewer = (
        ipc.capture_launcher_ai_gateway_reviewer_generate_result_projector
    )
    if reviewer:
        selector = "reviewer_generate_result"
        marker = ipc._AI_GATEWAY_REVIEWER_GENERATE_RESULT_ENV
        other_marker = ipc._AI_GATEWAY_RESULT_ENV
        capture, capture_other = capture_reviewer, capture_saved
        borrow = replace(borrow, gateway_result=False, reviewer_generate_result=True)
    else:
        selector = "gateway_result"
        marker = ipc._AI_GATEWAY_RESULT_ENV
        other_marker = ipc._AI_GATEWAY_REVIEWER_GENERATE_RESULT_ENV
        capture, capture_other = capture_saved, capture_reviewer
    expected_input = json.dumps(
        dict(borrow.input), ensure_ascii=False, separators=(",", ":"),
    ).encode("utf-8")

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        assert json.loads(body)["ai_route"] == {
            "role": role, "input_bytes": len(expected_input), selector: True,
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(result, ensure_ascii=False).encode("utf-8"))
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
    monkeypatch.delenv(marker, raising=False)
    monkeypatch.setenv(other_marker, "1")
    with _served(monkeypatch, serve):
        assert capture() is None
        other = capture_other()
        assert other is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            other(borrow)
        route = ipc.capture_launcher_ai_routing_evaluator()
        assert route is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            route(borrow)
        monkeypatch.setenv(marker, "1")
        project = capture()
        assert project is not None
        for invalid in (
            replace(borrow, role="quote-generate"),
            replace(borrow, stream_result=True),
            replace(borrow, usage_cost=True),
            replace(borrow, tool_intents=True),
            replace(borrow, pipeline="prepare"),
            replace(borrow, reviewer_quote_result=True),
            replace(borrow, input={**borrow.input, "role": "quote-stream"}),
            replace(borrow, input={**borrow.input, "execute": True}),
        ):
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                project(invalid)
        if reviewer:
            for invalid in (
                replace(borrow, gateway_result=True),
                replace(borrow, gateway_policy=True),
                replace(
                    borrow, role="stream", input={**borrow.input, "role": "stream"},
                ),
            ):
                with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                    project(invalid)
        for value in ({1: "json key"}, ("tuple",), "x" * ipc._AI_ROUTING_LIMIT):
            with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
                project(replace(borrow, input={**borrow.input, "value": value}))
        projected = project(borrow)
        assert projected == result
        assert projected["output"][-1].hex() == "-0x0.0p+0"


@pytest.mark.parametrize("terminal", [
    "inapplicable", "legacy-read-required", "denied", "unavailable", "malformed",
])
def test_ai_gateway_result_preserves_the_terminal_frame(
    monkeypatch: pytest.MonkeyPatch, terminal: str,
) -> None:
    borrow, result = _ai_gateway_result_fixture("generate")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if terminal == "inapplicable":
            _send(peer, ipc._INAPPLICABLE)
        else:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
            if terminal == "malformed":
                malformed = json.dumps({**result, "executes": True}).encode()
                _send(peer, ipc._PLAN, malformed)
            else:
                _send(peer, ipc._FAILURE, terminal.encode())
        assert peer.recv(1) == b""

    failures = {
        "inapplicable": ipc.NativeProviderPrepareUnavailable,
        "legacy-read-required": ipc.NativeProviderRegistryRequiresLegacyRead,
        "malformed": ipc._ProtocolError,
    }
    monkeypatch.setenv(ipc._AI_GATEWAY_RESULT_ENV, "1")
    with _served(monkeypatch, serve):
        project = ipc.capture_launcher_ai_gateway_result_projector()
        assert project is not None
        with pytest.raises(failures.get(terminal, ipc.NativeAiRoutingFailure)) as error:
            project(borrow)
        if isinstance(error.value, ipc.NativeAiRoutingFailure):
            assert error.value.code == terminal


@pytest.mark.parametrize(
    ("role", "reviewer"),
    [("quote-generate", False), ("quote-stream", False), ("quote-generate", True)],
    ids=["saved-buffered", "saved-stream", "reviewer-buffered"],
)
def test_ai_quote_result_requires_its_own_marker_and_preserves_route(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole, reviewer: bool,
) -> None:
    identity = {
        "model_id": "模型", "provider_instance_id": "provider.fixture",
        "catalog_provider_instance_id": "", "catalog_revision": "catalog1",
        "pricing_revision": "provider1",
    }
    value = {
        **identity, "pricing": {"input": 0.00001, "output": "2E-5", "currency": "USD"},
    }
    route = {
        **identity,
        "pricing": {
            "input": "0.00001", "output": "0.00002", "currency": "USD",
            "unit": "usd_per_token",
        },
    }
    result = {**route, "route_binding": route}
    borrow = replace(
        _ai_routing_request(_Borrow(), role, {"role": role, "value": value}),
        gateway_result=not reviewer, reviewer_quote_result=reviewer,
    )
    expected = json.dumps(
        borrow.input, ensure_ascii=False, separators=(",", ":"), allow_nan=False,
    ).encode()
    capture_saved = ipc.capture_launcher_ai_gateway_quote_result_projector
    capture_reviewer = ipc.capture_launcher_ai_gateway_reviewer_quote_result_projector
    if reviewer:
        selector = "reviewer_quote_result"
        marker = ipc._AI_GATEWAY_REVIEWER_QUOTE_RESULT_ENV
        other_marker = ipc._AI_GATEWAY_QUOTE_RESULT_ENV
        capture, capture_other = capture_reviewer, capture_saved
    else:
        selector = "gateway_result"
        marker = ipc._AI_GATEWAY_QUOTE_RESULT_ENV
        other_marker = ipc._AI_GATEWAY_REVIEWER_QUOTE_RESULT_ENV
        capture, capture_other = capture_saved, capture_reviewer

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        assert json.loads(body)["ai_route"] == {
            "role": role, "input_bytes": len(expected), selector: True,
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(result).encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._AI_GATEWAY_RESULT_ENV, "1")
    monkeypatch.delenv(marker, raising=False)
    monkeypatch.setenv(other_marker, "1")
    with _served(monkeypatch, serve):
        assert capture() is None
        other = capture_other()
        assert other is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            other(borrow)
        generate_result = ipc.capture_launcher_ai_gateway_result_projector()
        assert generate_result is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            generate_result(borrow)
        monkeypatch.setenv(marker, "1")
        quote_result = capture()
        assert quote_result is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            quote_result(_ai_gateway_result_fixture("generate")[0])
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            quote_result(replace(borrow, input={
                "role": role, "value": {**value, "credential_handle": "opaque:test"},
            }))
        if reviewer:
            for invalid in (
                replace(borrow, gateway_result=True),
                replace(borrow, gateway_policy=True),
                replace(
                    borrow, role="quote-stream",
                    input={**borrow.input, "role": "quote-stream"},
                ),
            ):
                with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                    quote_result(invalid)
        assert quote_result(borrow) == result

    for changed in (
        {**result, "ready": True},
        {**result, "pricing_revision": "another-provider"},
        {**result, "route_binding": {**route, "pricing_revision": "another-provider"}},
    ):
        with pytest.raises(ipc._ProtocolError, match="Gateway result"):
            ipc._decode_ai_gateway_result(json.dumps(changed).encode(), borrow)


def _ai_gateway_policy_fixture(
    role: ipc.ModelResolveRole, phase: str,
) -> tuple[ipc.NativeAiRoutingRequest, dict[str, Any]]:
    if phase == "model-profile":
        parameters = {"ordered": ["例", 2**100, -0.0, 1.25, True, None]}
        payload = {
            "phase": phase, "identifier": "alias", "resolved_profile_id": "saved",
            "model_id": "模型", "profile_requirements": {"minimum_context": 256},
            "request_requirements": {}, "profile_parameters": parameters,
            "request_parameters": {},
        }
        result = {
            "model_profile_id": "saved",
            "requirements": {"minimum_context": 256, "preferred_model_id": "模型"},
            "parameters": parameters,
        }
    else:
        payload = {"phase": phase, "requirements": {"maximum_cost": -0.0}}
        result = {
            "modalities": ["image", "text"], "capabilities": [], "tool_calling": True,
            "thinking": False, "minimum_context": 2**80, "request_surface": "chat",
            "data_residency": None, "maximum_cost": -0.0, "preferred_model_id": "模型",
            "preferred_provider_id": None, "preferred_provider_instance_id": None,
            "health_max_age": 60.0,
        }
    return replace(
        _ai_routing_request(_Borrow(), role, payload), gateway_policy=True,
    ), result


@pytest.mark.parametrize(
    "role", ["generate", "stream", "quote-generate", "quote-stream"],
)
@pytest.mark.parametrize("phase", ["model-profile", "route-requirement"])
def test_ai_gateway_policy_preserves_phase_role_and_lossless_json(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole, phase: str,
) -> None:
    borrow, result = _ai_gateway_policy_fixture(role, phase)

    def encode(value: Mapping[str, Any]) -> bytes:
        return json.dumps(
            dict(value), ensure_ascii=False, separators=(",", ":"),
        ).encode("utf-8")

    expected_input = encode(borrow.input)

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        assert json.loads(body)["ai_route"] == {
            "role": role, "input_bytes": len(expected_input), "gateway_policy": True,
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, encode(result))
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
    monkeypatch.setenv(ipc._AI_GATEWAY_RESULT_ENV, "1")
    monkeypatch.delenv(ipc._AI_GATEWAY_POLICY_ENV, raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_ai_gateway_policy_projector() is None
        for capture in (
            ipc.capture_launcher_ai_routing_evaluator,
            ipc.capture_launcher_ai_gateway_result_projector,
        ):
            unrelated_probe = capture()
            assert unrelated_probe is not None
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                unrelated_probe(borrow)
        monkeypatch.setenv(ipc._AI_GATEWAY_POLICY_ENV, "1")
        project = ipc.capture_launcher_ai_gateway_policy_projector()
        assert project is not None
        for invalid in (
            replace(borrow, role="route-quote"),
            replace(borrow, stream_result=True),
            replace(borrow, usage_cost=True),
            replace(borrow, tool_intents=True),
            replace(borrow, pipeline="prepare"),
            replace(borrow, gateway_result=True),
            replace(borrow, input={**borrow.input, "role": role}),
            replace(borrow, input={**borrow.input, "phase": "custom"}),
        ):
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                project(invalid)
        field = "profile_parameters" if phase == "model-profile" else "requirements"
        for unsupported in (
            {1: "json key"}, ("tuple",), float("nan"), "\ud800",
            "x" * ipc._AI_ROUTING_LIMIT,
        ):
            with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
                project(replace(borrow, input={**borrow.input, field: unsupported}))
        projected = project(borrow)
        assert encode(projected) == encode(result)
        number = (
            projected["parameters"]["ordered"][2]
            if phase == "model-profile"
            else projected["maximum_cost"]
        )
        assert number.hex() == "-0x0.0p+0"


@pytest.mark.parametrize(("terminal", "failure_type"), [
    ("inapplicable", ipc.NativeProviderPrepareUnavailable),
    ("legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
    ("invalid", ipc.NativeAiRoutingFailure),
    ("denied", ipc.NativeAiRoutingFailure),
    ("unavailable", ipc.NativeAiRoutingFailure),
    ("malformed", ipc._ProtocolError),
])
def test_ai_gateway_policy_preserves_terminal_or_declines(
    monkeypatch: pytest.MonkeyPatch, terminal: str, failure_type: type[Exception],
) -> None:
    borrow, result = _ai_gateway_policy_fixture("quote-stream", "route-requirement")

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if terminal == "inapplicable":
            _send(peer, ipc._INAPPLICABLE)
        else:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
            if terminal == "malformed":
                _send(peer, ipc._PLAN, json.dumps({**result, "thinking": 1}).encode())
            else:
                _send(peer, ipc._FAILURE, terminal.encode())
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._AI_GATEWAY_POLICY_ENV, "1")
    with _served(monkeypatch, serve):
        project = ipc.capture_launcher_ai_gateway_policy_projector()
        assert project is not None
        with pytest.raises(failure_type) as error:
            project(borrow)
        if isinstance(error.value, ipc.NativeAiRoutingFailure):
            assert error.value.code == terminal


def test_ai_stream_result_uses_its_own_opt_in_and_preserves_signed_input(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _ai_stream_request(_Borrow())
    expected_input = json.dumps(dict(borrow.input), separators=(",", ":")).encode()

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        start = json.loads(body)
        assert start.pop("ai_route") == {
            "role": "stream", "input_bytes": len(expected_input), "stream_result": True,
        }
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(_STREAM_RESULT).encode())
        assert peer.recv(1) == b""

    monkeypatch.delenv(ipc._AI_ROUTING_ENV, raising=False)
    with _served_ai_routing(monkeypatch, serve, stream_result=True) as normalize:
        assert ipc.capture_launcher_ai_routing_evaluator() is None
        monkeypatch.delenv(ipc._AI_STREAM_RESULT_ENV)
        monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
        assert ipc.capture_launcher_ai_stream_result_normalizer() is None
        evaluate = ipc.capture_launcher_ai_routing_evaluator()
        assert evaluate is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            evaluate(borrow)
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            normalize(replace(borrow, role="generate"))
        assert normalize(borrow) == _STREAM_RESULT


@pytest.mark.parametrize("role", ["quote-generate", "quote-stream", "generate", "stream"])
def test_ai_routing_contract_preserves_signed_input_and_finite_result(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole,
) -> None:
    borrow = _Borrow()
    payload = {"models": [{"model_id": "模型", "input_cost": 0.25}], "decision_time": 6.5}
    expected_input = (
        '{"models":[{"model_id":"模型","input_cost":0.25}],"decision_time":6.5}'.encode()
    )
    candidate = {"model_id": "模型", "input_cost": 0.25}
    expected = {
        "selected": candidate, "candidates": [candidate], "excluded": [],
        "deterministic": True,
    }

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        start = json.loads(body)
        assert start.pop("ai_route") == {"role": role, "input_bytes": len(expected_input)}
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
        }
        assert start["runtime_instance"] == borrow.runtime_instance
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        for _ in range(2):
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    with _served_ai_routing(monkeypatch, serve) as evaluate:
        monkeypatch.delenv(ipc._AI_ROUTING_ENV)
        assert ipc.capture_launcher_ai_routing_evaluator() is None
        assert evaluate(_ai_routing_request(borrow, role, payload)) == expected


@pytest.mark.parametrize("role", ["generate", "stream"])
def test_ai_tool_intents_preserves_the_signed_payload_and_inert_result(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole,
) -> None:
    from ecosystem.rumi_ai_tool_bridge_pack.runtime.bridge import (
        create_tool_intent_operation,
    )

    signed_input = {
        "request_id": "\u3000request.fixture\t",
        "intents": [
            {
                "id": "提供者の識別子",
                "function": {
                    "name": " \ttool.fixture:render ",
                    "arguments": '{"label":"例","integer":1208925819614629174706176}',
                },
                "approved": True,
                "authority_granted": True,
                "executes": True,
            },
            {"name": "fixture.other", "arguments": {"approved": True}},
        ],
    }
    request = replace(_ai_routing_request(_Borrow(), role, signed_input), tool_intents=True)
    expected_input = json.dumps(signed_input, ensure_ascii=False, separators=(",", ":"))
    expected_input = expected_input.encode()
    expected = create_tool_intent_operation(None)("normalize", signed_input)

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        start = json.loads(body)
        assert start.pop("ai_route") == {
            "role": role, "input_bytes": len(expected_input), "tool_intents": True,
        }
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    for env in (
        ipc._AI_ROUTING_ENV, ipc._AI_STREAM_RESULT_ENV,
        ipc._AI_USAGE_COST_ENV, ipc._AI_TOOL_INTENTS_ENV,
    ):
        monkeypatch.delenv(env, raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_ai_tool_intents_normalizer() is None
        monkeypatch.setenv(ipc._AI_TOOL_INTENTS_ENV, "1")
        normalize = ipc.capture_launcher_ai_tool_intents_normalizer()
        assert normalize is not None
        assert ipc.capture_launcher_ai_routing_evaluator() is None
        assert ipc.capture_launcher_ai_stream_result_normalizer() is None
        assert ipc.capture_launcher_ai_usage_cost_calculator() is None
        for invalid in (
            replace(request, stream_result=True),
            replace(request, usage_cost=True),
            replace(request, role="quote-stream"),
            replace(request, tool_intents=False),
            replace(request, input={"intents": []}),
        ):
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                normalize(invalid)
        result = normalize(request)
    assert result == expected
    for intent in result["intents"]:
        assert intent["authority_granted"] is False
        assert intent["approved"] is False
        assert intent["approval_status"] == "unrequested"
        assert intent["executes"] is False


@pytest.mark.parametrize(
    "replace_fields",
    [
        {"authority_granted": True},
        {"approved": 0},
        {"approved": True},
        {"approval_status": "approved"},
        {"executes": True},
        {"request_id": "another.request"},
        {"intent_id": 1},
        {"operation": []},
        {"arguments": []},
        {"unexpected": False},
    ],
)
def test_ai_tool_intents_result_rejects_authority_and_invalid_fields(
    replace_fields: Mapping[str, Any],
) -> None:
    signed_input = {"request_id": "request", "intents": [{"name": "fixture"}]}
    request = replace(
        _ai_routing_request(_Borrow(), "generate", signed_input), tool_intents=True,
    )
    inert = {
        "intent_id": "request:tool:0", "request_id": "request", "operation": "fixture",
        "arguments": {}, "authority_granted": False, "approved": False,
        "approval_status": "unrequested", "executes": False,
    }
    result = {"intents": [{**inert, **replace_fields}]}
    with pytest.raises(ipc._ProtocolError, match="tool intent normalization"):
        ipc._decode_ai_tool_intents(json.dumps(result).encode(), request)


@pytest.mark.parametrize("stream_result", [False, True], ids=["routing", "normalizer"])
@pytest.mark.parametrize(
    ("phase", "tag", "payload", "expected"),
    [
        ("start", 10, b"", ipc.NativeProviderPrepareUnavailable),
        ("start", 8, b"legacy-read-required", ipc._ProtocolError),
        ("body", 8, b"legacy-read-required", ipc._ProtocolError),
        ("start", 8, b"denied", ipc.NativeAiRoutingFailure),
        ("start", 8, b"unavailable", ipc.NativeAiRoutingFailure),
        ("live", 8, b"legacy-read-required", ipc.NativeProviderRegistryRequiresLegacyRead),
        ("live", 8, b"invalid", ipc.NativeAiRoutingFailure),
        ("live", 8, b"denied", ipc.NativeAiRoutingFailure),
        ("live", 8, b"unavailable", ipc.NativeAiRoutingFailure),
        ("live", 8, b"limit-exceeded", ipc.NativeAiRoutingFailure),
        ("live", 7, b"{}", ipc._ProtocolError),
        ("live", 7, b'{"selected":null,"selected":false}', ipc._ProtocolError),
    ],
)
def test_ai_routing_accepts_only_preflight_inapplicability_and_live_decline(
    monkeypatch: pytest.MonkeyPatch, phase: str, tag: int, payload: bytes,
    expected: type[RuntimeError], stream_result: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if phase != "start":
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        if phase == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, tag, payload)
        assert peer.recv(1) == b""

    with (
        _served_ai_routing(monkeypatch, serve, stream_result=stream_result) as evaluate,
        pytest.raises(expected) as failure,
    ):
        borrow = _Borrow()
        evaluate(_ai_stream_request(borrow) if stream_result else _ai_routing_request(borrow))
    if isinstance(failure.value, ipc.NativeAiRoutingFailure):
        assert failure.value.code == payload.decode()


@pytest.mark.parametrize("stream_result", [False, True], ids=["routing", "normalizer"])
def test_ai_routing_declines_unrepresentable_input_before_connection(
    monkeypatch: pytest.MonkeyPatch, stream_result: bool,
) -> None:
    if stream_result:
        monkeypatch.setenv(ipc._AI_STREAM_RESULT_ENV, "1")
        capture = ipc.capture_launcher_ai_stream_result_normalizer
    else:
        monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
        capture = ipc.capture_launcher_ai_routing_evaluator
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setattr(ipc.os, "getppid", os.getpid)
    evaluate = capture()
    assert evaluate is not None
    fixture = _Borrow()
    borrow = _ai_stream_request(fixture) if stream_result else _ai_routing_request(fixture)
    with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
        evaluate(replace(borrow, input={**borrow.input, "large": "x" * (1024 * 1024)}))
    with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
        evaluate(replace(borrow, input={**borrow.input, "float": math.inf}))


@pytest.mark.parametrize("stream_result", [False, True], ids=["routing", "normalizer"])
def test_ai_routing_rejects_reply_after_live_revocation(
    monkeypatch: pytest.MonkeyPatch, stream_result: bool,
) -> None:
    borrow = _Borrow()
    receive = ipc._Exchange.receive

    def receive_and_revoke(
        exchange: ipc._Exchange, wait_seconds: Callable[[], float],
    ) -> tuple[int, bytes]:
        frame = receive(exchange, wait_seconds)
        if frame[0] == ipc._PLAN:
            borrow.revoked.set()
        return frame

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        result = b'{"selected":null,"candidates":[],"excluded":[],"deterministic":true}'
        _send(peer, ipc._PLAN, json.dumps(_STREAM_RESULT).encode() if stream_result else result)
        assert peer.recv(1) == b""

    monkeypatch.setattr(ipc._Exchange, "receive", receive_and_revoke)
    with (
        _served_ai_routing(monkeypatch, serve, stream_result=stream_result) as evaluate,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        evaluate(_ai_stream_request(borrow) if stream_result else _ai_routing_request(borrow))


def test_saved_orchestration_capture_requires_managed_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_ORCHESTRATION_ENV, "1")
    assert ipc.capture_launcher_saved_orchestration_step() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setenv(ipc._SAVED_ORCHESTRATION_ENV, "true")
    assert ipc.capture_launcher_saved_orchestration_step() is None
    monkeypatch.delenv(ipc._SAVED_ORCHESTRATION_ENV)
    assert ipc.capture_launcher_saved_orchestration_step() is None
    monkeypatch.setenv(ipc._SAVED_ORCHESTRATION_ENV, "1")
    assert ipc.capture_launcher_saved_orchestration_step() is not None


@pytest.mark.parametrize("caller", ["calendar", "calendar-manual", "calendar-status"])
def test_calendar_saved_orchestration_capture_requires_its_manifest_and_socket(
    monkeypatch: pytest.MonkeyPatch, caller: ipc.CalendarSavedCaller,
) -> None:
    marker, manifest, capture = _SAVED_ORCHESTRATION_CAPTURES[caller]
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    monkeypatch.setenv(marker, manifest)
    assert capture() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    for sibling_marker, sibling_value, _ in _SAVED_ORCHESTRATION_CAPTURES.values():
        if sibling_marker != marker:
            monkeypatch.setenv(sibling_marker, sibling_value)
    monkeypatch.delenv(marker)
    assert capture() is None
    monkeypatch.setenv(marker, "1")
    assert capture() is None
    monkeypatch.setenv(marker, manifest)
    assert capture() is not None


def test_saved_orchestration_capture_rejects_other_callers_before_connection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    def unexpected_invocation(*args: Any, **kwargs: Any) -> None:
        pytest.fail("a different caller reached the Launcher transport")

    monkeypatch.setattr(ipc, "_invoke", unexpected_invocation)
    request = _saved_orchestration_request(_Borrow(), {"request": {}})
    for caller, (marker, value, capture) in _SAVED_ORCHESTRATION_CAPTURES.items():
        monkeypatch.setenv(marker, value)
        step = capture()
        assert step is not None
        for other in _SAVED_ORCHESTRATION_CAPTURES:
            if caller != other:
                with pytest.raises(ipc._ProtocolError, match="caller differs from capture"):
                    step(replace(request, caller=other))


@pytest.mark.parametrize(
    ("at_limit", "caller", "bound"),
    [
        (False, "saved-turn", False), (True, "saved-turn", False),
        (False, "calendar", False), (False, "calendar", True),
        (False, "calendar-manual", True), (False, "calendar-status", True),
    ],
)
def test_saved_orchestration_sends_canonical_bytes_only_after_readiness(
    monkeypatch: pytest.MonkeyPatch, at_limit: bool, caller: ipc.SavedOrchestrationCaller,
    bound: bool,
) -> None:
    borrow = _Borrow()
    source = ipc.NativeCalendarSourceBinding(
        "job/day:1", "calendar:turn", "sha256:" + "a" * 64,
    ) if bound else None
    limit = 4 * 1024 * 1024
    if at_limit:
        fill = "x" * (limit - len(b'{"request":{"content":""}}'))
        step_input = {"request": {"content": fill}}
        expected_input = b'{"request":{"content":"' + fill.encode() + b'"}}'
        assert len(expected_input) == limit
        result = {"output": "y" * (limit - len(b'{"output":""}'))}
        response = b'{"output":"' + result["output"].encode() + b'"}'
        assert len(response) == limit
    else:
        step_input = {"state": {"z": "最後", "a": True}, "outcome": {"first": "\n"}}
        expected_input = (
            '{"outcome":{"first":"\\n"},"state":{"a":true,"z":"最後"}}'.encode()
        )
        result = {"output": {"done": True}}
        response = b'{"output":{"done":true}}'

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        descriptor: dict[str, Any] = {"input_bytes": len(expected_input)}
        if caller != "saved-turn":
            descriptor["caller"] = caller
        if source is not None:
            descriptor["calendar_source"] = vars(source)
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "saved_orchestration": descriptor,
        }
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        _send(peer, 14)
        assert _receive(peer) == (15, expected_input)
        for _ in range(2):
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, response)
        assert peer.recv(1) == b""

    with _served_saved_orchestration(monkeypatch, serve, caller=caller) as step:
        marker, _, _ = _SAVED_ORCHESTRATION_CAPTURES[caller]
        monkeypatch.delenv(marker)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        request = replace(
            _saved_orchestration_request(borrow, step_input), caller=caller,
            calendar_source=source,
        )
        assert step(request) == result


@pytest.mark.parametrize(
    ("caller", "changes"),
    [
        ("saved-turn", {}),
        ("calendar", {"key": "../job"}),
        ("calendar", {"key": "x" * 257}),
        ("calendar-manual", {"turn_id": "turn/path"}),
        ("calendar-status", {"source_digest": "sha256:" + "A" * 64}),
    ],
)
def test_saved_orchestration_rejects_invalid_calendar_source(
    caller: ipc.SavedOrchestrationCaller, changes: dict[str, str],
) -> None:
    source = ipc.NativeCalendarSourceBinding("job", "turn", "sha256:" + "a" * 64)
    request = replace(
        _saved_orchestration_request(_Borrow(), {"request": {}}),
        caller=caller, calendar_source=replace(source, **changes),
    )
    with pytest.raises(ipc._ProtocolError, match="Calendar source is invalid"):
        ipc._start_payload(request, 1, body_input_bytes=14)


@pytest.mark.parametrize(
    "step_input", [{"request": {}, "state": {}}, {"request": {"value": 0.5}}],
)
def test_saved_orchestration_rejects_invalid_input_before_start(
    monkeypatch: pytest.MonkeyPatch, step_input: Mapping[str, Any],
) -> None:
    _reject_saved_orchestration_input(monkeypatch, step_input)


def test_saved_orchestration_rejects_input_over_four_mib(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    limit = 4 * 1024 * 1024
    fill = "x" * (limit - len(b'{"request":{"content":""}}') + 1)
    _reject_saved_orchestration_input(monkeypatch, {"request": {"content": fill}})


def test_saved_message_assembly_uses_the_guarded_saved_step_channel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    payload = {"messages": {"conversation": {"messages": []}, "system_prompt": None}}
    body = b'{"messages":{"conversation":{"messages":[]},"system_prompt":null}}'

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        assert tag == 1
        assert json.loads(start)["saved_orchestration"] == {"input_bytes": len(body)}
        _send(peer, 14)
        assert _receive(peer) == (15, body)
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        _send(peer, 7, b'{"messages":[]}')
        assert peer.recv(1) == b""

    with _served_saved_orchestration(monkeypatch, serve) as step:
        assert step(_saved_orchestration_request(_Borrow(), payload)) == {"messages": []}


def test_saved_message_assembly_refuses_calendar_and_oversized_inputs() -> None:
    payload = {"messages": {"conversation": {"messages": []}, "system_prompt": None}}
    request = _saved_orchestration_request(_Borrow(), payload)
    with pytest.raises(ipc._ProtocolError, match="Saved Orchestration input is invalid"):
        ipc._saved_orchestration_input(replace(request, caller="calendar"))

    payload["messages"]["conversation"]["content"] = "x" * (512 * 1024)
    with pytest.raises(ipc.NativeSavedOrchestrationFailure) as failure:
        ipc._saved_orchestration_input(request)
    assert failure.value.code == "limit-exceeded"


def _reject_saved_orchestration_input(
    monkeypatch: pytest.MonkeyPatch, step_input: Mapping[str, Any],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert peer.recv(1) == b""

    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(ipc._ProtocolError, match="Saved Orchestration input is invalid"),
    ):
        step(_saved_orchestration_request(_Borrow(), step_input))


@pytest.mark.parametrize(
    ("body_sent", "tag", "payload", "expected"),
    [
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"denied", ipc.NativeSavedOrchestrationFailure),
        (True, 8, b"limit-exceeded", ipc.NativeSavedOrchestrationFailure),
    ],
)
def test_saved_orchestration_distinguishes_typed_failure_from_inapplicability(
    monkeypatch: pytest.MonkeyPatch, body_sent: bool, tag: int, payload: bytes,
    expected: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if body_sent:
            _send(peer, 14)
            assert _receive(peer) == (15, b'{"request":{}}')
        _send(peer, tag, payload)
        assert peer.recv(1) == b""

    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(expected) as failure,
    ):
        step(_saved_orchestration_request(_Borrow(), {"request": {}}))
    if isinstance(failure.value, ipc.NativeSavedOrchestrationFailure):
        assert failure.value.code == payload.decode("ascii")


def test_saved_orchestration_inapplicable_rechecks_the_guard(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    borrow = _Borrow()
    receive = ipc._Exchange.receive

    def receive_and_revoke(
        exchange: ipc._Exchange, wait_seconds: Callable[[], float],
    ) -> tuple[int, bytes]:
        frame = receive(exchange, wait_seconds)
        if frame == (10, b""):
            borrow.revoked.set()
        return frame

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 10)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    monkeypatch.setattr(ipc._Exchange, "receive", receive_and_revoke)
    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        step(_saved_orchestration_request(borrow, {"request": {}}))


@pytest.mark.parametrize("tag", [ipc._BODY_READY, ipc._CHECK])
def test_saved_orchestration_guards_reply_before_its_first_byte(
    monkeypatch: pytest.MonkeyPatch, tag: int,
) -> None:
    borrow = _Borrow()
    receive = ipc._Exchange.receive

    def receive_and_revoke(
        exchange: ipc._Exchange, wait_seconds: Callable[[], float],
    ) -> tuple[int, bytes]:
        frame = receive(exchange, wait_seconds)
        if frame == (tag, b""):
            borrow.revoked.set()
        return frame

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if tag == ipc._CHECK:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, tag)
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"cancelled")
        assert peer.recv(1) == b""

    monkeypatch.setattr(ipc._Exchange, "receive", receive_and_revoke)
    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        step(_saved_orchestration_request(borrow, {"request": {}}))


@pytest.mark.parametrize(
    ("phase", "tag", "payload", "invalid_header"),
    [
        ("start", 2, b"", False),
        ("start", 7, b"{}", False),
        ("start", 14, b"not empty", True),
        ("body", 7, b"{}", False),
        ("body", 10, b"", False),
        ("body", 14, b"", False),
        ("live", 11, b"", True),
        ("live", 8, b"legacy-read-required", True),
        ("live", 7, b"[]", False),
        ("live", 7, b'{"field":null,"field":true}', False),
    ],
)
def test_saved_orchestration_rejects_unexpected_frames(
    monkeypatch: pytest.MonkeyPatch,
    phase: str,
    tag: int,
    payload: bytes,
    invalid_header: bool,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if phase != "start":
            _send(peer, 14)
            assert _receive(peer)[0] == 15
        if phase == "live":
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, payload)
        assert _receive(peer) == (9, b"")
        if not invalid_header:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(ipc._ProtocolError),
    ):
        step(_saved_orchestration_request(_Borrow(), {"request": {}}))


def test_saved_orchestration_rejects_plan_header_over_four_mib(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 14)
        assert _receive(peer)[0] == 15
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        peer.sendall(_HEADER.pack(7, 4 * 1024 * 1024 + 1))
        assert _receive(peer) == (9, b"")
        assert peer.recv(1) == b""

    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(ipc._ProtocolError),
    ):
        step(_saved_orchestration_request(_Borrow(), {"request": {}}))


@pytest.mark.parametrize("body_sent", [False, True])
def test_saved_orchestration_cancels_after_guard_revocation(
    monkeypatch: pytest.MonkeyPatch, body_sent: bool,
) -> None:
    borrow = _Borrow()

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if body_sent:
            _send(peer, 14)
            assert _receive(peer)[0] == 15
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        borrow.revoked.set()
        _send(peer, 2 if body_sent else 14)
        assert _receive(peer) == (9, b"")
        _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_saved_orchestration(monkeypatch, serve) as step,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        step(_saved_orchestration_request(borrow, {"request": {}}))


@contextmanager
def _served_saved_local_chat(
    monkeypatch: pytest.MonkeyPatch,
    serve: Callable[[socket.socket], None],
    *,
    version: str = "1",
) -> Iterator[Callable[[ipc.NativeSavedLocalChatRequest], bytes | dict[str, Any]]]:
    monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, version)
    with _served(monkeypatch, serve):
        execute = ipc.capture_launcher_saved_local_chat_executor()
        assert execute is not None
        yield execute


def _saved_local_chat_request(
    borrow: _Borrow, *, role: ipc.SavedLocalChatRole = "generate",
    body: bytes = b'{"model":"fixture"}',
) -> ipc.NativeSavedLocalChatRequest:
    return ipc.NativeSavedLocalChatRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        role=role,
        connection_id="fixture-local",
        record_revision=7,
        endpoint="http://127.0.0.1:11434/v1",
        input=body,
        assert_dispatch=lambda: None,
        mark_dispatch_possible=lambda: None,
    )


def _accept_saved_local_chat_body(peer: socket.socket, expected: bytes) -> None:
    _send(peer, 14)
    assert _receive(peer) == (16, expected)


def _check_saved_local_chat_live(peer: socket.socket) -> None:
    _send(peer, 2)
    assert _receive(peer) == (3, b"")


def _confirm_saved_local_chat_cancellation(peer: socket.socket) -> None:
    assert _receive(peer) == (9, b"")
    _send(peer, 8, b"cancelled")
    assert peer.recv(1) == b""


def test_saved_local_chat_capture_requires_managed_opt_in(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._SOCKET_ENV, raising=False)
    monkeypatch.delenv(ipc._OWNER_ENV, raising=False)
    monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, "1")
    assert ipc.capture_launcher_saved_local_chat_executor() is None
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, "true")
    assert ipc.capture_launcher_saved_local_chat_executor() is None
    monkeypatch.delenv(ipc._SAVED_LOCAL_CHAT_ENV)
    assert ipc.capture_launcher_saved_local_chat_executor() is None
    for version in ("1", "2", "3", "4", "5"):
        monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, version)
        execute = ipc.capture_launcher_saved_local_chat_executor()
        assert execute is not None
        assert execute.supports_request_compilation is (version in ("3", "4", "5"))
        assert execute.supports_policy_compilation is (version in ("4", "5"))
        assert execute.supports_side_chat is (version == "5")
        if not execute.supports_side_chat:
            with pytest.raises(ipc.NativeProviderPrepareUnavailable):
                execute(_saved_local_chat_request(_Borrow(), role="side-chat-generate"))


@pytest.mark.parametrize("version", ["1", "2", "3", "4"])
@pytest.mark.parametrize("role", ["generate", "stream"])
def test_saved_local_chat_passes_exact_bytes_and_permits_dispatch_once(
    monkeypatch: pytest.MonkeyPatch, role: ipc.SavedLocalChatRole, version: str,
) -> None:
    borrow = _Borrow()
    original = ('{ "z": "ローカル", "stream": false, "a": "value" }\n').encode()
    body = (
        original + b" " * (1024 * 1024 - len(original))
        if role == "generate"
        else original
    )
    reply = (b'\xff' + b"x" * (4 * 1024 * 1024 - 1)) if role == "generate" else b""
    guard_calls: list[str] = []

    def assert_dispatch() -> None:
        borrow.assert_current()
        assert not guard_calls
        guard_calls.append("authority")

    def mark_dispatch() -> None:
        borrow.assert_current()
        assert guard_calls == ["authority"]
        guard_calls.append("marker")

    request = replace(
        _saved_local_chat_request(borrow, role=role, body=body),
        assert_dispatch=assert_dispatch,
        mark_dispatch_possible=mark_dispatch,
    )

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        expected = {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "saved_local_chat": {
                "role": role,
                "connection_id": "fixture-local",
                "record_revision": 7,
                "endpoint": "http://127.0.0.1:11434/v1",
                "input_bytes": len(body),
            },
        }
        if version in ("2", "3", "4"):
            expected["saved_local_chat"]["project_response"] = True
        assert payload == json.dumps(
            expected, ensure_ascii=False, separators=(",", ":"),
        ).encode()
        peer.settimeout(0.02)
        with pytest.raises(TimeoutError):
            peer.recv(1)
        peer.settimeout(5)
        _accept_saved_local_chat_body(peer, body)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        assert _receive(peer) == (18, b"")
        assert guard_calls == ["authority", "marker"]
        _check_saved_local_chat_live(peer)
        _send(peer, 7, reply)
        assert peer.recv(1) == b""

    with _served_saved_local_chat(monkeypatch, serve, version=version) as execute:
        monkeypatch.delenv(ipc._SAVED_LOCAL_CHAT_ENV)
        monkeypatch.delenv(ipc._SOCKET_ENV)
        monkeypatch.delenv(ipc._OWNER_ENV)
        assert execute(request) == reply


@pytest.mark.parametrize("version", ["3", "4"])
@pytest.mark.parametrize(
    ("phase", "compile_request", "exception"),
    [
        ("start", True, ipc.NativeSavedLocalChatFailure),
        ("body", True, ipc.NativeProviderPrepareUnavailable),
        ("live", True, ipc.NativeProviderPrepareUnavailable),
        ("permit", True, ipc.NativeSavedLocalChatFailure),
        ("live", False, ipc._ProtocolError),
    ],
)
def test_saved_local_chat_allows_legacy_request_only_before_dispatch_offer(
    monkeypatch: pytest.MonkeyPatch, version: str, phase: str, compile_request: bool,
    exception: type[RuntimeError],
) -> None:
    body = '{"messages":[{"role":"user","content":"ローカル"}],"model_id":"m"}'.encode()
    dispatches: list[bool] = []
    request = replace(
        _saved_local_chat_request(_Borrow(), body=body),
        compile_request=compile_request,
        compile_policy=version == "4" and compile_request,
        mark_dispatch_possible=lambda: dispatches.append(True),
    )

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        assert tag == 1
        expected = {
            "role": "generate",
            "connection_id": "fixture-local",
            "record_revision": 7,
            "endpoint": "http://127.0.0.1:11434/v1",
            "input_bytes": len(body),
            "project_response": True,
        }
        if compile_request:
            expected["compile_request"] = True
        if request.compile_policy:
            expected["compile_policy"] = True
        assert json.loads(payload)["saved_local_chat"] == expected
        if phase != "start":
            _accept_saved_local_chat_body(peer, body)
        if phase in ("live", "permit"):
            _check_saved_local_chat_live(peer)
        if phase == "permit":
            _send(peer, 17)
            assert _receive(peer) == (18, b"")
        _send(peer, 8, b"legacy-request")
        if exception is ipc._ProtocolError:
            _confirm_saved_local_chat_cancellation(peer)
        else:
            assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(monkeypatch, serve, version=version) as execute,
        pytest.raises(exception) as failure,
    ):
        execute(request)
    if isinstance(failure.value, ipc.NativeSavedLocalChatFailure):
        assert failure.value.code == "legacy-request"
    assert bool(dispatches) is (phase == "permit")


@pytest.mark.parametrize(
    ("compile_policy", "phase", "code", "exception"),
    [
        (True, "source", b"policy-model-denied", ipc.NativeSavedLocalChatFailure),
        (True, "source", b"policy-model-invalid", ipc.NativeSavedLocalChatFailure),
        (True, "source", b"policy-parameters-invalid", ipc.NativeSavedLocalChatFailure),
        (False, "source", b"policy-model-invalid", ipc._ProtocolError),
        (True, "start", b"policy-model-denied", ipc._ProtocolError),
        (True, "permit", b"policy-model-denied", ipc._ProtocolError),
    ],
)
def test_saved_local_chat_accepts_policy_failures_only_before_dispatch(
    monkeypatch: pytest.MonkeyPatch,
    compile_policy: bool,
    phase: str,
    code: bytes,
    exception: type[RuntimeError],
) -> None:
    dispatches: list[bool] = []
    request = replace(
        _saved_local_chat_request(_Borrow(), body=b'{"model_id":"fixture"}'),
        compile_request=True,
        compile_policy=compile_policy,
        mark_dispatch_possible=lambda: dispatches.append(True),
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if phase != "start":
            _accept_saved_local_chat_body(peer, request.input)
        if phase == "permit":
            _check_saved_local_chat_live(peer)
            _send(peer, 17)
            assert _receive(peer) == (18, b"")
        _send(peer, 8, code)
        if not compile_policy:
            assert _receive(peer) == (9, b"")
            assert peer.recv(1) == b""
        elif exception is ipc._ProtocolError:
            _confirm_saved_local_chat_cancellation(peer)
        else:
            assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(monkeypatch, serve, version="4") as execute,
        pytest.raises(exception) as failure,
    ):
        execute(request)
    if isinstance(failure.value, ipc.NativeSavedLocalChatFailure):
        assert failure.value.code == code.decode("ascii")
    assert bool(dispatches) is (phase == "permit")


@pytest.mark.parametrize(("version", "compile_request"), [("3", True), ("4", False)])
def test_saved_local_chat_rejects_policy_without_negotiated_source(
    monkeypatch: pytest.MonkeyPatch, version: str, compile_request: bool,
) -> None:
    request = replace(
        _saved_local_chat_request(_Borrow()),
        compile_request=compile_request,
        compile_policy=True,
    )
    monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, version)
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setattr(ipc.os, "getppid", os.getpid)
    execute = ipc.capture_launcher_saved_local_chat_executor()
    assert execute is not None
    with pytest.raises(ipc.NativeSavedLocalChatFailure) as failure:
        execute(request)
    assert failure.value.code == "invalid"


@pytest.mark.parametrize(
    "role", ["generate", "stream", "side-chat-generate", "side-chat-stream"],
)
def test_saved_local_chat_decodes_projected_terminal_after_permit(
    monkeypatch: pytest.MonkeyPatch, role: ipc.SavedLocalChatRole,
) -> None:
    request = _saved_local_chat_request(_Borrow(), role=role)
    expected: dict[str, Any] = {
        "output": False,
        "tool_intents": [{"id": "call_1"}, 0],
        "usage": {"fixture": {"large": -int("7" * 4300)}},
        "finish_reason": 0,
    }
    if role in ("stream", "side-chat-stream"):
        expected["events"] = [
            {"type": "tool_intent_delta", "tool_intent": {"id": "call_1"}},
            {"type": "usage", "usage": expected["usage"]},
            {"type": "finish", "finish_reason": 0},
        ]

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        assert tag == 1
        assert json.loads(start)["saved_local_chat"]["role"] == role
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        assert _receive(peer) == (18, b"")
        _send(peer, 19, json.dumps(expected, separators=(",", ":")).encode())
        assert peer.recv(1) == b""

    version = "5" if role.startswith("side-chat-") else "2"
    with _served_saved_local_chat(monkeypatch, serve, version=version) as execute:
        result = execute(request)
    assert isinstance(result, dict)
    assert result == expected
    assert type(result["output"]) is bool
    assert type(result["finish_reason"]) is int


@pytest.mark.parametrize(
    ("version", "role", "response", "exception_type"),
    [
        (
            "1", "generate",
            b'{"output":"","usage":{},"tool_intents":[],"finish_reason":null}',
            ipc.NativeSavedLocalChatDispatchUnconfirmed,
        ),
        ("2", "generate", b"not JSON", ipc._ProtocolError),
        (
            "2", "generate",
            b'{"output":"","usage":{},"tool_intents":[],"finish_reason":null,"events":[]}',
            ipc._ProtocolError,
        ),
        (
            "2", "stream",
            b'{"output":"","usage":{},"tool_intents":[],"finish_reason":null}',
            ipc._ProtocolError,
        ),
        (
            "2", "generate",
            b'{"output":"","usage":{},"tool_intents":{},"finish_reason":null}',
            ipc._ProtocolError,
        ),
    ],
)
def test_saved_local_chat_rejects_invalid_or_unrequested_projection(
    monkeypatch: pytest.MonkeyPatch, version: str, role: ipc.SavedLocalChatRole,
    response: bytes, exception_type: type[RuntimeError],
) -> None:
    request = _saved_local_chat_request(_Borrow(), role=role)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        assert _receive(peer) == (18, b"")
        _send(peer, 19, response)
        if version == "1":
            assert _receive(peer) == (9, b"")
        else:
            assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(monkeypatch, serve, version=version) as execute,
        pytest.raises(exception_type),
    ):
        execute(request)


@pytest.mark.parametrize(
    ("version", "compile_request", "body", "code"),
    [
        ("1", False, b"", "invalid"),
        ("1", False, b"x" * (1024 * 1024 + 1), "limit-exceeded"),
        ("2", True, b'{"model_id":"m"}', "invalid"),
        ("3", True, b"", "invalid"),
        ("3", True, b"x" * (1024 * 1024 + 1), "limit-exceeded"),
    ],
)
def test_saved_local_chat_rejects_out_of_bounds_body_before_connection(
    monkeypatch: pytest.MonkeyPatch, version: str, compile_request: bool,
    body: bytes, code: str,
) -> None:
    class UnexpectedSocket:
        def __init__(self, *args: Any) -> None:
            pytest.fail("invalid input reached the Launcher socket")

    monkeypatch.setenv(ipc._SAVED_LOCAL_CHAT_ENV, version)
    monkeypatch.setenv(ipc._SOCKET_ENV, "/fixture.sock")
    monkeypatch.setenv(ipc._OWNER_ENV, _owner())
    monkeypatch.setattr(ipc.os, "getppid", os.getpid)
    monkeypatch.setattr(ipc.socket, "socket", UnexpectedSocket)
    execute = ipc.capture_launcher_saved_local_chat_executor()
    assert execute is not None
    with pytest.raises(ipc.NativeSavedLocalChatFailure) as failure:
        execute(replace(
            _saved_local_chat_request(_Borrow(), body=body),
            compile_request=compile_request,
        ))
    assert failure.value.code == code


@pytest.mark.parametrize(
    ("phase", "tag", "payload", "exception_type"),
    [
        ("start", 10, b"", ipc.NativeProviderPrepareUnavailable),
        ("start", 8, b"unavailable", ipc.NativeSavedLocalChatFailure),
        ("body", 8, b"invalid", ipc.NativeSavedLocalChatFailure),
        ("permit", 8, b"limit-exceeded", ipc.NativeSavedLocalChatFailure),
        ("permit", 8, b"invalid-response", ipc.NativeSavedLocalChatFailure),
        ("permit", 8, b"cancelled", ipc.NativeSavedLocalChatFailure),
        ("body", 10, b"", ipc._ProtocolError),
        ("body", 17, b"", ipc._ProtocolError),
        ("live", 7, b"premature", ipc._ProtocolError),
        ("live", 19, b"premature", ipc._ProtocolError),
        ("permit", 17, b"", ipc._ProtocolError),
    ],
)
def test_saved_local_chat_enforces_terminal_and_dispatch_order(
    monkeypatch: pytest.MonkeyPatch, phase: str, tag: int, payload: bytes,
    exception_type: type[RuntimeError],
) -> None:
    request = _saved_local_chat_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if phase != "start":
            _accept_saved_local_chat_body(peer, request.input)
        if phase in ("live", "permit"):
            _check_saved_local_chat_live(peer)
        if phase == "permit":
            _send(peer, 17)
            assert _receive(peer) == (18, b"")
        _send(peer, tag, payload)
        if exception_type is ipc._ProtocolError:
            _confirm_saved_local_chat_cancellation(peer)
        else:
            assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(
            monkeypatch, serve, version="2" if tag == 19 else "1",
        ) as execute,
        pytest.raises(exception_type) as failure,
    ):
        execute(request)
    if isinstance(failure.value, ipc.NativeSavedLocalChatFailure):
        assert failure.value.code == payload.decode("ascii")


@pytest.mark.parametrize("revoke_after", ["authority", "marker", "permit"])
def test_saved_local_chat_waits_for_cancellation_after_authority_revocation(
    monkeypatch: pytest.MonkeyPatch, revoke_after: str,
) -> None:
    borrow = _Borrow()
    marked = False

    def assert_dispatch() -> None:
        if revoke_after == "authority":
            borrow.revoked.set()

    def mark_dispatch() -> None:
        nonlocal marked
        marked = True
        if revoke_after == "marker":
            borrow.revoked.set()

    request = replace(
        _saved_local_chat_request(borrow),
        assert_dispatch=assert_dispatch,
        mark_dispatch_possible=mark_dispatch,
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        if revoke_after == "permit":
            assert _receive(peer) == (18, b"")
            borrow.revoked.set()
        _confirm_saved_local_chat_cancellation(peer)

    with (
        _served_saved_local_chat(monkeypatch, serve) as execute,
        pytest.raises(PermissionError, match="fixture lease revoked"),
    ):
        execute(request)
    assert marked == (revoke_after != "authority")


def test_saved_local_chat_rejects_fallback_requested_by_authority_callback(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def assert_dispatch() -> None:
        raise ipc.NativeProviderPrepareUnavailable("unavailable dependency")

    request = replace(
        _saved_local_chat_request(_Borrow()), assert_dispatch=assert_dispatch,
    )

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        _confirm_saved_local_chat_cancellation(peer)

    with (
        _served_saved_local_chat(monkeypatch, serve) as execute,
        pytest.raises(ipc.NativeSavedLocalChatFailure) as failure,
    ):
        execute(request)
    assert failure.value.code == "unavailable"


@pytest.mark.parametrize("oversized_tag", [None, 7, 19])
def test_saved_local_chat_reports_unconfirmed_dispatch_without_cleanup_proof(
    monkeypatch: pytest.MonkeyPatch, oversized_tag: int | None,
) -> None:
    request = _saved_local_chat_request(_Borrow())

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        assert _receive(peer) == (18, b"")
        if oversized_tag is not None:
            peer.sendall(_HEADER.pack(oversized_tag, 4 * 1024 * 1024 + 1))
            assert _receive(peer) == (9, b"")
            assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(
            monkeypatch, serve, version="2" if oversized_tag == 19 else "1",
        ) as execute,
        pytest.raises(ipc.NativeSavedLocalChatDispatchUnconfirmed),
    ):
        execute(request)


@pytest.mark.parametrize("terminal_tag", [7, 8, 19])
def test_saved_local_chat_drains_to_terminal_after_original_deadline(
    monkeypatch: pytest.MonkeyPatch, terminal_tag: int,
) -> None:
    request = _saved_local_chat_request(_Borrow(lifetime=1.0))

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _accept_saved_local_chat_body(peer, request.input)
        _check_saved_local_chat_live(peer)
        _send(peer, 17)
        assert _receive(peer) == (18, b"")
        assert _receive(peer) == (9, b"")
        payload = b"cancelled" if terminal_tag == 8 else b"late successful response"
        _send(peer, terminal_tag, payload)
        assert peer.recv(1) == b""

    with (
        _served_saved_local_chat(
            monkeypatch, serve, version="2" if terminal_tag == 19 else "1",
        ) as execute,
        pytest.raises(TimeoutError, match="deadline elapsed"),
    ):
        execute(request)


def _model_resolve_request(
    borrow: _Borrow,
    role: ipc.ModelResolveRole = "generate",
    identifier: str = "fixture/gpt_1-x.y:z",
) -> ipc.NativeModelResolveRequest:
    return ipc.NativeModelResolveRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        role=role,
        identifier=identifier,
    )


@contextmanager
def _served_model_resolve(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeModelResolveRequest], Mapping[str, Any]]]:
    with _served(monkeypatch, serve):
        reader = ipc.capture_launcher_model_resolve_reader()
        assert reader is not None
        yield reader


@pytest.mark.parametrize(
    "role", ["quote-generate", "quote-stream", "generate", "stream"],
)
def test_model_resolve_preserves_original_owner_values_and_order(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole,
) -> None:
    borrow = _Borrow()
    request = _model_resolve_request(borrow, role)
    expected = {
        "requested_id": request.identifier,
        "resolved_profile_id": "saved",
        "aliased": True,
        "profile": {
            "credential_handle": "credential:synthetic",
            "parameters": {"temperature": -0.0, "top_p": 2e-7, "seed": (1 << 145)},
            "requirements": {"preferred_provider_instance_id": "local"},
            "metadata": {"policy": {"z": 1, "a": "日本語"}},
        },
        "store_revision": False if role == "quote-stream" else (1 << 100),
    }
    response = json.dumps(expected, ensure_ascii=False).encode("utf-8")
    response = response.ljust(1024 * 1024, b" ")

    def serve(peer: socket.socket) -> None:
        tag, payload = _receive(peer)
        numerator, denominator = borrow.deadline_monotonic.as_integer_ratio()
        assert tag == 1
        assert json.loads(payload) == {
            "identity": {
                key: value for key, value in vars(borrow.context).items()
                if key != "security_epoch"
            },
            "security_epoch": 3,
            "runtime_instance": borrow.runtime_instance,
            "deadline_ns": numerator * 1_000_000_000 // denominator,
            "model_resolve": {"role": role, "identifier": request.identifier},
        }
        for _ in range(2):
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, 7, response)
        assert peer.recv(1) == b""

    with _served_model_resolve(monkeypatch, serve) as reader:
        monkeypatch.setenv(ipc._SOCKET_ENV, "/invalidated-after-capture")
        monkeypatch.delenv(ipc._OWNER_ENV)
        actual = reader(request)
        assert dict(actual) == expected
        assert json.dumps(actual, ensure_ascii=False).encode() == response.rstrip()
        assert math.copysign(1.0, actual["profile"]["parameters"]["temperature"]) == -1


@pytest.mark.parametrize(
    ("role", "identifier"),
    [
        ("shell", "fixture"),
        ("generate", ""),
        ("generate", "a" * 257),
        ("generate", "äbc"),
        ("generate", "-leading"),
        ("generate", " spaced"),
        ("generate", "a\n"),
        ("generate", "embedded space"),
        ("generate", 42),
    ],
)
def test_model_resolve_refuses_open_roles_and_noncanonical_identifiers(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole, identifier: str,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert peer.recv(1) == b""

    with (
        _served_model_resolve(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match="Model Resolve inputs are invalid"),
    ):
        reader(_model_resolve_request(_Borrow(), role, identifier))


def test_model_resolve_reader_requires_the_correct_request_type(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with _listener() as (_, address):
        monkeypatch.setenv(ipc._SOCKET_ENV, address)
        monkeypatch.setenv(ipc._OWNER_ENV, _owner())
        reader = ipc.capture_launcher_model_resolve_reader()
        planner = ipc.capture_launcher_provider_prepare_planner()
        assert reader is not None
        assert planner is not None
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            reader(_conversation_get_request(_Borrow()))
        with pytest.raises(ipc._ProtocolError, match="request role is invalid"):
            planner.plan(_model_resolve_request(_Borrow()))


@pytest.mark.parametrize(
    ("live", "tag", "payload", "expected"),
    [
        (False, 10, b"", ipc.NativeProviderPrepareUnavailable),
        (False, 8, b"legacy-read-required", ipc._ProtocolError),
        (False, 8, b"not-found", ipc._ProtocolError),
        (
            True, 8, b"legacy-read-required",
            ipc.NativeProviderRegistryRequiresLegacyRead,
        ),
        (True, 8, b"not-found", ipc.NativeModelResolveFailure),
        (True, 8, b"invalid", ipc.NativeModelResolveFailure),
        (True, 8, b"denied", ipc.NativeModelResolveFailure),
        (True, 8, b"internal", ipc._ProtocolError),
        (True, 10, b"", ipc._ProtocolError),
    ],
)
def test_model_resolve_distinguishes_authenticated_fallback_and_owner_failure(
    monkeypatch: pytest.MonkeyPatch, live: bool, tag: int, payload: bytes,
    expected: type[RuntimeError],
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        if live:
            _send(peer, 2)
            assert _receive(peer) == (3, b"")
        _send(peer, tag, payload)
        if live and tag == 10:
            assert _receive(peer) == (9, b"")
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    with (
        _served_model_resolve(monkeypatch, serve) as reader,
        pytest.raises(expected) as failure,
    ):
        reader(_model_resolve_request(_Borrow(), identifier="a" * 256))
    if isinstance(failure.value, ipc.NativeModelResolveFailure):
        assert failure.value.code == payload.decode("ascii")


@pytest.mark.parametrize(
    ("tag", "size", "payload"),
    [
        (7, 1024 * 1024 + 1, b""),
        (7, None, b'{"model":"\xff"}'),
        (7, None, b'{"model":1e999}'),
        (7, None, b'{"model":0,"model":1}'),
        (7, None, b'{"owner_result":"{}"}'),
        (11, 0, b""),
    ],
)
def test_model_resolve_rejects_malformed_results_and_publication(
    monkeypatch: pytest.MonkeyPatch, tag: int, size: int | None, payload: bytes,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        length = len(payload) if size is None else size
        peer.sendall(_HEADER.pack(tag, length) + payload)
        assert _receive(peer) == (9, b"")
        if size is None:
            _send(peer, 8, b"cancelled")
        assert peer.recv(1) == b""

    message = "owner result is invalid" if size is None else "cleanup was unconfirmed"
    with (
        _served_model_resolve(monkeypatch, serve) as reader,
        pytest.raises(ipc._ProtocolError, match=message),
    ):
        reader(_model_resolve_request(_Borrow()))


@pytest.mark.parametrize("revoked", [False, True])
@pytest.mark.parametrize("operation", ["model-resolve", "saved-receipt", "turn-read"])
def test_owner_read_requires_a_live_guard_during_result_delivery(
    monkeypatch: pytest.MonkeyPatch, revoked: bool, operation: str,
) -> None:
    borrow = _Borrow(lifetime=3 if revoked else 0.5)

    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == 1
        _send(peer, 2)
        assert _receive(peer) == (3, b"")
        failure = b"legacy-read-required"
        peer.sendall(_HEADER.pack(8, len(failure)) + failure[:1])
        if revoked:
            borrow.revoked.set()
        assert _receive(peer) == (9, b"")
        peer.sendall(failure[1:])
        assert peer.recv(1) == b""

    expected = PermissionError if revoked else TimeoutError
    with _served(monkeypatch, serve), pytest.raises(expected):
        if operation == "turn-read":
            monkeypatch.setenv(ipc._SAVED_TURN_READ_ENV, "1")
            turn_reader = ipc.capture_launcher_saved_turn_reader()
            assert turn_reader is not None
            turn_reader(_saved_turn_read_request(borrow))
        elif operation == "saved-receipt":
            reader = ipc.capture_launcher_saved_receipt_reader()
            assert reader is not None
            reader(_saved_receipt_request(borrow))
        else:
            model_reader = ipc.capture_launcher_model_resolve_reader()
            assert model_reader is not None
            model_reader(_model_resolve_request(borrow))


@pytest.mark.parametrize("role", ["generate", "stream"])
def test_ai_usage_cost_preserves_the_signed_payload_and_result(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole,
) -> None:
    signed_input = {
        "usage": {"prompt_tokens": "3.5", "completion_tokens": 2},
        "pricing": {"input": 0.1, "output": 0.2, "currency": "USD"},
        "usage_provenance": "provider_reported",
        "pricing_revision": {"revision": 2**80, "unit": "per-token"},
    }
    request = replace(_ai_routing_request(_Borrow(), role, signed_input), usage_cost=True)
    expected_input = json.dumps(signed_input, separators=(",", ":")).encode()
    expected = {
        "input_tokens": 3.5,
        "output_tokens": 2.0,
        "total_tokens": 5.5,
        "cost": 0.7500000000000001,
        "currency": "USD",
        "known": True,
        "usage_provenance": "provider_reported",
        "pricing_revision": signed_input["pricing_revision"],
    }

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        start = json.loads(body)
        assert start.pop("ai_route") == {
            "role": role, "input_bytes": len(expected_input), "usage_cost": True,
        }
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    monkeypatch.delenv(ipc._AI_ROUTING_ENV, raising=False)
    monkeypatch.delenv(ipc._AI_STREAM_RESULT_ENV, raising=False)
    monkeypatch.delenv(ipc._AI_USAGE_COST_ENV, raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_ai_usage_cost_calculator() is None
        monkeypatch.setenv(ipc._AI_USAGE_COST_ENV, "1")
        calculate = ipc.capture_launcher_ai_usage_cost_calculator()
        assert calculate is not None
        assert ipc.capture_launcher_ai_routing_evaluator() is None
        assert ipc.capture_launcher_ai_stream_result_normalizer() is None
        for invalid in (
            replace(request, stream_result=True),
            replace(request, role="quote-generate"),
            replace(request, usage_cost=False),
            replace(request, input={"usage": {}}),
        ):
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                calculate(invalid)
        assert calculate(request) == expected


@pytest.mark.parametrize("kind", ["usage-cost", "tool-intents", "pipeline"])
@pytest.mark.parametrize(
    ("phase", "tag", "payload", "expected"),
    [
        ("start", ipc._INAPPLICABLE, b"", ipc.NativeProviderPrepareUnavailable),
        ("body", ipc._INAPPLICABLE, b"", ipc._ProtocolError),
        ("start", ipc._FAILURE, b"legacy-read-required", ipc._ProtocolError),
        ("body", ipc._FAILURE, b"legacy-read-required", ipc._ProtocolError),
        ("live", ipc._FAILURE, b"legacy-read-required",
         ipc.NativeProviderRegistryRequiresLegacyRead),
        ("live", ipc._FAILURE, b"denied", ipc.NativeAiRoutingFailure),
        ("live", ipc._FAILURE, b"unavailable", ipc.NativeAiRoutingFailure),
        ("live", ipc._PLAN, b"{}", ipc._ProtocolError),
    ],
)
def test_ai_gateway_child_limits_protocol_fallback_to_preflight_and_live_decline(
    monkeypatch: pytest.MonkeyPatch, phase: str, tag: int, payload: bytes,
    expected: type[RuntimeError], kind: str,
) -> None:
    def serve(peer: socket.socket) -> None:
        assert _receive(peer)[0] == ipc._START
        if phase != "start":
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        if phase == "live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, tag, payload)
        if phase == "body" and tag == ipc._INAPPLICABLE:
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"unavailable")
        assert peer.recv(1) == b""

    if kind == "usage-cost":
        env = ipc._AI_USAGE_COST_ENV
        capture = ipc.capture_launcher_ai_usage_cost_calculator
        signed_input = dict.fromkeys(ipc.AI_USAGE_COST_INPUT_FIELDS)
        variant = {"usage_cost": True}
    elif kind == "tool-intents":
        env = ipc._AI_TOOL_INTENTS_ENV
        capture = ipc.capture_launcher_ai_tool_intents_normalizer
        signed_input = {"request_id": "request", "intents": []}
        variant = {"tool_intents": True}
    else:
        env = ipc._AI_PIPELINE_ENV
        capture = ipc.capture_launcher_ai_pipeline_evaluator
        signed_input = {"request_id": "request", "decision_time": 10}
        variant = {"pipeline": "prepare"}
    monkeypatch.setenv(env, "1")
    with _served(monkeypatch, serve), pytest.raises(expected) as failure:
        evaluate = capture()
        assert evaluate is not None
        evaluate(replace(
            _ai_routing_request(_Borrow(), "generate", signed_input), **variant,
        ))
    if isinstance(failure.value, ipc.NativeAiRoutingFailure):
        assert failure.value.code == payload.decode()


@pytest.mark.parametrize(
    "replace_fields",
    [
        {"input_tokens": True},
        {"total_tokens": None},
        {"output_tokens": -1},
        {"cost": 0},
        {"currency": "USD"},
        {"known": 0},
        {"known": True},
        {"usage_provenance": None},
        {"pricing_revision": {"rate": float("inf")}},
        {"unexpected_rate": 10},
    ],
)
def test_ai_usage_cost_result_rejects_invalid_types_and_nonfinite_revisions(
    replace_fields: Mapping[str, Any],
) -> None:
    unknown = {
        "input_tokens": 3.5,
        "output_tokens": 0.0,
        "total_tokens": 3.5,
        "cost": None,
        "currency": None,
        "known": False,
        "usage_provenance": "provider_reported",
        "pricing_revision": ["fixture", {"catalog_revision": None}],
    }
    assert ipc._decode_ai_usage_cost(json.dumps(unknown).encode()) == unknown
    with pytest.raises(ipc._ProtocolError, match="AI Usage Cost result is invalid"):
        ipc._decode_ai_usage_cost(json.dumps({**unknown, **replace_fields}).encode())


@pytest.mark.parametrize(
    ("role", "step"),
    [
        ("generate", "prepare"), ("stream", "prepare"), ("quote-generate", "prepare"),
        ("quote-stream", "prepare"), ("generate", "failover"),
    ],
)
def test_ai_pipeline_borrows_only_its_signed_gateway_input(
    monkeypatch: pytest.MonkeyPatch, role: ipc.ModelResolveRole, step: ipc.AiPipelineStep,
) -> None:
    from ecosystem.rumi_ai_pipeline_pack.runtime.pipeline import (
        create_failover_operation,
        create_prepare_operation,
    )

    if step == "prepare":
        signed_input = {
            "request_id": " request-例 ", "decision_time": 17.5, "messages": [],
            "model_reference": {"profile_id": "daily"}, "resolve_only": role.startswith("quote-"),
            "delivery_mode": "incremental" if role == "quote-stream" else "buffered",
            "credential_handle": "opaque:fixture",
        }
        expected = create_prepare_operation(None)(step, signed_input)
    else:
        signed_input = {
            "allow_failover": True, "idempotency_key": "bound", "tools": [],
            "error_code": "quota", "attempt": 1, "candidate_count": 2,
            "deadline": 20.0, "decision_time": 17.5,
        }
        expected = create_failover_operation(None)("decide", signed_input)
        assert expected["allowed"] is True
    body_input = json.dumps(signed_input, ensure_ascii=False, separators=(",", ":")).encode()
    request = replace(_ai_routing_request(_Borrow(), role, signed_input), pipeline=step)

    def serve(peer: socket.socket) -> None:
        tag, body = _receive(peer)
        assert tag == ipc._START
        assert json.loads(body)["ai_route"] == {
            "role": role, "input_bytes": len(body_input), "pipeline": step,
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, json.dumps(expected).encode())
        assert peer.recv(1) == b""

    monkeypatch.delenv(ipc._AI_PIPELINE_ENV, raising=False)
    with _served(monkeypatch, serve):
        assert ipc.capture_launcher_ai_pipeline_evaluator() is None
        monkeypatch.setenv(ipc._AI_PIPELINE_ENV, "1")
        monkeypatch.setenv(ipc._AI_ROUTING_ENV, "1")
        evaluate = ipc.capture_launcher_ai_pipeline_evaluator()
        route = ipc.capture_launcher_ai_routing_evaluator()
        assert evaluate is not None and route is not None
        with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
            route(request)
        for invalid in (
            replace(request, pipeline=None), replace(request, pipeline="unknown"),
            replace(request, stream_result=True), replace(request, usage_cost=True),
            replace(request, tool_intents=True), replace(request, input={}),
        ):
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                evaluate(invalid)
        with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
            evaluate(replace(request, input={
                **signed_input, "decision_time": float("inf"),
            }))
        with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
            evaluate(replace(request, input={
                **signed_input, "decision_time": "x" * (1024 * 1024),
            }))
        for unsupported in ([{"nested": {1: "value"}}], ("tuple",)):
            with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
                evaluate(replace(request, input={
                    **signed_input, "tools": unsupported,
                }))
        if step == "prepare":
            with pytest.raises(ipc.NativeProviderRegistryRequiresLegacyRead):
                evaluate(replace(request, input={
                    **signed_input, "credential_handle": "raw-fixture-value",
                }))
        else:
            for invalid_role in ("stream", "quote-generate", "quote-stream"):
                with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                    evaluate(replace(request, role=invalid_role))
            with pytest.raises(ipc.NativeAiRoutingFailure, match="invalid"):
                evaluate(replace(request, input={**signed_input, "execute": True}))
        assert evaluate(request) == expected


@pytest.mark.parametrize("step", ["prepare", "failover"])
def test_ai_pipeline_result_rejects_extra_fields_and_inconsistent_values(
    step: ipc.AiPipelineStep,
) -> None:
    from ecosystem.rumi_ai_pipeline_pack.runtime.pipeline import (
        create_failover_operation,
        create_prepare_operation,
    )

    if step == "prepare":
        inputs = {"request_id": "request", "decision_time": 10, "credential_handle": "opaque:a"}
        request = replace(_ai_routing_request(_Borrow(), "generate", inputs), pipeline=step)
        expected = create_prepare_operation(None)(step, inputs)

        def decode(body: bytes) -> dict[str, Any]:
            return ipc._decode_ai_pipeline_prepare(body, request)

        changes = [
            {"request_id": "different"}, {"deadline": 10}, {"deadline": True},
            {"credential_handle": "opaque:other"}, {"credential_handle": None},
            {"requirements": []}, {"allow_failover": "true"}, {"allow_failover": True},
        ]
    else:
        expected = create_failover_operation(None)("decide", {})
        decode = ipc._decode_ai_pipeline_failover
        changes = [
            {"allowed": True}, {"allowed": 0}, {"reason": "idempotency_bound"},
            {"checks": {**expected["checks"], "tool_free": 1}},
            {"checks": {**expected["checks"], "execute": False}},
        ]
    assert decode(json.dumps(expected).encode()) == expected
    for change in [*changes, {"authority_granted": True}]:
        with pytest.raises(ipc._ProtocolError, match="result is invalid"):
            decode(json.dumps({**expected, **change}).encode())


def _saved_calculator_input() -> dict[str, Any]:
    digest = "sha256:" + "a" * 64
    scope = {
        "capability": "operation.invoke",
        "dimensions": {},
        "exact_request_digest": digest,
        "opaque": False,
        "quotas": {},
        "semantics_digest": digest,
    }
    return {
        "approval_capture_digest": digest,
        "approval_request_digest": digest,
        "approval_request_id": "approval:calculator",
        "approval_scope": scope,
        "operation": {
            "contract": "tobkiri.service.tool.local.operation.v1",
            "operation": "rumi_default_tools_pack.calculator-evaluate",
            "operation_class": "privileged",
            "prepared_snapshot": {
                "request_digest": digest,
                "normalized_payload": {
                    "arguments": {"expression": "1e-7 + 2"},
                    "tool_call_id": "猫",
                    "tool_id": "calculator",
                },
            },
            "context": {"request_digest": digest},
            "scope": scope,
            "workspace_root": "/test/workspace",
        },
        "selection_id": "action-approval-policy-selection-v1-" + "b" * 64,
    }


@pytest.mark.parametrize("terminal", ["success", "lost", "no-final-check", "cancelled"])
def test_saved_calculator_freezes_body_and_waits_without_authority_reads(
    monkeypatch: pytest.MonkeyPatch, terminal: str,
) -> None:
    borrow = _Borrow()
    body = _saved_calculator_input()
    expected_input = ipc.canonical_json(body)
    db_in_use = threading.Event()
    permit_sent = threading.Event()
    cancellation = threading.Event()

    def assert_current() -> None:
        borrow.assert_current()
        assert not db_in_use.is_set(), "Host reread Authority while Launcher held its lock"

    request = ipc.NativeSavedCalculatorRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=assert_current,
        cancellation_requested=cancellation,
        input=body,
    )
    grant_id = "policy-derived-v1-" + "b" * 64 + "-" + "c" * 64
    scope = {
        **body["operation"]["scope"],
        "dimensions": {
            "authorization_kind": ["native_selected_policy_exact_v1"],
            "policy_derivation_id": [grant_id],
        },
    }
    expected_ack = {
        "grant_id": grant_id,
        "operation_capture_digest": "sha256:" + "d" * 64,
        "scope": scope,
    }
    original_send = ipc._Exchange.send

    def send(
        exchange: ipc._Exchange,
        tag: int,
        payload: bytes,
        wait_seconds: Callable[[], float],
    ) -> None:
        original_send(exchange, tag, payload, wait_seconds)
        if tag == ipc._PUBLISH_PERMIT:
            db_in_use.set()
            permit_sent.set()

    monkeypatch.setattr(ipc._Exchange, "send", send)

    def serve(peer: socket.socket) -> None:
        tag, start_json = _receive(peer)
        assert tag == ipc._START
        start = json.loads(start_json)
        assert set(start) == {
            "identity", "security_epoch", "runtime_instance", "deadline_ns",
            "saved_calculator",
        }
        assert start["saved_calculator"] == {"input_bytes": len(expected_input)}
        body["operation"]["prepared_snapshot"]["normalized_payload"]["arguments"] = {
            "expression": "altered after START"
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected_input)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PUBLISH_CHECK)
        assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
        assert permit_sent.wait(1)
        if terminal == "cancelled":
            cancellation.set()
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"publication-unconfirmed")
            return
        if terminal == "lost":
            return
        if terminal == "success":
            db_in_use.clear()
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, ipc.canonical_json(expected_ack))
        if terminal == "no-final-check" and (tag := peer.recv(1)):
            assert _HEADER.unpack(tag + _read_exact(peer, _HEADER.size - 1)) == (ipc._CANCEL, 0)
            _send(peer, ipc._FAILURE, b"publication-unconfirmed")

    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_CALCULATOR", "1")
    with _served(monkeypatch, serve):
        invoke = ipc.capture_launcher_saved_calculator_settler()
        assert invoke is not None
        if terminal == "success":
            receipt = invoke(request)
            assert receipt.grant_id == expected_ack["grant_id"]
            assert receipt.operation_capture_digest == expected_ack["operation_capture_digest"]
            assert receipt.scope == expected_ack["scope"]
        else:
            with pytest.raises(ipc.NativeSavedCalculatorPublicationUnconfirmed):
                invoke(request)


def test_saved_calculator_marker_with_missing_endpoint_stays_fail_closed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)
    monkeypatch.delenv("TOBKIRI_NATIVE_SAVED_CALCULATOR", raising=False)
    assert ipc.capture_launcher_saved_calculator_settler() is None
    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_CALCULATOR", "1")
    invoke = ipc.capture_launcher_saved_calculator_settler()
    assert invoke is not None
    borrow = _Borrow()
    request = ipc.NativeSavedCalculatorRequest(
        context=borrow.context,
        runtime_instance=borrow.runtime_instance,
        deadline_monotonic=borrow.deadline_monotonic,
        assert_current=borrow.assert_current,
        cancellation_requested=threading.Event(),
        input=_saved_calculator_input(),
    )
    with pytest.raises(ipc.NativeSavedCalculatorFailure):
        invoke(request)


@pytest.mark.parametrize(
    ("caller", "marker"),
    [
        ("calendar", "TOBKIRI_NATIVE_CALENDAR_CALCULATOR"),
        ("calendar-manual", "TOBKIRI_NATIVE_CALENDAR_MANUAL_CALCULATOR"),
        ("calendar-status", "TOBKIRI_NATIVE_CALENDAR_STATUS_CALCULATOR"),
    ],
)
def test_calendar_calculator_capture_uses_its_independent_marker(
    monkeypatch: pytest.MonkeyPatch, caller: ipc.CalendarSavedCaller, marker: str,
) -> None:
    markers = (
        "TOBKIRI_NATIVE_CALENDAR_CALCULATOR",
        "TOBKIRI_NATIVE_CALENDAR_MANUAL_CALCULATOR",
        "TOBKIRI_NATIVE_CALENDAR_STATUS_CALCULATOR",
    )
    for value in markers:
        monkeypatch.delenv(value, raising=False)
    assert ipc.capture_launcher_calendar_calculator(caller) is False
    if caller == "calendar":
        assert ipc.capture_launcher_calendar_calculator() is False
    monkeypatch.setenv(marker, "1")
    assert ipc.capture_launcher_calendar_calculator(caller) is True
    for other, other_marker in (
        ("calendar", "TOBKIRI_NATIVE_CALENDAR_CALCULATOR"),
        ("calendar-manual", "TOBKIRI_NATIVE_CALENDAR_MANUAL_CALCULATOR"),
        ("calendar-status", "TOBKIRI_NATIVE_CALENDAR_STATUS_CALCULATOR"),
    ):
        if other != caller:
            assert ipc.capture_launcher_calendar_calculator(other) is False
            monkeypatch.setenv(other_marker, "1")
            assert ipc.capture_launcher_calendar_calculator(other) is True
            monkeypatch.setenv(other_marker, "0")
            assert ipc.capture_launcher_calendar_calculator(other) is False


def test_calendar_calculator_capture_rejects_unknown_caller() -> None:
    with pytest.raises(ValueError, match="^native Calendar Calculator caller is invalid$"):
        ipc.capture_launcher_calendar_calculator("ordinary")  # type: ignore[arg-type]


def test_incoming_ordinary_calculator_capture_uses_its_independent_marker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("TOBKIRI_NATIVE_INCOMING_ORDINARY_CALCULATOR", raising=False)
    assert ipc.capture_launcher_incoming_ordinary_calculator() is False
    monkeypatch.setenv("TOBKIRI_NATIVE_INCOMING_ORDINARY_CALCULATOR", "1")
    assert ipc.capture_launcher_incoming_ordinary_calculator() is True
    monkeypatch.setenv("TOBKIRI_NATIVE_INCOMING_ORDINARY_CALCULATOR", "0")
    assert ipc.capture_launcher_incoming_ordinary_calculator() is False


@pytest.mark.parametrize(
    ("caller", "marker"),
    [
        ("calendar", "TOBKIRI_NATIVE_INCOMING_CALENDAR_CALCULATOR"),
        ("calendar-manual", "TOBKIRI_NATIVE_INCOMING_CALENDAR_MANUAL_CALCULATOR"),
    ],
)
def test_incoming_calendar_calculator_capture_uses_independent_markers(
    monkeypatch: pytest.MonkeyPatch,
    caller: str,
    marker: str,
) -> None:
    markers = (
        "TOBKIRI_NATIVE_INCOMING_CALENDAR_CALCULATOR",
        "TOBKIRI_NATIVE_INCOMING_CALENDAR_MANUAL_CALCULATOR",
    )
    for value in markers:
        monkeypatch.delenv(value, raising=False)
    assert ipc.capture_launcher_incoming_calendar_calculator(caller) is False
    if caller == "calendar":
        assert ipc.capture_launcher_incoming_calendar_calculator() is False
    monkeypatch.setenv(marker, "1")
    assert ipc.capture_launcher_incoming_calendar_calculator(caller) is True
    other = "calendar-manual" if caller == "calendar" else "calendar"
    other_marker = markers[1] if other == "calendar-manual" else markers[0]
    assert ipc.capture_launcher_incoming_calendar_calculator(other) is False
    monkeypatch.setenv(other_marker, "1")
    assert ipc.capture_launcher_incoming_calendar_calculator(other) is True
    monkeypatch.setenv(other_marker, "0")
    assert ipc.capture_launcher_incoming_calendar_calculator(other) is False
    assert ipc.capture_launcher_incoming_calendar_calculator(caller) is True


def test_incoming_calendar_calculator_capture_rejects_unknown_caller() -> None:
    with pytest.raises(
        ValueError,
        match="^native incoming Calendar Calculator caller is invalid$",
    ):
        ipc.capture_launcher_incoming_calendar_calculator(
            "ordinary",  # type: ignore[arg-type]
        )


@pytest.mark.parametrize(
    "caller", [
        "ordinary", "calendar", "calendar-manual", "calendar-status",
        "incoming-ordinary", "incoming-calendar", "incoming-calendar-manual",
    ],
)
@pytest.mark.parametrize("terminal", ["evaluation", "wrong-shape", "before-live"])
def test_saved_calculator_evaluation_uses_funded_read_only_exchange(
    monkeypatch: pytest.MonkeyPatch, terminal: str, caller: ipc.SavedCalculatorCaller,
) -> None:
    borrow = _Borrow()
    body = {"arguments": {"expression": "(-0.0) ** 3"},
            "tool_call_id": "test/calculator", "tool_id": "calculator"}
    expected = ipc.canonical_json(body)
    reply = {"result": "Calculated: (-0.0) ** 3 = -0.0", "is_error": False, "widget": None}
    manifest = "sha256:" + "d" * 64
    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_CALCULATOR_WASM_MANIFEST", manifest)

    def serve(peer: socket.socket) -> None:
        tag, data = _receive(peer)
        assert tag == ipc._START
        assert json.loads(data)["saved_calculator"] == {
            "phase": "evaluate", "input_bytes": len(expected),
            **({"caller": caller} if caller != "ordinary" else {}),
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expected)
        if terminal != "before-live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        output = reply if terminal != "wrong-shape" else {**reply, "widget": {}}
        _send(peer, ipc._PLAN, ipc.canonical_json(output))
        if terminal == "before-live":
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"cancelled")

    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_saved_calculator_wasm()
        assert captured is not None and captured[0] == manifest
        _, invoke, _ = captured
        request = ipc.NativeSavedCalculatorEvaluationRequest(
            context=borrow.context,
            runtime_instance=borrow.runtime_instance,
            deadline_monotonic=borrow.deadline_monotonic,
            assert_current=borrow.assert_current,
            cancellation_requested=threading.Event(),
            input=body,
            caller=caller,
        )
        if terminal == "evaluation":
            assert invoke(request) == reply
        else:
            with pytest.raises(ipc._ProtocolError):
                invoke(request)


@pytest.mark.parametrize(
    "caller", [
        "ordinary", "side-chat", "calendar", "calendar-manual", "calendar-status",
        "incoming-ordinary", "incoming-calendar", "incoming-calendar-manual",
    ],
)
@pytest.mark.parametrize("terminal", ["valid", "invalid", "wrong-shape", "before-live"])
def test_saved_calculator_validation_returns_only_a_live_validation_result(
    monkeypatch: pytest.MonkeyPatch, terminal: str, caller: ipc.SavedCalculatorCaller,
) -> None:
    borrow = _Borrow()
    expression = "2**101 + 1/0" if terminal == "invalid" else "(6\n*7)"
    error = "Calculator exponent is too large"
    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_CALCULATOR_WASM_MANIFEST", "sha256:" + "a" * 64)

    def serve(peer: socket.socket) -> None:
        tag, data = _receive(peer)
        assert tag == ipc._START
        assert json.loads(data)["saved_calculator"] == {
            "phase": "validate", "input_bytes": len(expression),
            **({"caller": caller} if caller != "ordinary" else {}),
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, expression.encode("ascii"))
        if terminal != "before-live":
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        reply = {"error": error if terminal == "invalid" else None}
        if terminal == "wrong-shape":
            reply["error"] = ""
        _send(peer, ipc._PLAN, ipc.canonical_json(reply))
        if terminal == "before-live":
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"cancelled")

    with _served(monkeypatch, serve):
        captured = ipc.capture_launcher_saved_calculator_wasm()
        assert captured is not None
        _, _, validate = captured
        request = ipc.NativeSavedCalculatorValidationRequest(
            context=borrow.context,
            runtime_instance=borrow.runtime_instance,
            deadline_monotonic=borrow.deadline_monotonic,
            assert_current=borrow.assert_current,
            cancellation_requested=threading.Event(),
            input={"expression": expression},
            caller=caller,
        )
        if terminal == "valid":
            assert validate(request) is None
        elif terminal == "invalid":
            with pytest.raises(ValueError, match=f"^{error}$"):
                validate(request)
        else:
            with pytest.raises(ipc._ProtocolError):
                validate(request)

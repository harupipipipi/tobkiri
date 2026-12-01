"""Title route selection, funded wire order and publication uncertainty."""

from __future__ import annotations

import json
import socket
import struct
import threading
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import replace
from types import SimpleNamespace
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.conversation_title_native_v4 import (
    CONTRACT,
    FUNCTION,
    OPERATION,
    ConversationTitleHTTPScope,
    bind_conversation_title_http_scope,
    current_conversation_title_http_scope,
    is_conversation_title_route,
)
from core_runtime.global_contracts.http_contract_dispatch import (
    HTTPContractBinding,
    HTTPContractTarget,
)

_FRAME = struct.Struct("!BI")


def binding() -> HTTPContractBinding:
    """Return the original signed map's exact target declarations."""
    return HTTPContractBinding(
        method="PUT", path="/api/chat/conversation", presentation="conversation_record",
        application_id="runtime.tauri.application.default",
        targets=(HTTPContractTarget(
            contribution_id="defaults.conversations.update", contract_id=CONTRACT,
            operation_id=OPERATION, provider_id=FUNCTION, function_id=FUNCTION,
            allowed_payload_keys=frozenset({
                "conversation_id", "updates", "expected_conversation_revision",
            }),
        ),),
    )


@pytest.mark.parametrize("field,value", [
    ("method", "PATCH"), ("path", "/api/contracts/conversation"),
    ("presentation", "broker_result"), ("application_id", "other"),
    ("targets", ()),
])
def test_only_exact_signed_put_is_selected(field: str, value: Any) -> None:
    original = binding()
    assert is_conversation_title_route(original)
    assert not is_conversation_title_route(replace(original, **{field: value}))


@pytest.mark.parametrize("field,value", [
    ("contribution_id", "other"), ("contract_id", "other"),
    ("operation_id", "other"), ("provider_id", "other"),
    ("function_id", "other"), ("allowed_payload_keys", frozenset({"title"})),
])
def test_exact_target_cannot_be_substituted(field: str, value: Any) -> None:
    original = binding()
    target = replace(original.targets[0], **{field: value})
    assert not is_conversation_title_route(replace(original, targets=(target,)))


def test_scope_marks_only_same_envelope_and_closes() -> None:
    calls: list[str] = []
    scope = ConversationTitleHTTPScope(
        "panel", object(), "a" * 32, lambda: calls.append("current"), {},
    )
    envelope = SimpleNamespace(cancellation_requested=threading.Event())
    other = SimpleNamespace(cancellation_requested=threading.Event())
    assert current_conversation_title_http_scope() is None
    with bind_conversation_title_http_scope(scope):
        assert current_conversation_title_http_scope() is scope
        scope.mark_publication_possible(envelope)
        assert scope.publication_possible(envelope)
        assert not scope.publication_possible(other)
        with pytest.raises(PermissionError):
            scope.mark_publication_possible(envelope)
    assert current_conversation_title_http_scope() is None
    assert scope.publication_was_possible()
    assert calls == ["current", "current"]


def request(marks: list[str]) -> ipc.NativeConversationTitleRequest:
    """Borrow synthetic finite DATA, including an integer beyond f64 precision."""
    return ipc.NativeConversationTitleRequest(
        context=SimpleNamespace(
            profile_id="defaults", profile_revision="sha256:" + "a" * 64,
            activation_id="activation", plan_digest="sha256:" + "b" * 64,
            security_epoch=3,
        ),
        runtime_instance="a" * 32, deadline_monotonic=100,
        assert_current=lambda: None,
        request={
            "conversation_id": "one", "expected_conversation_revision": 2**70,
            "patch": {"title": [1.0, -0.0, 2**65, True, None, {"unicode": "会話"}]},
        },
        mark_publication_possible=lambda: marks.append("permit"),
    )


def receive(peer: socket.socket) -> tuple[int, bytes]:
    def exact(size: int) -> bytes:
        result = b""
        while len(result) < size:
            part = peer.recv(size - len(result))
            assert part
            result += part
        return result
    tag, size = _FRAME.unpack(exact(_FRAME.size))
    return tag, exact(size)


def send(peer: socket.socket, tag: int, body: bytes = b"") -> None:
    peer.sendall(_FRAME.pack(tag, len(body)) + body)


@contextmanager
def wire(
    monkeypatch: pytest.MonkeyPatch, serve: Callable[[socket.socket], None],
) -> Iterator[Callable[[ipc.NativeConversationTitleRequest], dict[str, Any]]]:
    connection, peer = socket.socketpair()
    with connection, peer, ThreadPoolExecutor(max_workers=1) as pool:
        peer.settimeout(2)

        @contextmanager
        def connect(*_args: Any) -> Iterator[socket.socket]:
            yield connection

        monkeypatch.setattr(ipc, "_connect_launcher", connect)
        monkeypatch.setattr(ipc, "_launcher_deadline", lambda *_: (1, lambda: 0.1))
        future = pool.submit(serve, peer)
        yield lambda borrow: ipc._invoke(
            SimpleNamespace(), borrow, operation="conversation_title_update",
        )
        future.result(timeout=3)


def funded(peer: socket.socket, borrow: ipc.NativeConversationTitleRequest) -> None:
    tag, start = receive(peer)
    assert tag == ipc._START
    envelope = json.loads(start)
    assert envelope["conversation_title_update"] == {
        "input_bytes": len(ipc._conversation_title_input(borrow)),
    }
    send(peer, ipc._BODY_READY)
    tag, body = receive(peer)
    assert tag == ipc._ORCHESTRATION_INPUT
    assert json.loads(body) == borrow.request
    assert b'"expected_conversation_revision":1180591620717411303424' in body


def live(peer: socket.socket) -> None:
    send(peer, ipc._CHECK)
    assert receive(peer) == (ipc._LIVE, b"")


def permit(peer: socket.socket) -> None:
    live(peer)
    send(peer, ipc._PUBLISH_CHECK)
    assert receive(peer) == (ipc._PUBLISH_PERMIT, b"")


def test_funded_title_data_and_repeated_live_checks(monkeypatch: pytest.MonkeyPatch) -> None:
    marks: list[str] = []
    borrow = request(marks)
    result = {
        "action": "updated", "store_revision": 2**72,
        "conversation": {
            "id": "one", "conversation_revision": 2**70 + 1,
            "title": borrow.request["patch"]["title"],
        },
    }

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        live(peer)
        permit(peer)
        live(peer)
        send(peer, ipc._PLAN, json.dumps(result).encode())

    with wire(monkeypatch, serve) as invoke:
        assert invoke(borrow) == result
    assert marks == ["permit"]


@pytest.mark.parametrize("code", sorted(ipc._CONVERSATION_TITLE_SOURCE_FAILURES))
def test_live_closed_owner_failures(
    monkeypatch: pytest.MonkeyPatch, code: bytes,
) -> None:
    marks: list[str] = []
    borrow = request(marks)

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        live(peer)
        send(peer, ipc._FAILURE, code)

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc.NativeConversationTitleFailure) as caught:
            invoke(borrow)
    assert caught.value.code == code.decode()
    assert marks == []


def test_only_preclock_owner_required_can_decline(monkeypatch: pytest.MonkeyPatch) -> None:
    borrow = request([])

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        live(peer)
        send(peer, ipc._FAILURE, ipc._CONVERSATION_TITLE_PRECLOCK)

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc.NativeConversationTitleUnsupported):
            invoke(borrow)


@pytest.mark.parametrize("early,code", [
    (True, b"conversation-title-source-not-found"),
    (True, ipc._CONVERSATION_TITLE_PRECLOCK),
    (False, b"conversation-title-source-invented"),
])
def test_early_and_unknown_tags_are_hard_protocol_errors(
    monkeypatch: pytest.MonkeyPatch, early: bool, code: bytes,
) -> None:
    borrow = request([])

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        if not early:
            live(peer)
        send(peer, ipc._FAILURE, code)
        assert receive(peer) == (ipc._CANCEL, b"")
        send(peer, ipc._FAILURE, b"cancelled")

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc._ProtocolError):
            invoke(borrow)


@pytest.mark.parametrize("tag,body", [
    (ipc._FAILURE, b"denied"),
    (ipc._FAILURE, ipc._CONVERSATION_TITLE_PRECLOCK),
    (ipc._PLAN, b'{"action":"updated"}'),
])
def test_after_permit_failure_is_always_unconfirmed(
    monkeypatch: pytest.MonkeyPatch, tag: int, body: bytes,
) -> None:
    marks: list[str] = []
    borrow = request(marks)

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        permit(peer)
        send(peer, tag, body)
        if body != b"denied":
            assert receive(peer) == (ipc._CANCEL, b"")
            send(peer, ipc._FAILURE, b"cancelled")

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc.NativeConversationTitleUnconfirmed):
            invoke(borrow)
    assert marks == ["permit"]


def test_old_launcher_marker_and_known_oversize_preselection(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._CONVERSATION_TITLE_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: pytest.fail("old marker"))
    assert ipc.capture_launcher_conversation_title_writer() is None
    borrow = request([])
    oversized = dict(borrow.request) | {"patch": {"title": "x" * (1024 * 1024)}}
    with pytest.raises(ipc.NativeConversationTitleUnsupported):
        ipc._conversation_title_input(replace(borrow, request=oversized))
    surrogate = dict(borrow.request) | {"patch": {"title": "\ud800"}}
    assert json.loads(ipc._conversation_title_input(
        replace(borrow, request=surrogate),
    ))["patch"]["title"] == "\ud800"


def test_exact_reported_replacement_terminal_survives_postpermit_wrapper(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    marks: list[str] = []
    borrow = request(marks)

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        permit(peer)
        live(peer)
        send(peer, ipc._FAILURE, ipc._CONVERSATION_TITLE_REPLACEMENT_REPORTED)

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc.NativeConversationTitleReplacementReported) as caught:
            invoke(borrow)
    assert type(caught.value) is ipc.NativeConversationTitleReplacementReported
    assert caught.value.__cause__ is None
    assert marks == ["permit"]


@pytest.mark.parametrize("after_live", [False, True])
def test_replacement_report_before_permit_is_a_protocol_error(
    monkeypatch: pytest.MonkeyPatch, after_live: bool,
) -> None:
    borrow = request([])

    def serve(peer: socket.socket) -> None:
        funded(peer, borrow)
        if after_live:
            live(peer)
        send(peer, ipc._FAILURE, ipc._CONVERSATION_TITLE_REPLACEMENT_REPORTED)
        assert receive(peer) == (ipc._CANCEL, b"")
        send(peer, ipc._FAILURE, b"cancelled")

    with wire(monkeypatch, serve) as invoke:
        with pytest.raises(ipc._ProtocolError):
            invoke(borrow)


def test_forged_typed_exception_does_not_bypass_exchange_uncertainty(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    forged = ipc.NativeConversationTitleReplacementReported()

    def forged_run(exchange: ipc._Exchange, *_args: Any, **_kwargs: Any) -> None:
        exchange.publication_possible = True
        exchange.terminal = True
        raise forged

    monkeypatch.setattr(ipc._Exchange, "run", forged_run)
    with wire(monkeypatch, lambda _peer: None) as invoke:
        with pytest.raises(ipc.NativeConversationTitleUnconfirmed):
            invoke(request([]))


def test_reported_replacement_scope_requires_exact_live_lineage() -> None:
    import gc
    import time
    import weakref

    from tobkiri_host.errors import ProviderExecutionError
    from core_runtime.conversation_title_native_v4 import (
        confirmed_publication_rejection,
    )

    stale = False

    def guard() -> None:
        if stale:
            raise PermissionError("synthetic stale capture")

    envelope: Any = SimpleNamespace(
        cancellation_requested=threading.Event(),
        deadline_monotonic=time.monotonic() + 60,
    )
    other: Any = SimpleNamespace(
        cancellation_requested=threading.Event(),
        deadline_monotonic=time.monotonic() + 60,
    )
    scope = ConversationTitleHTTPScope("panel", object(), "runtime", guard, {})
    rejection = ipc.NativeConversationTitleReplacementReported()
    with pytest.raises(PermissionError):
        scope.record_replacement_reported(envelope, rejection)
    scope.mark_publication_possible(envelope)
    with pytest.raises(PermissionError):
        scope.record_replacement_reported(other, rejection)
    scope.record_replacement_reported(envelope, rejection)
    with pytest.raises(PermissionError):
        scope.record_replacement_reported(envelope, rejection)
    wrapped = ProviderExecutionError("provider failed")
    wrapped.__cause__ = rejection
    unrelated = RuntimeError("unrelated failure")
    unrelated.__cause__ = rejection
    implicit = ProviderExecutionError("implicit context only")
    implicit.__context__ = rejection
    assert scope.replacement_reported(rejection)
    assert scope.replacement_reported(wrapped)
    assert not scope.replacement_reported(unrelated)
    assert not scope.replacement_reported(implicit)
    assert not scope.replacement_reported(
        ipc.NativeConversationTitleReplacementReported(),
    )
    assert not scope.replacement_reported(wrapped, envelope=other)
    with bind_conversation_title_http_scope(scope):
        assert confirmed_publication_rejection(envelope, wrapped)
        assert not confirmed_publication_rejection(other, wrapped)
        envelope.cancellation_requested.set()
        assert not scope.replacement_reported(wrapped)
        envelope.cancellation_requested.clear()
        stale = True
        assert not scope.replacement_reported(wrapped)
        stale = False
        envelope.deadline_monotonic = time.monotonic() - 1
        assert not scope.replacement_reported(wrapped)
        assert scope.publication_possible(envelope)
    rejection_ref = weakref.ref(rejection)
    del rejection, wrapped, unrelated, implicit
    gc.collect()
    assert rejection_ref() is None


def test_scope_refuses_typed_subclass_replacement_report() -> None:
    import time

    class ForgedSubclass(ipc.NativeConversationTitleReplacementReported):
        pass

    envelope: Any = SimpleNamespace(
        cancellation_requested=threading.Event(),
        deadline_monotonic=time.monotonic() + 60,
    )
    scope = ConversationTitleHTTPScope("panel", object(), "runtime", lambda: None, {})
    scope.mark_publication_possible(envelope)
    with pytest.raises(PermissionError):
        scope.record_replacement_reported(envelope, ForgedSubclass())

"""The post-ACK writer keeps original credential and recovery ownership."""
from contextlib import contextmanager
from dataclasses import replace
import json
import os
from pathlib import Path
import socket
import sys
import time
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.host_provider_backend_v4 import ProviderConfigurationPublicationDenied
from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
    execute_configuration, prepare_configuration,
)
from ecosystem.rumi_provider_registry_pack.runtime.registry import (
    ProviderRegistry, ProviderRegistryConflict,
)
from tests.test_native_provider_prepare_ipc import _Borrow, _receive, _send, _served
from tests.test_provider_configuration import _Client, _request


@pytest.mark.parametrize("audio", [False, True])
def test_signed_provider_http_uses_the_compiled_post_ack_stage(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, audio: bool,
) -> None:
    """Exercise signed HTTP approval with a direct Wasm adapter for Launcher."""
    supplied = os.environ.get("TOBKIRI_TEST_REMOTE_PROVIDER_PUBLICATION_COMPONENT")
    if not supplied:
        pytest.skip("compiled Provider save proposal was not explicitly supplied")
    path = Path(supplied).resolve(strict=True)
    assert path.is_file()

    from wasmtime import Config, Engine
    from wasmtime.component import Component
    from core_runtime.runtime_locks import NamedLock
    from tests.test_production_frontend_contract_http import (
        _captured_production_server,
        _exercise_provider_configuration_http,
        _publish_native_runtime_fixture,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tools.quality.python_provider_registry_compat import (
        replay_remote_publication_wasm as replay,
    )

    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, path)
    limits = json.loads((replay.PACK / "pack.draft.json").read_text())["permissions"]["wasm"]
    calls: list[str] = []

    def publish(borrow: ipc.NativeProviderRemotePublicationRequest) -> dict[str, bool]:
        borrow.assert_current()
        assert borrow.context.profile_id == "defaults"
        prepared = json.dumps(dict(borrow.prepared_record), separators=(",", ":"))
        assert "fixture-secret-provider-configuration" not in prepared
        assert borrow.prepared_record["credential_handle"] is None
        assert borrow.credential_handle.startswith("credential:")
        owner = ProviderRegistry("defaults", user_data_root=tmp_path / "user-data")
        with NamedLock(owner.lock_root, "provider-registry"):
            raw = owner.path.read_bytes().decode("utf-8") if owner.path.exists() else None
            result, times = replay.invoke(
                engine, component, limits, prepared, borrow.credential_handle,
                json.dumps(borrow.expected_revision), raw, int(time.time() * 1000),
            )
            assert isinstance(result, str) and times == 1
            proposal = json.loads(result)
            public = json.loads(proposal["owner_result"])
            assert public["provider"]["credential_handle"] == borrow.credential_handle
            borrow.assert_current()
            borrow.mark_publication_possible()
            owner._write(json.loads(proposal["document"]))
            assert owner.path.read_bytes() == proposal["document"].encode()
        borrow.assert_current()
        calls.append(public["provider"]["provider_instance_id"])
        return {"saved": True}

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_remote_publication", lambda: publish,
    )

    def reject_legacy_save(*_args: Any, **_kwargs: Any) -> None:
        pytest.fail("selected remote publication called the legacy record writer")

    monkeypatch.setattr(ProviderRegistry, "save", reject_legacy_save)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, credential_store_factory=host_credential_store_factory,
    ) as server:
        _exercise_provider_configuration_http(server, tmp_path, monkeypatch, audio=audio)
    assert calls == ["provider.fixture"]


@pytest.mark.parametrize("outcome", [
    "saved", "decline", "lost_ack", "value", "conflict", "denied",
])
def test_original_post_ack_recovery_is_preserved(tmp_path: Any, outcome: str) -> None:
    registry = ProviderRegistry("defaults", user_data_root=tmp_path)
    client = _Client(tmp_path)
    request = _request()
    plan = prepare_configuration(registry, request)
    calls = []

    def publish(prepared: Any, handle: str, revision: Any) -> bool:
        assert client.calls == ["create"]
        assert prepared["credential_handle"] is None
        assert prepared["record_revision"] == 1
        assert revision == plan["expected_revision"]
        assert request["key_value"] not in json.dumps(prepared)
        calls.append(True)
        if outcome == "decline":
            return False
        if outcome in ("saved", "lost_ack"):
            registry.save(
                {**prepared, "credential_handle": handle}, expected_revision=revision,
            )
            if outcome == "lost_ack":
                raise OSError("owner ACK lost")
            return True
        if outcome == "value":
            raise ValueError("source rejection")
        if outcome == "conflict":
            raise ProviderRegistryConflict("stale")
        raise ProviderConfigurationPublicationDenied("native admission denied")

    def execute() -> Any:
        return execute_configuration(
            registry, client, {"request": request, "plan": plan},
            consumer_pack_id="fixture.consumer", publication_port=publish,
        )

    if outcome in ("saved", "decline", "lost_ack"):
        assert execute() == {
            "configured": True, "provider_instance_id": "provider.fixture",
        }
        assert client.calls == ["create"] and registry.snapshot()["revision"] == 1
    else:
        error = (
            ProviderConfigurationPublicationDenied if outcome == "denied" else RuntimeError
        )
        with pytest.raises(error):
            execute()
        assert client.calls == (
            ["create"] if outcome == "denied" else ["create", "revoke"]
        )
        assert not registry.path.exists()
    assert calls == [True]


@pytest.mark.parametrize("bad_ack", [False, True])
def test_unknown_credential_ack_never_calls_publication(
    tmp_path: Any, monkeypatch: Any, bad_ack: bool,
) -> None:
    registry = ProviderRegistry("defaults", user_data_root=tmp_path)
    client = _Client(tmp_path)
    request = _request()
    plan = prepare_configuration(registry, request)
    original = client.invoke

    def lose_ack(*args: Any, **kwargs: Any) -> Any:
        result = original(*args, **kwargs)
        if bad_ack:
            return {**result, "consumer_pack_id": "wrong"}
        raise OSError("credential ACK lost")

    monkeypatch.setattr(client, "invoke", lose_ack)
    with pytest.raises(RuntimeError, match="credential save was not confirmed"):
        execute_configuration(
            registry, client, {"request": request, "plan": plan},
            consumer_pack_id="fixture.consumer",
            publication_port=lambda *_: pytest.fail("publication before valid ACK"),
        )
    assert client.calls == ["create"] and not registry.path.exists()


def _borrow() -> ipc.NativeProviderRemotePublicationRequest:
    original = _Borrow()
    return ipc.NativeProviderRemotePublicationRequest(
        context=original.context, runtime_instance=original.runtime_instance,
        deadline_monotonic=original.deadline_monotonic,
        assert_current=original.assert_current,
        prepared_record={"credential_handle": None, "record_revision": 1},
        credential_handle="credential:fixture", expected_revision=0,
        mark_publication_possible=lambda: None,
    )


def test_marker_absence_selects_original_before_endpoint_read(monkeypatch: Any) -> None:
    monkeypatch.delenv(ipc._PROVIDER_REMOTE_PUBLICATION_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: pytest.fail("endpoint read"))
    assert ipc.capture_launcher_provider_remote_publication() is None


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize("mode", [
    "saved", "source", "preclock", "denied", "early-source", "no-permit", "post-permit",
])
def test_funded_wire_is_permit_bound(monkeypatch: Any, mode: str) -> None:
    marks = []
    borrow = replace(_borrow(), mark_publication_possible=lambda: marks.append(True))

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        body = ipc._provider_remote_publication_input(borrow)
        assert tag == ipc._START
        assert json.loads(start)["provider_remote_publication"] == {
            "input_bytes": len(body),
        }
        if mode == "denied":
            _send(peer, ipc._FAILURE, b"denied")
            return
        if mode != "early-source":
            _send(peer, ipc._BODY_READY)
            assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
            for _ in range(3):
                _send(peer, ipc._CHECK)
                assert _receive(peer) == (ipc._LIVE, b"")
        if mode in ("source", "early-source"):
            _send(peer, ipc._FAILURE, b"provider-remote-publication-source-conflict")
        elif mode == "preclock":
            _send(peer, ipc._FAILURE, ipc._PROVIDER_REMOTE_PUBLICATION_PRECLOCK)
        else:
            if mode != "no-permit":
                _send(peer, ipc._PUBLISH_CHECK)
                assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            if mode == "post-permit":
                _send(
                    peer, ipc._FAILURE, b"provider-remote-publication-source-conflict",
                )
            else:
                _send(peer, ipc._PLAN, b'{"saved":true}')
        if mode in ("early-source", "no-permit", "post-permit"):
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"denied")

    monkeypatch.setenv(ipc._PROVIDER_REMOTE_PUBLICATION_ENV, "1")
    with _served(monkeypatch, serve):
        publish = ipc.capture_launcher_provider_remote_publication()
        assert publish is not None
        if mode == "saved":
            assert publish(borrow) == {"saved": True}
        else:
            error = {
                "source": ipc.NativeProviderRemotePublicationFailure,
                "preclock": ipc.NativeProviderRemotePublicationUnsupported,
                "denied": PermissionError,
                "early-source": ipc._ProtocolError,
                "no-permit": ipc._ProtocolError,
                "post-permit": ipc.NativeProviderRemotePublicationUnconfirmed,
            }[mode]
            with pytest.raises(error):
                publish(borrow)
    assert marks == ([True] if mode in ("saved", "post-permit") else [])


def test_oversized_public_body_declines_before_start() -> None:
    borrow = replace(_borrow(), prepared_record={"display_name": "x" * (1024 * 1024)})
    with pytest.raises(ipc.NativeProviderRemotePublicationUnsupported):
        ipc._provider_remote_publication_input(borrow)


@pytest.mark.parametrize("field", ["key_value", "secret_material", "api_key"])
def test_transport_refuses_nonpublic_prepared_record_fields(field: str) -> None:
    borrow = replace(_borrow(), prepared_record={field: "synthetic-secret-marker"})
    with pytest.raises(ipc._ProtocolError):
        ipc._provider_remote_publication_input(borrow)

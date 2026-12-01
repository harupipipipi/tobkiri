"""The approved Model Access execute retains its physical and durable owners."""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import replace
import errno
import json
import os
from pathlib import Path
import socket
import sys
import time
from typing import Any

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from tests.test_native_provider_prepare_ipc import _Borrow, _receive, _send, _served


def test_model_access_publication_marker_absence_keeps_the_original_owner(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(ipc._PROVIDER_MODEL_ACCESS_PUBLICATION_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: pytest.fail("endpoint read"))
    assert ipc.capture_launcher_provider_model_access_publication() is None


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize(
    "mode",
    [
        "saved",
        "preclock",
        "conflict",
        "reported",
        "reported-early",
        "reported-without-final-live",
        "no-permit",
        "late-failure",
        "lost",
    ],
)
def test_funded_model_access_wire_requires_permit_and_final_live(
    monkeypatch: pytest.MonkeyPatch,
    mode: str,
) -> None:
    original = _Borrow()
    marks: list[bool] = []
    borrow = ipc.NativeProviderModelAccessPublicationRequest(
        context=original.context,
        runtime_instance=original.runtime_instance,
        deadline_monotonic=original.deadline_monotonic,
        assert_current=original.assert_current,
        provider_instance_id="connection/work",
        policy={"mode": "explicit", "model_ids": []},
        expected_revision=1,
        mark_publication_possible=lambda: marks.append(True),
    )
    result = (
        b'{"profile_id":"defaults","provider_instance_id":"connection/work",'
        b'"model_access":{"mode":"explicit","model_ids":[]},"store_revision":2.5}'
    )
    permitted = mode not in {"preclock", "conflict", "reported-early", "no-permit"}

    def serve(peer: socket.socket) -> None:
        tag, start = _receive(peer)
        body = ipc._provider_model_access_publication_input(borrow)
        assert tag == ipc._START
        admission = json.loads(start)
        assert admission["provider_model_access_publication"] == {
            "input_bytes": len(body),
        }
        assert "request" not in admission and "apply" not in admission
        assert json.loads(body).keys() == {
            "provider_instance_id",
            "policy",
            "expected_revision",
        }
        _send(peer, ipc._BODY_READY)
        assert _receive(peer) == (ipc._ORCHESTRATION_INPUT, body)
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")

        if permitted:
            _send(peer, ipc._PUBLISH_CHECK)
            assert _receive(peer) == (ipc._PUBLISH_PERMIT, b"")
            if mode == "lost":
                return
            if mode != "reported-without-final-live":
                _send(peer, ipc._CHECK)
                assert _receive(peer) == (ipc._LIVE, b"")

        if mode.startswith("reported"):
            _send(peer, ipc._FAILURE, ipc._PROVIDER_MODEL_ACCESS_REPLACEMENT_REPORTED)
        elif mode == "preclock":
            _send(peer, ipc._FAILURE, ipc._PROVIDER_MODEL_ACCESS_PUBLICATION_PRECLOCK)
        elif mode in {"conflict", "late-failure"}:
            _send(
                peer, ipc._FAILURE, b"provider-model-access-publication-source-conflict"
            )
        else:
            _send(peer, ipc._PLAN, result)
        if mode in {
            "reported-early",
            "reported-without-final-live",
            "no-permit",
            "late-failure",
        }:
            assert _receive(peer) == (ipc._CANCEL, b"")
            _send(peer, ipc._FAILURE, b"denied")

    monkeypatch.setenv(ipc._PROVIDER_MODEL_ACCESS_PUBLICATION_ENV, "1")
    with _served(monkeypatch, serve):
        publish = ipc.capture_launcher_provider_model_access_publication()
        assert publish is not None
        if mode == "saved":
            received = publish(borrow)
            assert received == json.loads(result)
            assert type(received["store_revision"]) is float
        else:
            error = {
                "preclock": ipc.NativeProviderModelAccessPublicationUnsupported,
                "conflict": ipc.NativeProviderModelAccessPublicationFailure,
                "reported": ipc.NativeProviderModelAccessReplacementReported,
                "reported-early": ipc._ProtocolError,
                "reported-without-final-live": ipc.NativeProviderModelAccessPublicationUnconfirmed,
                "no-permit": ipc._ProtocolError,
                "late-failure": ipc.NativeProviderModelAccessPublicationUnconfirmed,
                "lost": ipc.NativeProviderModelAccessPublicationUnconfirmed,
            }[mode]
            with pytest.raises(error):
                publish(borrow)
    assert marks == ([True] if permitted else [])


@pytest.mark.parametrize(
    "mode",
    [
        "saved",
        "fractional-race",
        "reported-before",
        "reported-after",
        "source-reported-before",
        "source-reported-after",
        "lost",
        "stale",
    ],
)
def test_signed_model_access_executes_the_compiled_policy_under_original_custody(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    mode: str,
) -> None:
    """Use real signed approval, the Wasm proposal, and the original store lock."""
    supplied = os.environ.get("TOBKIRI_TEST_MODEL_ACCESS_PUBLICATION_COMPONENT")
    if not supplied:
        pytest.skip("compiled Model Access publication was not supplied")

    from wasmtime import Config, Engine
    from wasmtime.component import Component

    from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4
    from core_runtime.runtime_locks import NamedLock
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tests import test_provider_model_access_http as http
    from tests.test_production_frontend_contract_http import (
        _captured_production_server,
        _publish_native_runtime_fixture,
    )
    from tobkiri_host.broker import RequestEnvelope
    from tobkiri_host.credential_store import host_credential_store_factory
    from tools.quality.python_provider_registry_compat import (
        replay_model_access_publication_wasm as replay,
    )

    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, Path(supplied).resolve(strict=True))
    limits = json.loads((replay.PACK / "pack.draft.json").read_text())["permissions"][
        "wasm"
    ]
    calls: list[ipc.NativeProviderModelAccessPublicationRequest] = []
    envelopes: list[RequestEnvelope] = []
    confirmations: list[bool] = []
    source_calls: list[Path] = []
    original_owner = mode.startswith("source-")

    def publish(
        borrow: ipc.NativeProviderModelAccessPublicationRequest,
    ) -> dict[str, Any]:
        borrow.assert_current()
        assert borrow.context.profile_id == "defaults"
        assert borrow.provider_instance_id == "connection/work"
        assert borrow.expected_revision == 1
        assert borrow.policy["mode"] == "explicit"
        calls.append(borrow)
        owner = ProviderRegistry("defaults", user_data_root=tmp_path / "user-data")
        with NamedLock(owner.lock_root, "provider-registry"):
            if mode == "fractional-race":
                state = json.loads(owner.path.read_bytes())
                state["revision"] = 1.5
                owner._write(state)
            result, clocks = replay.invoke(
                engine,
                component,
                limits,
                {
                    "profile": owner.profile_id,
                    "provider_instance_id": borrow.provider_instance_id,
                    "policy": json.dumps(dict(borrow.policy), separators=(",", ":")),
                    "expected_revision": str(borrow.expected_revision),
                    "document": owner.path.read_bytes().decode("utf-8"),
                },
            )
            assert isinstance(result, str) and clocks == 1
            proposal = json.loads(result)
            borrow.mark_publication_possible()
            if mode != "reported-before":
                owner._write(json.loads(proposal["document"]))
                assert owner.path.read_bytes() == proposal["document"].encode()
        borrow.assert_current()
        if mode in {"reported-before", "reported-after"}:
            raise ipc.NativeProviderModelAccessReplacementReported()
        if mode == "lost":
            raise ipc.NativeProviderModelAccessPublicationUnconfirmed(
                "fixture lost reply"
            )
        return json.loads(proposal["owner_result"])

    original_invoke = ExactHostProviderBackendV4.invoke
    original_confirm = ExactHostProviderBackendV4.confirmed_publication_rejection

    def observe(backend: ExactHostProviderBackendV4, request: object) -> Any:
        if isinstance(request, RequestEnvelope) and request.operation_id.endswith(
            ".model-access-save"
        ):
            envelopes.append(request)
        return original_invoke(backend, request)

    def confirm(
        backend: ExactHostProviderBackendV4,
        envelope: RequestEnvelope,
        error: BaseException,
    ) -> bool:
        confirmed = original_confirm(backend, envelope, error)
        if type(error) is ipc.NativeProviderModelAccessReplacementReported:
            confirmations.append(confirmed)
            assert not original_confirm(backend, envelope, type(error)())
            assert not original_confirm(backend, replace(envelope), error)
            with pytest.raises(PermissionError, match="publication scope changed"):
                calls[-1].assert_current()
        return confirmed

    _publish_native_runtime_fixture(monkeypatch)
    if not original_owner:
        monkeypatch.setattr(
            ipc, "capture_launcher_provider_model_access_publication", lambda: publish
        )
        monkeypatch.setattr(
            ProviderRegistry,
            "set_model_access",
            lambda *_args, **_kwargs: pytest.fail(
                "approved execute called the original writer"
            ),
        )
    monkeypatch.setattr(ExactHostProviderBackendV4, "invoke", observe)
    monkeypatch.setattr(
        ExactHostProviderBackendV4, "confirmed_publication_rejection", confirm
    )
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        credential_store_factory=host_credential_store_factory,
    ) as (server, _session, authority):
        registry = http._seed(tmp_path)
        headers = http._headers(server)
        effect = http._prepare(server, headers)
        before = registry.path.read_bytes()
        assert calls == [] and envelopes == []
        http._approve(server, headers, effect)
        if original_owner:
            original_replace = Path.replace
            provider_document = registry.path.resolve(strict=True)

            def report_replace_error(source: Path, destination: str | Path) -> Path:
                if Path(destination).resolve() != provider_document:
                    return original_replace(source, destination)
                source_calls.append(provider_document)
                if mode == "source-reported-after":
                    original_replace(source, destination)
                raise OSError(errno.EIO, "fixture replace reported failure")

            monkeypatch.setattr(Path, "replace", report_replace_error)
        if mode == "stale":
            record = registry.snapshot()["providers"][0]
            registry.save({**record, "display_name": "Changed"}, expected_revision=1)
            before = registry.path.read_bytes()

        status, response = http._post(
            server,
            headers,
            http._SAVE,
            {
                "phase": "resume",
                "effect_id": effect["effect_id"],
            },
        )
        deadline = time.monotonic() + 5.0
        while status == 200 and response["data"]["state"] in {"claimed", "dispatched"}:
            assert time.monotonic() < deadline, response
            time.sleep(0.05)
            status, response = http._post(
                server,
                headers,
                http._SAVE,
                {
                    "phase": "status",
                    "effect_id": effect["effect_id"],
                },
            )
        assert status == 200, response
        expected = "succeeded" if mode in {"saved", "fractional-race"} else "ambiguous"
        assert response["data"]["state"] == expected, response
        assert http._MARKER not in json.dumps(response)
        if mode in {"reported-before", "source-reported-before", "stale"}:
            assert registry.path.read_bytes() == before
        else:
            raw = json.loads(registry.path.read_bytes())
            assert raw["revision"] == (2.5 if mode == "fractional-race" else 2)
            assert (
                raw["providers"]["connection/work"]["model_access"]["model_ids"] == []
            )
        for phase in ("resume", "status"):
            status, response = http._post(
                server,
                headers,
                http._SAVE,
                {
                    "phase": phase,
                    "effect_id": effect["effect_id"],
                },
            )
            assert status == 200 and response["data"]["state"] == expected, response

        assert len(envelopes) == 1
        lease, _, _, _ = authority.inspect_dispatch_authority(
            envelopes[0].lease.token.decode("ascii"),
        )
        consumed = mode in {"saved", "fractional-race", "lost"}
        assert authority.grant_usage(lease.grant_id) == (0, int(consumed))
        assert len(calls) == (0 if mode == "stale" or original_owner else 1)
        assert source_calls == ([registry.path.resolve()] if original_owner else [])
        assert confirmations == (
            [True] if mode in {"reported-before", "reported-after"} else []
        )

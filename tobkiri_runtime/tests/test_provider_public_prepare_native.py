"""Sanitized preparation borrows retain the original secret-aware Host boundary."""

import json
from pathlib import Path
import sys

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.provider_prepare_native_v4 import (
    MINIMUM_PREPARE_MEMORY,
    NativeProviderPrepareBorrow,
    NativeProviderPreparePlanner,
    PUBLIC_PREPARE_SOURCE_ERRORS,
    public_prepare_source_error,
    invoke_native_provider_commit,
    invoke_native_provider_prepare,
)
from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
    configuration_request,
)
from tests.test_native_provider_prepare_ipc import _Borrow, _receive, _send, _served
from tobkiri_host.admission import ResourceAmount
from tobkiri_protocol.canonical import canonical_digest, canonical_json


def request(protocol="openai-compatible"):
    return {
        "connection_name": "remote-fixture",
        "protocol": protocol,
        "endpoint": "https://provider.example/v1/",
        "key_value": "fixture-private-key",
        "capabilities": ["ai.stream", "ai.generate"],
    }


def borrow_for(payload):
    base = _Borrow(lifetime=5)
    return NativeProviderPrepareBorrow(
        context=base.context,
        payload=payload,
        deadline_monotonic=base.deadline_monotonic,
        resources=ResourceAmount(MINIMUM_PREPARE_MEMORY),
        guard=base.assert_current,
        runtime_instance=base.runtime_instance,
        public_request_digest=canonical_digest(payload),
    )


def expected_plan(payload):
    return {
        "profile_id": "defaults",
        "provider_instance_id": "provider.remote-fixture",
        "adapter_id": payload["protocol"],
        "endpoint": payload["endpoint"],
        "expected_revision": 7,
        "request_digest": canonical_digest(payload),
        "credential_scopes": sorted(payload["capabilities"]),
    }


def test_public_borrow_freezes_public_fields_and_original_digest_without_retaining_key():
    payload = request()
    borrowed = borrow_for(payload)
    digest = canonical_digest(payload)
    payload["capabilities"].append("ai.audio.speech")
    payload["key_value"] = "changed-private-key"
    assert borrowed.request["capabilities"] == ("ai.stream", "ai.generate")
    assert borrowed.public_request_digest == digest
    assert "fixture-private-key" not in repr(borrowed.__dict__)
    assert "key_value" not in borrowed.request
    with pytest.raises(TypeError):
        borrowed.request["endpoint"] = "https://other.example"
    borrowed._close()
    with pytest.raises(PermissionError):
        _ = borrowed.request


@pytest.mark.parametrize(
    "field,value",
    [
        ("request_digest", "sha256:" + "0" * 64),
        ("adapter_id", "local-openai-compatible"),
        ("endpoint", "https://other.example"),
        ("expected_revision", True),
        ("profile_id", "foreign"),
        ("credential_scopes", ["ai.generate"]),
        ("extra", True),
    ],
)
def test_public_plan_must_match_original_secret_request_and_normalized_fields(
    field, value
):
    payload = request()
    borrowed = borrow_for(payload)
    planner = NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY,
        lambda _borrow: {**expected_plan(payload), field: value},
        True,
    )
    with pytest.raises(ValueError, match="invalid plan"):
        invoke_native_provider_prepare(
            planner,
            borrowed,
            payload=payload,
            normalized=configuration_request(payload),
        )
    with pytest.raises(PermissionError):
        borrowed.assert_current()


def test_old_planner_does_not_admit_a_public_borrow():
    payload = request()
    planner = NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY,
        lambda _borrow: pytest.fail("old planner must not run"),
    )
    with pytest.raises(PermissionError, match="unavailable"):
        invoke_native_provider_prepare(
            planner,
            borrow_for(payload),
            payload=payload,
            normalized=configuration_request(payload),
        )


def test_public_preparation_never_selects_native_credential_publication():
    payload = request()
    base = _Borrow()
    borrowed = NativeProviderPrepareBorrow(
        context=base.context,
        payload=payload,
        deadline_monotonic=base.deadline_monotonic,
        resources=ResourceAmount(MINIMUM_PREPARE_MEMORY),
        guard=base.assert_current,
        frozen_plan=expected_plan(payload),
    )
    planner = NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY,
        lambda _borrow: pytest.fail("remote commit must stay owned"),
        True,
    )
    with pytest.raises(PermissionError, match="keyless local owner"):
        invoke_native_provider_commit(
            planner,
            borrowed,
            payload=payload,
            normalized=configuration_request(payload),
        )


def test_public_plan_keeps_original_stale_approval_rejection_before_credentials(
    tmp_path,
):
    from ecosystem.rumi_provider_registry_pack.runtime.configuration import (
        execute_configuration,
        prepare_configuration,
    )
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from types import SimpleNamespace

    payload = request()
    registry = ProviderRegistry("defaults", user_data_root=tmp_path)
    planner = NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY,
        lambda _borrow: prepare_configuration(registry, payload),
        True,
    )
    plan = invoke_native_provider_prepare(
        planner,
        borrow_for(payload),
        payload=payload,
        normalized=configuration_request(payload),
    )
    registry.save(
        {
            "provider_instance_id": "provider.other",
            "adapter_id": "local-openai-compatible",
            "endpoint": "http://127.0.0.1:1234/v1",
        },
        expected_revision=0,
    )
    client = SimpleNamespace(
        invoke=lambda *_args: pytest.fail("stale approval must not save a key")
    )
    with pytest.raises(PermissionError, match="changed after preparation"):
        execute_configuration(
            registry,
            client,
            {"request": payload, "plan": plan},
            consumer_pack_id="fixture.consumer",
        )
    assert registry.snapshot()["revision"] == 1


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize("protocol", ["openai-compatible", "anthropic"])
def test_public_wire_sends_only_funded_public_body_and_original_digest(
    monkeypatch, protocol
):
    payload = request(protocol)
    borrowed = borrow_for(payload)
    expected = expected_plan(payload)

    def serve(peer):
        tag, raw = _receive(peer)
        assert tag == ipc._START
        start = json.loads(raw)
        assert set(start) == {
            "identity",
            "security_epoch",
            "runtime_instance",
            "deadline_ns",
            "provider_public_prepare",
        }
        assert "request" not in start and "apply" not in start
        _send(peer, ipc._BODY_READY)
        tag, body = _receive(peer)
        assert tag == ipc._ORCHESTRATION_INPUT
        assert start["provider_public_prepare"] == {"input_bytes": len(body)}
        public = {key: value for key, value in payload.items() if key != "key_value"}
        assert json.loads(body) == {
            "request": public,
            "request_digest": canonical_digest(payload),
        }
        assert payload["key_value"].encode() not in raw + body
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._PLAN, canonical_json(expected))

    monkeypatch.setenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, "1")
    with _served(monkeypatch, serve) as planner:
        assert planner.supports_public_prepare is True
        assert (
            invoke_native_provider_prepare(
                planner,
                borrowed,
                payload=payload,
                normalized=configuration_request(payload),
            )
            == expected
        )


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize("code", [b"invalid", b"denied", b"conflict"])
def test_live_public_rejections_are_errors_not_python_fallback(monkeypatch, code):
    payload = request()

    def serve(peer):
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)

    monkeypatch.setenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, "1")
    with _served(monkeypatch, serve) as planner:
        with pytest.raises(ipc.NativeProviderPublicPrepareFailure) as caught:
            invoke_native_provider_prepare(
                planner,
                borrow_for(payload),
                payload=payload,
                normalized=configuration_request(payload),
            )
    assert caught.value.code == code.decode()


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize(
    "body_sent,tag",
    [
        (False, ipc._CHECK),
        (False, ipc._PLAN),
        (True, ipc._INAPPLICABLE),
        (True, ipc._PUBLISH_CHECK),
    ],
)
def test_public_wire_rejects_early_checks_late_fallback_and_publication(
    monkeypatch, body_sent, tag
):
    payload = request()

    def serve(peer):
        assert _receive(peer)[0] == ipc._START
        if body_sent:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(
            peer,
            tag,
            canonical_json(expected_plan(payload)) if tag == ipc._PLAN else b"",
        )
        assert _receive(peer) == (ipc._CANCEL, b"")
        if tag != ipc._PUBLISH_CHECK:
            _send(peer, ipc._FAILURE, b"denied")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, "1")
    with _served(monkeypatch, serve) as planner:
        with pytest.raises(ipc._ProtocolError):
            invoke_native_provider_prepare(
                planner,
                borrow_for(payload),
                payload=payload,
                normalized=configuration_request(payload),
            )


def test_unadvertised_launcher_preserves_legacy_planner_capability(monkeypatch):
    monkeypatch.delenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, raising=False)
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: object())
    planner = ipc.capture_launcher_provider_prepare_planner()
    assert planner is not None and planner.supports_public_prepare is False


def test_typed_source_errors_match_all_seven_frozen_original_messages():
    evidence = (
        Path(__file__).resolve().parents[2]
        / "packs/local.provider-registry-rust/evidence"
        / "public-configuration-prepare-python.json"
    )
    cases = {case["id"]: case for case in json.loads(evidence.read_text())["cases"]}
    bindings = {
        "provider-prepare-route-changed": "changed-route-policy",
        "provider-prepare-revision-stale": "stale-second-read",
        "provider-prepare-profile-invalid": "wrong-profile",
        "provider-prepare-store-version-invalid": "bad-store-version",
        "provider-prepare-store-invalid": "invalid-providers",
        "provider-prepare-record-invalid": "invalid-record",
        "provider-prepare-model-access-invalid": "invalid-existing-policy",
    }
    assert set(bindings) == set(PUBLIC_PREPARE_SOURCE_ERRORS)
    for code, case_id in bindings.items():
        expected = cases[case_id]["error"]
        error = public_prepare_source_error(code)
        assert type(error).__name__ == expected["class"]
        assert str(error) == expected["message"]
    with pytest.raises(RuntimeError, match="invalid"):
        public_prepare_source_error("provider-prepare-unknown")


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize("code", tuple(PUBLIC_PREPARE_SOURCE_ERRORS))
def test_only_live_public_wire_admits_closed_source_failures(monkeypatch, code):
    payload = request()

    def serve(peer):
        assert _receive(peer)[0] == ipc._START
        _send(peer, ipc._BODY_READY)
        assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
        _send(peer, ipc._CHECK)
        assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code.encode())

    monkeypatch.setenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, "1")
    with _served(monkeypatch, serve) as planner:
        with pytest.raises(ipc.NativeProviderPublicPrepareFailure) as caught:
            invoke_native_provider_prepare(
                planner,
                borrow_for(payload),
                payload=payload,
                normalized=configuration_request(payload),
            )
    assert caught.value.code == code


@pytest.mark.skipif(sys.platform != "darwin", reason="Darwin peer identity")
@pytest.mark.parametrize(
    "live,code",
    [
        (False, b"provider-prepare-profile-invalid"),
        (True, b"provider-prepare-unknown"),
    ],
)
def test_early_or_unknown_source_failures_are_protocol_errors(monkeypatch, live, code):
    payload = request()

    def serve(peer):
        assert _receive(peer)[0] == ipc._START
        if live:
            _send(peer, ipc._BODY_READY)
            assert _receive(peer)[0] == ipc._ORCHESTRATION_INPUT
            _send(peer, ipc._CHECK)
            assert _receive(peer) == (ipc._LIVE, b"")
        _send(peer, ipc._FAILURE, code)
        assert _receive(peer) == (ipc._CANCEL, b"")
        _send(peer, ipc._FAILURE, b"denied")
        assert peer.recv(1) == b""

    monkeypatch.setenv(ipc._PROVIDER_PUBLIC_PREPARE_ENV, "1")
    with _served(monkeypatch, serve) as planner:
        with pytest.raises(ipc._ProtocolError):
            invoke_native_provider_prepare(
                planner,
                borrow_for(payload),
                payload=payload,
                normalized=configuration_request(payload),
            )

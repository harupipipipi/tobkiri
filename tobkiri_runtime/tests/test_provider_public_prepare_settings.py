"""Signed settings retain original secret validation, approval and credential owners."""

from collections.abc import Mapping
from contextlib import contextmanager
from pathlib import Path
from typing import Any
import uuid

import pytest

from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.provider_prepare_native_v4 import (
    MINIMUM_PREPARE_MEMORY,
    NativeProviderPrepareBorrow,
    NativeProviderPreparePlanner,
    PUBLIC_PREPARE_SOURCE_ERRORS,
    public_prepare_source_error,
)
from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
from tests.test_production_frontend_contract_http import (
    _authenticate,
    _captured_production_server,
    _contract,
    _exercise_provider_configuration_http,
    _publish_native_runtime_fixture,
    _request,
)
from tobkiri_host.credential_store import host_credential_store_factory
from tobkiri_protocol.canonical import canonical_digest


@pytest.mark.parametrize("advertised", [True, False])
def test_signed_settings_public_prepare_preserves_approval_execute_and_old_launcher(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    advertised: bool,
) -> None:
    """Only preparation is native; deny, exact approval and secret writes stay owned."""
    borrowed = []
    root = tmp_path / "user-data"

    def plan(borrow: NativeProviderPrepareBorrow) -> Mapping[str, Any]:
        public = dict(borrow.request)
        assert "key_value" not in public and "fixture-secret" not in repr(
            borrow.__dict__
        )
        assert public["protocol"] == "openai-compatible"
        assert borrow.runtime_instance == server._native_provider_prepare_instance
        assert borrow.frozen_plan is None
        original = {**public, "key_value": "fixture-secret-provider-configuration"}
        assert borrow.public_request_digest == canonical_digest(original)
        borrowed.append(borrow)
        return {
            "profile_id": "defaults",
            "provider_instance_id": "provider." + public["connection_name"],
            "adapter_id": public["protocol"],
            "endpoint": public["endpoint"],
            "expected_revision": ProviderRegistry(
                "defaults", user_data_root=root
            ).snapshot()["revision"],
            "request_digest": borrow.public_request_digest,
        }

    planner = NativeProviderPreparePlanner(MINIMUM_PREPARE_MEMORY, plan, advertised)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_prepare_planner", lambda: planner
    )
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        credential_store_factory=host_credential_store_factory,
    ) as production_server:
        server, _session, _authority = production_server
        _exercise_provider_configuration_http(production_server, tmp_path, monkeypatch)
    assert len(borrowed) == (2 if advertised else 0)
    for borrow in borrowed:
        with pytest.raises(PermissionError):
            borrow.assert_current()


def test_signed_settings_rejects_original_secret_and_url_errors_before_public_borrow(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The new public path does not replace any original secret-aware preflight."""
    planner = NativeProviderPreparePlanner(
        MINIMUM_PREPARE_MEMORY,
        lambda _borrow: pytest.fail("invalid original reached native"),
        True,
    )
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_prepare_planner", lambda: planner
    )
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        credential_store_factory=host_credential_store_factory,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        original = {
            "connection_name": "fixture",
            "protocol": "openai-compatible",
            "endpoint": "https://provider.example/v1",
            "key_value": "fixture-private-secret",
        }
        for change in (
            {"key_value": ""},
            {"key_value": "line\nbreak"},
            {"endpoint": "https://provider.example/fixture-private-secret"},
            {"endpoint": "https://user:password@provider.example/v1"},
            {"endpoint": "https://provider.example/v1?query=1"},
            {"protocol": "anthropic", "capabilities": ["ai.audio.speech"]},
        ):
            status, _reply, _headers = _request(
                server,
                "POST",
                _contract("POST", "/api/ai/provider-key"),
                body={
                    "phase": "prepare",
                    "effect_kind": "provider_configure",
                    "correlation_id": str(uuid.uuid4()),
                    "request": {**original, **change},
                },
                headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status != 200
        registry = ProviderRegistry("defaults", user_data_root=tmp_path / "user-data")
        assert not registry.path.exists()
        assert not (
            tmp_path / "user-data/credentials/material-store/credentials.store.json"
        ).exists()


def test_signed_settings_typed_source_failures_keep_original_http_classification(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exact source rejects retain 400/503; a Host denial remains separate at 403."""
    from core_runtime.pack_api_server import HTTPRuntimeErrorCode, _exception_error_code

    selected = [""]
    calls = []

    def plan(borrow: NativeProviderPrepareBorrow) -> Mapping[str, Any]:
        borrow.assert_current()
        calls.append(selected[0])
        raise ipc.NativeProviderPublicPrepareFailure(selected[0])

    planner = NativeProviderPreparePlanner(MINIMUM_PREPARE_MEMORY, plan, True)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_prepare_planner", lambda: planner
    )
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        credential_store_factory=host_credential_store_factory,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        for code in (*PUBLIC_PREPARE_SOURCE_ERRORS, "denied"):
            selected[0] = code
            status, reply, _headers = _request(
                server,
                "POST",
                _contract("POST", "/api/ai/provider-key"),
                body={
                    "phase": "prepare",
                    "effect_kind": "provider_configure",
                    "correlation_id": str(uuid.uuid4()),
                    "request": {
                        "connection_name": "fixture",
                        "protocol": "openai-compatible",
                        "endpoint": "https://provider.example/v1",
                        "key_value": "private-fixture-key",
                    },
                },
                headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            if code == "denied":
                expected_status, expected_code = (
                    403,
                    HTTPRuntimeErrorCode.UNAPPROVED.value,
                )
            else:
                original = public_prepare_source_error(code)
                expected_code = _exception_error_code(original)
                expected_status = (
                    503 if code == "provider-prepare-revision-stale" else 400
                )
            assert status == expected_status, (code, reply)
            assert reply["data"]["code"] == expected_code, (code, reply)
            assert "private-fixture-key" not in str(reply)
        assert calls == [*PUBLIC_PREPARE_SOURCE_ERRORS, "denied"]
        assert not ProviderRegistry(
            "defaults", user_data_root=tmp_path / "user-data"
        ).path.exists()
        assert not (
            tmp_path / "user-data/credentials/material-store/credentials.store.json"
        ).exists()

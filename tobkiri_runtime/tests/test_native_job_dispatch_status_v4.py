"""Verify the captured Broker continues through one native status observation."""

from __future__ import annotations

import base64
import json
from pathlib import Path
from typing import Any, Mapping

import pytest

from core_runtime.authority.v4 import AuthorityDenied
from core_runtime import native_job_dispatch_status_v4 as native_status
from core_runtime.native_job_dispatch_status_v4 import run_native_job_dispatch_status
from core_runtime.native_provider_prepare_ipc import (
    NativeJobDispatchStatusFinal,
    NativeJobDispatchStatusLegacyCodec,
)
from ecosystem.rumi_job_action_broker_pack.runtime.broker import JobActionBroker

_CONTRACT = "tobkiri.action.job.adapter.v2"
_PROFILE = "defaults"
_KEY = "calendar:lease"
_RESULT = {"status": "completed", "details": {"original": "応答", "ratio": 0.5}}


class Adapter:
    """Supply one retained Provider and count each actual status observation."""

    def __init__(self) -> None:
        self.calls = 0
        self.revoked = False
        self.revoke_on_status = False

    def providers(self, contract: str) -> tuple[Mapping[str, str], ...]:
        assert contract == _CONTRACT
        return ({"operation_id": "calendar-adapter", "provider_id": "calendar"},)

    def invoke(
        self, contract: str, operation: str, payload: Mapping[str, Any],
    ) -> Mapping[str, Any]:
        assert contract == _CONTRACT and operation == "calendar-adapter"
        if payload["operation"] == "describe":
            return {"action_ids": ["chat.saved"]}
        if payload["operation"] == "dispatch":
            return {"status": "running"}
        assert payload["operation"] == "status"
        self.calls += 1
        self.revoked = self.revoke_on_status
        return _RESULT


def _owner(tmp_path: Path) -> tuple[JobActionBroker, Adapter]:
    adapter = Adapter()
    owner = JobActionBroker(adapter, _PROFILE, root=tmp_path, canonical=True)
    for lease in ("lease", "other"):
        owner.invoke("dispatch", {
            "profile_id": _PROFILE,
            "action_id": "chat.saved",
            "schedule_id": "calendar",
            "lease_id": lease,
            "idempotency_key": f"calendar:{lease}",
            "payload": {"title": "再開"},
        })
    return owner, adapter


@pytest.mark.parametrize("legacy_at", [None, "read", "settle"])
def test_status_uses_one_query_and_retains_unrelated_ledger_entries(
    tmp_path: Path, legacy_at: str | None,
) -> None:
    owner, adapter = _owner(tmp_path)
    entries = owner._read()["entries"]
    original_row = json.dumps(entries[_KEY], ensure_ascii=False).encode("utf-8")
    payload = {"profile_id": _PROFILE, "operation": "status", "idempotency_key": _KEY}
    calls: list[str] = []
    original_calls: list[str] = []
    publications: list[str] = []

    def exchange(operation: str, arguments: Mapping[str, Any]) -> bytes:
        calls.append(operation)
        assert arguments["key"] == _KEY
        if operation == legacy_at:
            raise NativeJobDispatchStatusLegacyCodec()
        if operation == "read":
            assert adapter.calls == 0
            return original_row
        assert adapter.calls == 1
        assert base64.b64decode(arguments["observed"]) == original_row
        assert json.loads(base64.b64decode(arguments["result"])) == _RESULT
        persisted = json.loads(original_row)
        persisted.update(status=arguments["status"], result=_RESULT)
        return json.dumps(owner._finish(_KEY, persisted)).encode()

    def legacy() -> Mapping[str, Any]:
        original_calls.append("status")
        return owner.invoke("status", payload)

    response = run_native_job_dispatch_status(
        broker_type=JobActionBroker, client=lambda: adapter, root=tmp_path,
        profile_id=_PROFILE, key=_KEY, payload=payload, guard=lambda: None,
        exchange=exchange, invoke_original=legacy,
        mark_publication=lambda: publications.append("legacy"),
    )
    assert response["status"] == "completed"
    assert response["result"] == _RESULT
    assert adapter.calls == 1
    assert calls == (["read"] if legacy_at == "read" else ["read", "settle"])
    assert original_calls == (["status"] if legacy_at == "read" else [])
    assert publications == (["legacy"] if legacy_at == "settle" else [])
    final = owner._read()["entries"]
    assert final[_KEY] == response
    assert final["calendar:other"] == entries["calendar:other"]


def test_cancelled_parent_cannot_publish_the_observed_provider_reply(
    tmp_path: Path,
) -> None:
    owner, adapter = _owner(tmp_path)
    adapter.revoke_on_status = True
    entries = owner._read()["entries"]

    def guard() -> None:
        if adapter.revoked:
            raise AuthorityDenied("expired Broker parent")

    def exchange(operation: str, arguments: Mapping[str, Any]) -> bytes:
        assert operation == "read" and arguments == {"key": _KEY}
        return json.dumps(entries[_KEY]).encode()

    with pytest.raises(AuthorityDenied, match="expired Broker parent"):
        run_native_job_dispatch_status(
            broker_type=JobActionBroker, client=lambda: adapter, root=tmp_path,
            profile_id=_PROFILE, key=_KEY,
            payload={"profile_id": _PROFILE, "idempotency_key": _KEY},
            guard=guard, exchange=exchange,
            invoke_original=lambda: pytest.fail("unexpected legacy dispatch"),
            mark_publication=lambda: pytest.fail("unexpected publication"),
        )
    assert adapter.calls == 1
    assert owner._read()["entries"] == entries


@pytest.mark.parametrize("status", ["ok", "completed", "failed", "cancelled"])
def test_native_final_returns_original_row_without_python_broker_or_provider(
    tmp_path: Path, status: str,
) -> None:
    owner, adapter = _owner(tmp_path)
    retained = owner._read()["entries"][_KEY]
    retained.update(status=status, result=_RESULT)
    original = owner.path.read_bytes()
    guards: list[bool] = []

    class NoPythonBroker:
        def __init__(self, *_: Any, **__: Any) -> None:
            pytest.fail("native final must not construct the Python Broker")

    def exchange(
        operation: str, arguments: Mapping[str, Any],
    ) -> NativeJobDispatchStatusFinal:
        assert operation == "read" and arguments == {"key": _KEY}
        return NativeJobDispatchStatusFinal(json.dumps(retained).encode())

    response = run_native_job_dispatch_status(
        broker_type=NoPythonBroker,
        client=lambda: pytest.fail("native final must not select a Provider client"),
        root=tmp_path, profile_id=_PROFILE, key=_KEY,
        payload={"profile_id": _PROFILE, "idempotency_key": _KEY},
        guard=lambda: guards.append(True), exchange=exchange,
        invoke_original=lambda: pytest.fail("unexpected legacy dispatch"),
        mark_publication=lambda: pytest.fail("read-only final must not publish"),
    )
    assert response == retained
    assert len(guards) == 3
    assert adapter.calls == 0
    assert owner.path.read_bytes() == original


@pytest.mark.parametrize(("field", "value"), [
    ("status", "running"), ("status", "reconciliation_required"), ("status", []),
    ("action_id", "other.action"), ("idempotency_key", "calendar:other"),
    ("dispatch_envelope", None),
    ("dispatch_envelope.profile_id", "other-profile"),
    ("dispatch_envelope.action_id", "other.action"),
    ("dispatch_envelope.idempotency_key", "calendar:other"),
    ("dispatch_envelope.schedule_id", "other-calendar"),
    ("dispatch_envelope.lease_id", "other-lease"),
    ("dispatch_envelope.lease_id", None),
])
def test_native_final_rejects_nonterminal_or_different_original_occurrence(
    tmp_path: Path, field: str, value: Any,
) -> None:
    owner, adapter = _owner(tmp_path)
    retained = owner._read()["entries"][_KEY]
    retained["status"] = "completed"
    target = retained
    for name in field.split(".")[:-1]:
        target = target[name]
    target[field.split(".")[-1]] = value

    with pytest.raises(AuthorityDenied, match="final row is invalid"):
        run_native_job_dispatch_status(
            broker_type=JobActionBroker,
            client=lambda: pytest.fail("invalid final must not select a Provider"),
            root=tmp_path, profile_id=_PROFILE, key=_KEY,
            payload={"profile_id": _PROFILE, "idempotency_key": _KEY},
            guard=lambda: None,
            exchange=lambda *_: NativeJobDispatchStatusFinal(
                json.dumps(retained).encode(),
            ),
            invoke_original=lambda: pytest.fail("invalid final must not fall back"),
            mark_publication=lambda: pytest.fail("invalid final must not publish"),
        )
    assert adapter.calls == 0


@pytest.mark.parametrize("row", [b"{", b"[]", b"null"])
def test_native_final_rejects_malformed_rows(tmp_path: Path, row: bytes) -> None:
    with pytest.raises(AuthorityDenied, match="ledger row is invalid"):
        run_native_job_dispatch_status(
            broker_type=JobActionBroker,
            client=lambda: pytest.fail("malformed final must not select a Provider"),
            root=tmp_path, profile_id=_PROFILE, key=_KEY,
            payload={}, guard=lambda: None,
            exchange=lambda *_: NativeJobDispatchStatusFinal(row),
            invoke_original=lambda: pytest.fail("malformed final must not fall back"),
            mark_publication=lambda: pytest.fail("malformed final must not publish"),
        )


@pytest.mark.parametrize("revoke_at", ["read", "decode"])
def test_native_final_rechecks_parent_after_read_and_before_return(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, revoke_at: str,
) -> None:
    owner, adapter = _owner(tmp_path)
    retained = owner._read()["entries"][_KEY]
    retained["status"] = "completed"
    decode = native_status._row

    def guard() -> None:
        if adapter.revoked:
            raise AuthorityDenied("expired Broker parent")

    def exchange(*_: Any) -> NativeJobDispatchStatusFinal:
        adapter.revoked = revoke_at == "read"
        return NativeJobDispatchStatusFinal(json.dumps(retained).encode())

    def decode_and_revoke(row: bytes) -> dict[str, Any]:
        value = decode(row)
        adapter.revoked = revoke_at == "decode"
        return value

    monkeypatch.setattr(native_status, "_row", decode_and_revoke)
    with pytest.raises(AuthorityDenied, match="expired Broker parent"):
        run_native_job_dispatch_status(
            broker_type=JobActionBroker,
            client=lambda: pytest.fail("revoked final must not select a Provider"),
            root=tmp_path, profile_id=_PROFILE, key=_KEY, payload={}, guard=guard,
            exchange=exchange,
            invoke_original=lambda: pytest.fail("revoked final must not fall back"),
            mark_publication=lambda: pytest.fail("revoked final must not publish"),
        )
    assert adapter.calls == 0


def test_native_final_is_rejected_if_returned_for_settlement(tmp_path: Path) -> None:
    owner, adapter = _owner(tmp_path)
    observed = json.dumps(owner._read()["entries"][_KEY]).encode()

    def exchange(
        operation: str, _: Mapping[str, Any],
    ) -> bytes | NativeJobDispatchStatusFinal:
        if operation == "read":
            return observed
        return NativeJobDispatchStatusFinal(observed)

    with pytest.raises(AuthorityDenied, match="settlement returned a final row"):
        run_native_job_dispatch_status(
            broker_type=JobActionBroker, client=lambda: adapter, root=tmp_path,
            profile_id=_PROFILE, key=_KEY,
            payload={"profile_id": _PROFILE, "idempotency_key": _KEY},
            guard=lambda: None, exchange=exchange,
            invoke_original=lambda: pytest.fail("unexpected legacy dispatch"),
            mark_publication=lambda: pytest.fail("unexpected legacy publication"),
        )
    assert adapter.calls == 1

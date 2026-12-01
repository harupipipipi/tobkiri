"""Reuse the pinned Broker status operation with a native ledger owner."""

from __future__ import annotations

import base64
import json
import re
from pathlib import Path
from typing import Any, Callable, Literal, Mapping

from .authority.v4 import AuthorityDenied
from .native_provider_prepare_ipc import (
    NativeJobDispatchStatusFinal,
    NativeJobDispatchStatusLegacyCodec,
)

_KEY = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,255}")
_TERMINAL = frozenset({"ok", "completed", "failed", "cancelled"})


def is_job_dispatch_status_key(key: object) -> bool:
    """Check a Broker occurrence key without normalizing caller data."""
    return type(key) is str and _KEY.fullmatch(key) is not None


def run_native_job_dispatch_status(
    *,
    broker_type: type,
    client: Callable[[], Any],
    root: Path,
    profile_id: str,
    key: str,
    payload: Mapping[str, Any],
    guard: Callable[[], None],
    exchange: Callable[
        [Literal["read", "settle"], Mapping[str, Any]],
        bytes | None | NativeJobDispatchStatusFinal,
    ],
    invoke_original: Callable[[], Mapping[str, Any]],
    mark_publication: Callable[[], None],
) -> Mapping[str, Any]:
    """Return a native terminal row or reuse one retained Provider status query."""
    guard()
    try:
        observed = exchange("read", {"key": key})
    except NativeJobDispatchStatusLegacyCodec:
        guard()
        return invoke_original()
    guard()
    if observed is None:
        return {"status": "unknown"}
    if isinstance(observed, NativeJobDispatchStatusFinal):
        row = _final_row(observed.row, profile_id=profile_id, key=key)
        guard()
        return row
    row = _row(observed)
    occurrence = row.get("dispatch_envelope")
    if (
        row.get("action_id") != "chat.saved"
        or not isinstance(occurrence, dict)
        or not all(isinstance(occurrence.get(name), str)
                   for name in ("schedule_id", "lease_id"))
        or key != f"{occurrence['schedule_id']}:{occurrence['lease_id']}"
    ):
        return invoke_original()

    selected_client = client()
    observed_once = settled = False

    class LegacySettlementBroker(broker_type):
        def _write(self, value: Mapping[str, Any]) -> None:
            # The original _finish has already locked and reread the full ledger.
            mark_publication()
            super()._write(value)

    class NativeStatusBroker(broker_type):
        def _read(self) -> dict[str, Any]:
            nonlocal observed_once
            guard()
            if observed_once:
                raise AuthorityDenied("native Broker status observation was reused")
            observed_once = True
            return {"entries": {key: row}}

        def _finish(self, retained_key: str, entry: dict[str, Any]) -> dict[str, Any]:
            nonlocal settled
            guard()
            if not observed_once or settled or retained_key != key:
                raise AuthorityDenied("native Broker status settlement changed")
            settled = True
            result = json.dumps(entry["result"], ensure_ascii=False).encode("utf-8")
            arguments = {
                "key": key,
                "observed": base64.b64encode(observed).decode("ascii"),
                "status": entry["status"],
                "result": base64.b64encode(result).decode("ascii"),
            }
            try:
                value = exchange("settle", arguments)
            except NativeJobDispatchStatusLegacyCodec:
                # The original writer needs its complete ledger, and must
                # commit this same result without another Provider query.
                guard()
                owner = LegacySettlementBroker(
                    selected_client, profile_id, root=root, canonical=True,
                )
                return owner._finish(key, entry)
            guard()
            if value is None:
                raise AuthorityDenied("native Broker status settlement returned no row")
            if isinstance(value, NativeJobDispatchStatusFinal):
                raise AuthorityDenied(
                    "native Broker status settlement returned a final row",
                )
            return _row(value)

    native = NativeStatusBroker(selected_client, profile_id, root=root, canonical=True)
    response = native.invoke("status", payload)
    guard()
    return response


def _final_row(encoded: bytes, *, profile_id: str, key: str) -> dict[str, Any]:
    row = _row(encoded)
    occurrence = row.get("dispatch_envelope")
    if (
        type(row.get("status")) is not str
        or row["status"] not in _TERMINAL
        or row.get("action_id") != "chat.saved"
        or row.get("idempotency_key") != key
        or not isinstance(occurrence, dict)
        or occurrence.get("profile_id") != profile_id
        or occurrence.get("action_id") != "chat.saved"
        or occurrence.get("idempotency_key") != key
        or not all(isinstance(occurrence.get(name), str)
                   for name in ("schedule_id", "lease_id"))
        or key != f"{occurrence['schedule_id']}:{occurrence['lease_id']}"
    ):
        raise AuthorityDenied("native Broker status final row is invalid")
    return row


def _row(encoded: bytes) -> dict[str, Any]:
    try:
        value = json.loads(encoded)
    except (ValueError, RecursionError) as error:
        raise AuthorityDenied("native Broker ledger row is invalid") from error
    if type(value) is not dict:
        raise AuthorityDenied("native Broker ledger row is invalid")
    return value

#!/usr/bin/env python3
"""Generate a deterministic oracle from the original Python cancellation owner.

Each case is exercised against a fresh temporary SQLite database. The fixture
keeps the exact persisted row body before and after the legacy operation so the
Rust implementation can be checked against the original storage behavior.
"""

from __future__ import annotations

import json
from pathlib import Path
import sqlite3
import sys
import tempfile
from typing import Any, Callable
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tobkiri_runtime"))

from ecosystem.rumi_turn_runtime_pack.runtime import durable as durable_module  # noqa: E402
from ecosystem.rumi_turn_runtime_pack.runtime import turns as turns_module  # noqa: E402
from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime  # noqa: E402
from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict  # noqa: E402


PROFILE_ID = "defaults"
SETUP_TIME_MS = 1_001_000
OPAQUE_OLD_FIELDS = {
    "large_integer": (1 << 137) + 987654321,
    "negative_integer": -(1 << 129) + 17,
    "fraction": 0.125,
    "negative_zero": -0.0,
    "large_finite_float": 1.2345678901234567e+200,
}


def _compact(value: Any) -> str:
    """Serialize a legacy owner row using its exact compact persistence form."""
    return json.dumps(
        value,
        ensure_ascii=False,
        allow_nan=False,
        separators=(",", ":"),
    )


def _read_row(store: DurableTurnRuntime, turn_id: str) -> tuple[str, str, str] | None:
    """Read one physical indexed row without going through owner projection."""
    if not store.path.exists():
        return None
    with sqlite3.connect(store.path) as connection:
        row = connection.execute(
            "SELECT id, request_id, body FROM turns WHERE id = ?", (turn_id,)
        ).fetchone()
    return (str(row[0]), str(row[1]), str(row[2])) if row is not None else None


def _write_row_body(store: DurableTurnRuntime, turn_id: str, body: str) -> None:
    """Replace only a fixture row body while preserving its physical index."""
    with sqlite3.connect(store.path) as connection:
        connection.execute("UPDATE turns SET body = ? WHERE id = ?", (body, turn_id))


def _saved_payload(turn_id: str) -> dict[str, Any]:
    return {
        "request": {
            "turn_id": turn_id,
            "conversation_id": f"conversation.{turn_id}",
            "conversation_revision": 1,
            "content": "Cancellation oracle input",
        }
    }


def _setup_saved(
    store: DurableTurnRuntime,
    turn_id: str,
    *,
    status: str,
    cancellation_requested: bool = False,
    cancellation_confirmed: bool = False,
) -> None:
    """Create the requested original owner state with a fixed setup clock."""
    if status not in {"queued", "running", "waiting", "completed", "failed", "cancelled"}:
        raise ValueError(f"unsupported setup status: {status}")
    if cancellation_confirmed and not cancellation_requested:
        raise ValueError("confirmation setup requires a prior cancellation request")

    def fixed_now() -> int:
        return SETUP_TIME_MS

    with patch.object(durable_module, "_now_ms", fixed_now), patch.object(
        turns_module, "_now_ms", fixed_now
    ):
        record = store.begin_saved(_saved_payload(turn_id))
        if status != "queued":
            record = store.mutate(
                "transition",
                turn_id,
                expected_revision=record["revision"],
                status="running",
            )
        if status == "waiting":
            record = store.mutate(
                "transition",
                turn_id,
                expected_revision=record["revision"],
                status="waiting",
            )
        elif status in {"completed", "failed"}:
            record = store.mutate(
                "transition",
                turn_id,
                expected_revision=record["revision"],
                status=status,
            )

        if cancellation_requested:
            record = store.request_saved_cancellation(turn_id)
        if cancellation_confirmed:
            record = store.confirm_saved_cancellation(turn_id)
        if record["status"] != status:
            raise AssertionError(
                f"setup produced {record['status']!r}, expected {status!r}"
            )


def _setup_non_saved(store: DurableTurnRuntime, turn_id: str) -> None:
    """Create one ordinary legacy row that must not receive saved cancellation."""
    with patch.object(durable_module, "_now_ms", return_value=SETUP_TIME_MS), patch.object(
        turns_module, "_now_ms", return_value=SETUP_TIME_MS
    ):
        store.begin(
            {
                "profile_id": PROFILE_ID,
                "request_id": f"request.{turn_id}",
                "turn_id": turn_id,
                "conversation_id": f"conversation.{turn_id}",
                "conversation_revision": 1,
            }
        )


def _clock(values: list[int]) -> tuple[Callable[[], int], list[int]]:
    """Return a clock that rejects extra reads and records consumed values."""
    source = iter(values)
    consumed: list[int] = []

    def read() -> int:
        try:
            value = next(source)
        except StopIteration as error:
            raise AssertionError("legacy operation read beyond its fixture clock") from error
        consumed.append(value)
        return value

    return read, consumed


def _case(
    *,
    name: str,
    action: str,
    turn_id: str,
    setup_status: str | None,
    clock_values: list[int],
    cancellation_requested: bool = False,
    cancellation_confirmed: bool = False,
    non_saved: bool = False,
    opaque_old_fields: bool = False,
    malformed_body_request_id: bool = False,
) -> dict[str, Any]:
    """Run one legacy operation and capture its real SQLite result."""
    if action not in {"request", "confirm"}:
        raise ValueError(f"unsupported cancellation action: {action}")
    if non_saved == (setup_status is not None):
        raise ValueError("case must choose exactly one owner setup kind")

    # The original owner requires a physical path even if TMPDIR uses /var.
    temp_root = Path(tempfile.gettempdir()).resolve()
    with tempfile.TemporaryDirectory(prefix="tobkiri-cancel-oracle-", dir=temp_root) as temporary:
        store = DurableTurnRuntime(PROFILE_ID, user_data_root=Path(temporary))
        if non_saved:
            _setup_non_saved(store, turn_id)
        else:
            assert setup_status is not None
            _setup_saved(
                store,
                turn_id,
                status=setup_status,
                cancellation_requested=cancellation_requested,
                cancellation_confirmed=cancellation_confirmed,
            )

        physical = _read_row(store, turn_id)
        if physical is None:
            raise AssertionError("setup did not persist the requested owner row")
        _, request_id, before = physical

        row_value = json.loads(before)
        if opaque_old_fields:
            row_value["legacy_opaque"] = OPAQUE_OLD_FIELDS
        if malformed_body_request_id:
            row_value["request_id"] = "saved-turn.rebound"
        if opaque_old_fields or malformed_body_request_id:
            before = _compact(row_value)
            _write_row_body(store, turn_id, before)

        read_clock, consumed_clock = _clock(clock_values)
        error: str | None = None
        with patch.object(durable_module, "_now_ms", read_clock), patch.object(
            turns_module, "_now_ms", read_clock
        ):
            try:
                result = (
                    store.request_saved_cancellation(turn_id)
                    if action == "request"
                    else store.confirm_saved_cancellation(turn_id)
                )
            except TurnConflict:
                error = "conflict"
            except PermissionError:
                error = "revoked"
            except ValueError:
                error = "invalid-record"
            else:
                persisted = store.get(turn_id)
                if persisted != result:
                    raise AssertionError("returned cancellation row differs from SQLite")

        if consumed_clock != clock_values:
            raise AssertionError(
                f"{name}: consumed clock {consumed_clock!r}, expected {clock_values!r}"
            )

        after_row = _read_row(store, turn_id)
        if after_row is None:
            after: str | None = None
        else:
            if after_row[0] != turn_id or after_row[1] != request_id:
                raise AssertionError("cancellation changed the physical turn index")
            after = after_row[2]
        if error is not None and after != before:
            raise AssertionError(f"{name}: failed operation changed its owner row")

        return {
            "name": name,
            "action": action,
            "profile_id": PROFILE_ID,
            "turn_id": turn_id,
            "request_id": request_id,
            "before": before,
            "clock": clock_values,
            "after": after,
            "error": error,
        }


def generate() -> list[dict[str, Any]]:
    """Build the fixed set of behavior cases from the original SQLite owner."""
    later = [1_001_101, 1_001_102]
    no_clock: list[int] = []
    return [
        _case(
            name="request-running-preserves-old-opaque-values",
            action="request",
            turn_id="cancel.running.opaque",
            setup_status="running",
            clock_values=later,
            opaque_old_fields=True,
        ),
        _case(
            name="request-waiting",
            action="request",
            turn_id="cancel.waiting.request",
            setup_status="waiting",
            clock_values=later,
        ),
        _case(
            name="request-replay-keeps-original-row",
            action="request",
            turn_id="cancel.running.replay",
            setup_status="running",
            cancellation_requested=True,
            clock_values=no_clock,
        ),
        _case(
            name="confirm-running-after-request",
            action="confirm",
            turn_id="cancel.running.confirm",
            setup_status="running",
            cancellation_requested=True,
            clock_values=later,
        ),
        _case(
            name="confirm-waiting-after-request",
            action="confirm",
            turn_id="cancel.waiting.confirm",
            setup_status="waiting",
            cancellation_requested=True,
            clock_values=later,
        ),
        _case(
            name="confirm-cancelled-replay-keeps-original-row",
            action="confirm",
            turn_id="cancel.cancelled.replay",
            setup_status="cancelled",
            cancellation_requested=True,
            cancellation_confirmed=True,
            clock_values=no_clock,
        ),
        _case(
            name="request-completed-refused",
            action="request",
            turn_id="cancel.completed.refused",
            setup_status="completed",
            clock_values=no_clock,
        ),
        _case(
            name="request-failed-refused",
            action="request",
            turn_id="cancel.failed.refused",
            setup_status="failed",
            clock_values=no_clock,
        ),
        _case(
            name="request-cancelled-refused",
            action="request",
            turn_id="cancel.cancelled.refused",
            setup_status="cancelled",
            cancellation_requested=True,
            cancellation_confirmed=True,
            clock_values=no_clock,
        ),
        _case(
            name="confirm-without-prior-request-refused",
            action="confirm",
            turn_id="cancel.confirm.without-request",
            setup_status="running",
            clock_values=no_clock,
        ),
        _case(
            name="non-saved-owner-row-revoked",
            action="request",
            turn_id="cancel.non-saved.revoked",
            setup_status=None,
            non_saved=True,
            clock_values=no_clock,
        ),
        _case(
            name="malformed-saved-owner-identity-invalid",
            action="request",
            turn_id="cancel.identity.invalid",
            setup_status="running",
            clock_values=no_clock,
            malformed_body_request_id=True,
        ),
    ]


def main() -> None:
    """Emit the generated compact-row oracle as stable formatted JSON."""
    print(json.dumps(generate(), ensure_ascii=False, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()

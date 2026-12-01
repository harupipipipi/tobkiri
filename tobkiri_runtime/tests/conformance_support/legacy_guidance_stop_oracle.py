#!/usr/bin/env python3
"""Generate a deterministic oracle from the original SQLite guidance-stop owner."""

from __future__ import annotations

import json
from pathlib import Path
import sqlite3
import sys
import tempfile
from typing import Any, Callable
from unittest.mock import patch


RUNTIME_DIR = Path(__file__).resolve().parents[2]
if str(RUNTIME_DIR) not in sys.path:
    sys.path.insert(0, str(RUNTIME_DIR))

from ecosystem.rumi_turn_runtime_pack.runtime import (  # noqa: E402
    durable as durable_module,
)
from ecosystem.rumi_turn_runtime_pack.runtime import turns as turns_module  # noqa: E402
from ecosystem.rumi_turn_runtime_pack.runtime.durable import (  # noqa: E402
    DurableTurnRuntime,
)
from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict  # noqa: E402


PROFILE_ID = "defaults"
SETUP_TIME_MS = 1_001_000


def _guidance(
    guidance_id: str,
    *,
    auto_send: bool | None = None,
    followup_turn_id: str | None = None,
    source_turn_id: str | None = None,
) -> dict[str, Any]:
    """Build a queued item or a consumed child link as stored by the owner."""
    if followup_turn_id is not None:
        return {
            "id": guidance_id,
            "value": {"auto_send": True, "text": f"follow {guidance_id}"},
            "status": "consumed",
            "followup_turn_id": followup_turn_id,
            "followup_source_turn_id": source_turn_id,
        }
    return {
        "id": guidance_id,
        "value": {
            "auto_send": auto_send is True,
            "text": f"queued {guidance_id}",
        },
        "status": "queued",
    }


def _record(
    turn_id: str,
    *,
    status: str,
    guidance: list[dict[str, Any]] | None = None,
    parent_turn_id: str | None = None,
    guidance_id: str | None = None,
    source_turn_id: str | None = None,
    cancellation_requested: bool = False,
) -> dict[str, Any]:
    """Build an original-owner lifecycle record for a local SQLite fixture."""
    if status not in {"running", "waiting", "completed"}:
        raise ValueError(f"unsupported fixture status: {status}")
    events = [
        {"sequence": 0, "name": "turn.queued", "at": SETUP_TIME_MS, "details": {}},
        {"sequence": 1, "name": "turn.running", "at": SETUP_TIME_MS, "details": {}},
    ]
    if status == "waiting":
        events.append(
            {
                "sequence": len(events),
                "name": "turn.waiting",
                "at": SETUP_TIME_MS,
                "details": {},
            }
        )
    elif status == "completed":
        events.append(
            {
                "sequence": len(events),
                "name": "turn.completed",
                "at": SETUP_TIME_MS,
                "details": {},
            }
        )
    revision = len(events)
    updated_at = SETUP_TIME_MS
    if cancellation_requested:
        events.append(
            {
                "sequence": len(events),
                "name": "turn.cancellation_requested",
                "at": SETUP_TIME_MS + 1,
                "details": {"phase": "nested_cancellation_requested"},
            }
        )
        revision += 1
        updated_at += 1
    value: dict[str, Any] = {
        "id": turn_id,
        "request_id": f"request.{turn_id}",
        "profile_id": PROFILE_ID,
        "conversation_id": "conversation.guidance-stop",
        "conversation_revision": 1,
        "status": status,
        "revision": revision,
        "created_at": SETUP_TIME_MS,
        "updated_at": updated_at,
        "guidance": guidance or [],
        "handoff": None,
        "result_reference": None,
        "error": None,
        "events": events,
    }
    if parent_turn_id is not None:
        value["guidance_parent_turn_id"] = parent_turn_id
        value["guidance_id"] = guidance_id
        value["guidance_source_turn_id"] = source_turn_id
    return value


def _read_rows(store: DurableTurnRuntime) -> list[dict[str, str]]:
    """Capture exact physical owner rows in their insertion order."""
    with sqlite3.connect(store.path) as connection:
        rows = connection.execute(
            "SELECT id, request_id, body FROM turns ORDER BY rowid"
        ).fetchall()
    return [
        {"turn_id": str(turn_id), "request_id": str(request_id), "body": str(body)}
        for turn_id, request_id, body in rows
    ]


def _clock(values: list[int]) -> tuple[Callable[[], int], list[int]]:
    """Return a deterministic clock that rejects unexpected samples."""
    source = iter(values)
    consumed: list[int] = []

    def read() -> int:
        try:
            value = next(source)
        except StopIteration as error:
            message = "legacy guidance stop read beyond its fixture clock"
            raise AssertionError(message) from error
        consumed.append(value)
        return value

    return read, consumed


def _case(
    *,
    name: str,
    root_turn_id: str,
    expected_active_turn_id: str | None,
    rows: list[dict[str, Any]],
    clock_values: list[int],
) -> dict[str, Any]:
    """Run the original prepare against fixture rows in an isolated SQLite DB."""
    temporary_root = Path(tempfile.gettempdir()).resolve()
    with tempfile.TemporaryDirectory(
        prefix="tobkiri-guidance-stop-oracle-", dir=temporary_root
    ) as temporary:
        store = DurableTurnRuntime(PROFILE_ID, user_data_root=Path(temporary))
        connection = store._connect_write()
        try:
            for row in rows:
                store._save(connection, row)
            connection.commit()
        finally:
            connection.close()

        before = _read_rows(store)
        before_by_id = {row["turn_id"]: row for row in before}
        saved_ids: list[str] = []
        original_save = store._save

        def observe_save(
            connection: sqlite3.Connection, record: dict[str, Any]
        ) -> None:
            saved_ids.append(record["id"])
            original_save(connection, record)

        store._save = observe_save  # type: ignore[method-assign]
        read_clock, consumed_clock = _clock(clock_values)
        error: str | None = None
        prepared: dict[str, Any] | None = None
        with patch.object(durable_module, "_now_ms", read_clock), patch.object(
            turns_module, "_now_ms", read_clock
        ):
            try:
                prepared = store.prepare_guidance_stop(
                    root_turn_id,
                    expected_active_turn_id=expected_active_turn_id,
                )
            except TurnConflict:
                error = "conflict"
            except KeyError:
                error = "not-found"
            except PermissionError:
                error = "revoked"
            except ValueError:
                error = "invalid-record"

        if consumed_clock != clock_values:
            raise AssertionError(
                f"{name}: consumed clock {consumed_clock!r}, expected {clock_values!r}"
            )

        after = _read_rows(store)
        after_by_id = {row["turn_id"]: row for row in after}
        changed_ids = set()
        for turn_id, row in after_by_id.items():
            before_row = before_by_id.get(turn_id)
            if before_row is None or row["body"] != before_row["body"]:
                changed_ids.add(turn_id)
        if error is not None and changed_ids:
            raise AssertionError(f"{name}: failed preparation changed owner rows")
        if changed_ids - set(saved_ids):
            message = f"{name}: changed rows bypassed the original save path"
            raise AssertionError(message)

        replacements = []
        for turn_id in saved_ids:
            if turn_id not in changed_ids:
                continue
            row = after_by_id[turn_id]
            replacements.append(
                {
                    "turn_id": turn_id,
                    "updated_at": json.loads(row["body"])["updated_at"],
                    "body": row["body"],
                }
            )

        outcome = None
        if prepared is not None:
            outcome = {
                "active_turn_id": prepared["active_turn_id"],
                "cancelled_guidance": sum(
                    1
                    for replacement in replacements
                    for item in json.loads(replacement["body"])["guidance"]
                    if item.get("status") == "failed"
                    and item.get("failure_reason") == "cancelled_before_dispatch"
                ),
                "replacements": replacements,
            }
            if outcome["cancelled_guidance"] != prepared["cancelled_guidance"]:
                raise AssertionError(f"{name}: persisted cancellation count changed")

        return {
            "name": name,
            "profile": PROFILE_ID,
            "root_turn_id": root_turn_id,
            "expected_active_turn_id": expected_active_turn_id,
            "rows": before,
            "clock": clock_values,
            "outcome": outcome,
            "error": error,
        }


def generate() -> list[dict[str, Any]]:
    """Build deterministic cases from real original-owner SQLite operations."""
    return [
        _case(
            name="queued-guidance-without-active-child",
            root_turn_id="stop.queued.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.queued.root",
                    status="completed",
                    guidance=[
                        _guidance("root.auto.one", auto_send=True),
                        _guidance("root.manual", auto_send=False),
                        _guidance("root.auto.two", auto_send=True),
                    ],
                ),
                _record(
                    "stop.queued.unrelated",
                    status="running",
                    guidance=[_guidance("unrelated.auto", auto_send=True)],
                ),
            ],
            clock_values=[2_001_001],
        ),
        _case(
            name="completed-chain-and-active-descendant",
            root_turn_id="stop.chain.root",
            expected_active_turn_id="stop.chain.active",
            rows=[
                _record(
                    "stop.chain.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "root.to-child",
                            followup_turn_id="stop.chain.child",
                            source_turn_id="stop.chain.root",
                        ),
                        _guidance("root.auto", auto_send=True),
                        _guidance("root.manual", auto_send=False),
                    ],
                ),
                _record(
                    "stop.chain.child",
                    status="completed",
                    guidance=[
                        _guidance(
                            "child.to-active",
                            followup_turn_id="stop.chain.active",
                            source_turn_id="stop.chain.child",
                        ),
                        _guidance("child.auto", auto_send=True),
                    ],
                    parent_turn_id="stop.chain.root",
                    guidance_id="root.to-child",
                    source_turn_id="stop.chain.root",
                ),
                _record(
                    "stop.chain.active",
                    status="waiting",
                    parent_turn_id="stop.chain.child",
                    guidance_id="child.to-active",
                    source_turn_id="stop.chain.child",
                ),
                _record(
                    "stop.chain.unrelated",
                    status="running",
                    guidance=[_guidance("unrelated.auto", auto_send=True)],
                ),
            ],
            clock_values=[3_001_001, 3_001_002, 3_001_003],
        ),
        _case(
            name="already-requested-active-child-replays",
            root_turn_id="stop.replay.root",
            expected_active_turn_id="stop.replay.active",
            rows=[
                _record(
                    "stop.replay.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "replay.to-active",
                            followup_turn_id="stop.replay.active",
                            source_turn_id="stop.replay.root",
                        )
                    ],
                ),
                _record(
                    "stop.replay.active",
                    status="running",
                    parent_turn_id="stop.replay.root",
                    guidance_id="replay.to-active",
                    source_turn_id="stop.replay.root",
                    cancellation_requested=True,
                ),
            ],
            clock_values=[4_001_001],
        ),
        _case(
            name="expected-active-child-mismatch",
            root_turn_id="stop.mismatch.root",
            expected_active_turn_id="stop.mismatch.expected",
            rows=[
                _record(
                    "stop.mismatch.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "mismatch.to-active",
                            followup_turn_id="stop.mismatch.actual",
                            source_turn_id="stop.mismatch.root",
                        )
                    ],
                ),
                _record(
                    "stop.mismatch.actual",
                    status="running",
                    parent_turn_id="stop.mismatch.root",
                    guidance_id="mismatch.to-active",
                    source_turn_id="stop.mismatch.root",
                ),
            ],
            clock_values=[],
        ),
        _case(
            name="manual-guidance-and-unrelated-rows-are-no-op",
            root_turn_id="stop.noop.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.noop.root",
                    status="completed",
                    guidance=[_guidance("root.manual", auto_send=False)],
                ),
                _record(
                    "stop.noop.unrelated",
                    status="completed",
                    guidance=[_guidance("unrelated.auto", auto_send=True)],
                ),
            ],
            clock_values=[],
        ),
        _case(
            name="non-completed-root-does-not-stop-guidance",
            root_turn_id="stop.noncompleted.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.noncompleted.root",
                    status="running",
                    guidance=[_guidance("root.auto", auto_send=True)],
                )
            ],
            clock_values=[],
        ),
        _case(
            name="missing-linked-child-fails-closed",
            root_turn_id="stop.missing.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.missing.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "missing.to-child",
                            followup_turn_id="stop.missing.child",
                            source_turn_id="stop.missing.root",
                        )
                    ],
                )
            ],
            clock_values=[],
        ),
        _case(
            name="invalid-child-backlink-fails-closed",
            root_turn_id="stop.backlink.root",
            expected_active_turn_id="stop.backlink.child",
            rows=[
                _record(
                    "stop.backlink.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "backlink.to-child",
                            followup_turn_id="stop.backlink.child",
                            source_turn_id="stop.backlink.root",
                        )
                    ],
                ),
                _record(
                    "stop.backlink.child",
                    status="running",
                    parent_turn_id="stop.backlink.other-parent",
                    guidance_id="backlink.other-guidance",
                    source_turn_id="stop.backlink.root",
                ),
            ],
            clock_values=[],
        ),
        _case(
            name="completed-guidance-cycle-fails-closed",
            root_turn_id="stop.cycle.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.cycle.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "cycle.root-to-child",
                            followup_turn_id="stop.cycle.child",
                            source_turn_id="stop.cycle.root",
                        ),
                        _guidance("cycle.root.auto", auto_send=True),
                    ],
                    parent_turn_id="stop.cycle.child",
                    guidance_id="cycle.child-to-root",
                    source_turn_id="stop.cycle.child",
                ),
                _record(
                    "stop.cycle.child",
                    status="completed",
                    guidance=[
                        _guidance(
                            "cycle.child-to-root",
                            followup_turn_id="stop.cycle.root",
                            source_turn_id="stop.cycle.child",
                        ),
                        _guidance("cycle.child.auto", auto_send=True),
                    ],
                    parent_turn_id="stop.cycle.root",
                    guidance_id="cycle.root-to-child",
                    source_turn_id="stop.cycle.root",
                ),
            ],
            clock_values=[],
        ),
        _case(
            name="multiple-active-children-fail-closed",
            root_turn_id="stop.multiple.root",
            expected_active_turn_id=None,
            rows=[
                _record(
                    "stop.multiple.root",
                    status="completed",
                    guidance=[
                        _guidance(
                            "multiple.to-one",
                            followup_turn_id="stop.multiple.one",
                            source_turn_id="stop.multiple.root",
                        ),
                        _guidance(
                            "multiple.to-two",
                            followup_turn_id="stop.multiple.two",
                            source_turn_id="stop.multiple.root",
                        ),
                    ],
                ),
                _record(
                    "stop.multiple.one",
                    status="running",
                    parent_turn_id="stop.multiple.root",
                    guidance_id="multiple.to-one",
                    source_turn_id="stop.multiple.root",
                ),
                _record(
                    "stop.multiple.two",
                    status="waiting",
                    parent_turn_id="stop.multiple.root",
                    guidance_id="multiple.to-two",
                    source_turn_id="stop.multiple.root",
                ),
            ],
            clock_values=[],
        ),
    ]


def main() -> None:
    """Write the generated oracle as stable formatted JSON to standard output."""
    print(json.dumps(generate(), ensure_ascii=False, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()

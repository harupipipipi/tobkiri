"""Capture title-only proposals from the original ConversationStore writer."""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
from pathlib import Path
import platform
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tobkiri_runtime"))

from ecosystem.rumi_conversation_store_pack.runtime import store as original


def capture() -> dict[str, object]:
    """Execute real locked updates and retain their complete published bytes."""
    base = {
        "version": original.STORE_VERSION,
        "profile_id": "defaults",
        "revision": 7,
        "conversations": {
            "one": {
                "id": "one", "title": "Before", "conversation_revision": 2,
                "updated_at": 12, "parent_conversation_id": None,
                "context_link": None,
                "metadata": {"icon_svg": "removed", "huge": 10**70, "zero": -0.0},
                "messages": [{"id": "message", "sequence": 77, "sequence_number": -4}],
            },
            "other": {
                "metadata": {"icon_svg": "also removed", "keep": [1, None]},
                "messages": [{"id": "old", "sequence": 89}],
                "extra": 1.2345678901234567,
            },
            "non_record": ["retained", -0.0],
        },
        "saved_receipts": {"prior": {"opaque": "retained"}},
        "extra": {"large": 2**80, "unicode": "日本語 🌱"},
    }
    accepted: list[dict[str, object]] = []
    rejected: list[dict[str, object]] = []
    specs = [
        ("unicode", base, "one", 2, {"title": "会話 🌱\nCafé\t「引用」"}),
        ("same_title", base, "one", 2, {"title": "Before"}),
        ("empty_title", base, "one", 2, {"title": ""}),
        ("null_title", base, "one", 2, {"title": None}),
        ("finite_json_title", base, "one", 2, {"title": {"z": -0.0, "大": 10**80}}),
        ("trimmed_identifier", base, "\u3000one\u3000", 2, {"title": "Trimmed"}),
        ("stale_revision", base, "one", 1, {"title": "No write"}),
        ("unknown_target", base, "missing", 2, {"title": "No write"}),
    ]
    huge = copy.deepcopy(base)
    huge["revision"] = 10**80 - 1
    huge["conversations"]["one"]["conversation_revision"] = 10**80 - 1
    specs.append(
        ("large_revisions", huge, "one", 10**80 - 1, {"title": "Exact"})
    )
    negative = copy.deepcopy(base)
    negative["revision"] = -10
    specs.append(("negative_store_revision", negative, "one", 2, {"title": "Exact"}))
    boolean = copy.deepcopy(base)
    boolean["revision"] = True
    boolean["conversations"]["one"]["conversation_revision"] = True
    specs.append(("stored_boolean_revisions", boolean, "one", 1, {"title": "Exact"}))
    linked = copy.deepcopy(base)
    linked["conversations"]["one"]["parent_conversation_id"] = "other"
    linked["conversations"]["one"]["context_link"] = {
        "version": "tobkiri.conversation-context-link.v1",
        "parent_conversation_id": "other", "slot": "slot",
        "created_from_parent_revision": 1,
    }
    specs.append(("linked_target", linked, "one", 2, {"title": "Child"}))
    orphan = copy.deepcopy(linked)
    del orphan["conversations"]["other"]
    specs.append(("missing_parent", orphan, "one", 2, {"title": "No write"}))
    invalid = copy.deepcopy(linked)
    invalid["conversations"]["one"]["context_link"]["slot"] = "../invalid"
    specs.append(("invalid_link", invalid, "one", 2, {"title": "No write"}))
    self_parent = copy.deepcopy(base)
    self_parent["conversations"]["one"]["parent_conversation_id"] = "one"
    specs.append(("self_parent", self_parent, "one", 2, {"title": "No write"}))

    with tempfile.TemporaryDirectory(prefix="tobkiri-title-oracle-") as temporary:
        owner = original.ConversationStore("defaults", user_data_root=Path(temporary))
        owner.path.parent.mkdir(parents=True)
        for name, state, identifier, revision, patch in specs:
            document = json.dumps(state, ensure_ascii=False)
            owner.path.write_text(document, encoding="utf-8")
            clocks: list[int] = []

            def now() -> int:
                clocks.append(1790899200103)
                return clocks[-1]

            prior_clock = original._now_ms
            original._now_ms = now
            case = {
                "name": name, "document": document,
                "request": {
                    "conversation_id": identifier,
                    "expected_conversation_revision": revision,
                    "patch": patch,
                },
                "clock_ms": clocks,
            }
            # The reference must not round-trip Python-width integers through
            # a test runner's machine-width or floating JSON representation.
            case["request_json"] = json.dumps(case["request"], ensure_ascii=False)
            try:
                result = owner.update(
                    identifier, patch, expected_conversation_revision=revision
                )
                case["owner_result"] = json.dumps(
                    result, ensure_ascii=False, separators=(",", ":")
                )
                case["next_document"] = owner.path.read_text(encoding="utf-8")
                accepted.append(case)
            except (ValueError, KeyError, original.ConversationConflict) as error:
                case["python_exception"] = type(error).__name__
                case["python_message"] = str(error)
                assert owner.path.read_text(encoding="utf-8") == document
                rejected.append(case)
            finally:
                original._now_ms = prior_clock
    sources = [
        "tobkiri_runtime/ecosystem/rumi_conversation_store_pack/runtime/store.py",
        "tobkiri_runtime/tobkiri_protocol/conversation_context.py",
    ]
    return {
        "python_version": platform.python_version(),
        "source_sha256": {
            path: hashlib.sha256((ROOT / path).read_bytes()).hexdigest()
            for path in sources
        },
        "profile": "defaults", "accepted": accepted, "rejected": rejected,
    }


def main() -> None:
    """Write a reproducible reference without retaining temporary owner files."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    args.output.write_text(
        json.dumps(capture(), ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()

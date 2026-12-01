"""Replay title proposals against the frozen original writer and closed WIT boundary."""

from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
from typing import Any

from wasmtime import Config, Engine, Store, StoreContext
from wasmtime.component import Component, Linker, Record, Variant

ROOT = Path(__file__).resolve().parents[3]
PACK = ROOT / "packs/local.saved-conversation-rust"
INTERFACE = "local:saved-conversation/legacy-title-update@1.0.0"
OPERATION = "propose"
FIXTURE_SHA256 = "e740af8f1e1f804b4b2e43e3672b7862486b1b31051784eedc07db59eadb9c04"
MAX_BYTES = 1024 * 1024
PREFIX = "conversation-title-"
REASONS = {
    "request-invalid": "invalid", "identifier-invalid": "invalid",
    "target-missing": "not-found", "parent-missing": "not-found",
    "revision-stale": "conflict", "context-link-invalid": "invalid",
    "context-identity-invalid": "invalid", "context-parent-differs": "invalid",
    "self-parent": "invalid", "document-invalid": "invalid",
    "requires-legacy-owner": "unavailable", "limit": "limit-exceeded",
    "resource": "unavailable",
}
SOURCE_ERRORS = {
    "unknown_target": ("target-missing", "KeyError", "'conversation is unknown'"),
    "missing_parent": ("parent-missing", "KeyError", "'parent conversation is unknown'"),
    "stale_revision": ("revision-stale", "ConversationConflict", "conversation revision is stale"),
    "invalid_link": ("context-identity-invalid", "ValueError", "conversation context identity is invalid"),
    "self_parent": ("self-parent", "ValueError", "conversation cannot be its own parent"),
}


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def _error(reason: str) -> tuple[str, str]:
    return REASONS[reason], PREFIX + reason


def _invoke(
    engine: Engine, component: Component, limits: dict[str, int],
    document: str, request: str, clock: int, profile: str = "defaults",
) -> tuple[str | tuple[str, str], int]:
    store = Store(engine)
    store.set_limits(memory_size=limits["memory_mib"] * 1024**2,
                     table_elements=limits["table_elements"])
    store.set_fuel(limits["fuel_per_call"])
    profile_reads = clock_reads = 0

    def current_profile(_store: StoreContext) -> str:
        nonlocal profile_reads
        profile_reads += 1
        return profile

    def now_ms(_store: StoreContext) -> int:
        nonlocal clock_reads
        clock_reads += 1
        return clock

    linker = Linker(engine)
    with linker.root() as root:
        with root.add_instance("tobkiri:core/flow@1.2.0") as flow:
            flow.add_func("current-profile", current_profile)
        with root.add_instance("tobkiri:core/clock@1.2.0") as clocks:
            clocks.add_func("now-ms", now_ms)
    # Every storage, port, approval, callback and other flow/clock operation traps.
    linker.define_unknown_imports_as_traps(component)
    instance = linker.instantiate(store, component)
    namespace = instance.get_export_index(store, INTERFACE)
    assert namespace is not None, "component omitted title interface"
    index = instance.get_export_index(store, OPERATION, namespace)
    assert index is not None, "component omitted title proposal"
    function = instance.get_func(store, index)
    assert function is not None
    result = function(store, document, request)
    function.post_return(store)
    assert profile_reads == 1, "trusted owner Profile must be observed exactly once"
    if isinstance(result, Variant):
        assert result.tag in {"ok", "err"}
        result = result.payload
    if isinstance(result, str):
        assert len(result.encode()) <= MAX_BYTES
        return result, clock_reads
    assert isinstance(result, Record)
    error = (result.code, result.message)
    assert error in {_error(reason) for reason in REASONS}, "open guest diagnostic"
    return error, clock_reads


def replay(component_path: Path) -> dict[str, Any]:
    """Verify exact DATA bytes, original typed failure distinctions and observation counts."""
    fixture_bytes = (PACK / "fixtures/legacy-title-update-oracle.json").read_bytes()
    assert hashlib.sha256(fixture_bytes).hexdigest() == FIXTURE_SHA256
    fixture = json.loads(fixture_bytes)
    assert fixture["python_version"] == "3.13.9"
    for relative, expected in fixture["source_sha256"].items():
        assert hashlib.sha256((ROOT / relative).read_bytes()).hexdigest() == expected, relative
    assert len(fixture["accepted"]) == 10 and len(fixture["rejected"]) == 5
    draft = json.loads((PACK / "pack.draft.json").read_text())
    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, component_path)
    limits = draft["permissions"]["wasm"]
    counts: Counter[str] = Counter()
    for case in fixture["accepted"]:
        assert len(case["clock_ms"]) == 1
        result, clocks = _invoke(engine, component, limits, case["document"],
                                 case["request_json"], case["clock_ms"][0])
        assert isinstance(result, str), (case["name"], result)
        envelope = json.loads(result)
        assert list(envelope) == ["owner_result", "next_document"]
        assert envelope["owner_result"] == case["owner_result"], case["name"]
        assert envelope["next_document"] == case["next_document"], case["name"]
        assert clocks == 1, case["name"]
        counts["accepted"] += 1
    for case in fixture["rejected"]:
        reason, exception, message = SOURCE_ERRORS[case["name"]]
        assert case["python_exception"] == exception and case["python_message"] == message
        assert case["clock_ms"] == []
        result, clocks = _invoke(engine, component, limits, case["document"],
                                 case["request_json"], 1790899200103)
        assert (result, clocks) == (_error(reason), 0), (case["name"], result, clocks)
        counts["rejected"] += 1

    ordinary = fixture["accepted"][0]
    document, request = ordinary["document"], ordinary["request_json"]
    now = ordinary["clock_ms"][0]
    bad_id = json.loads(request)
    bad_id["conversation_id"] = "../invalid"
    big_title = json.loads(request)
    big_title["patch"]["title"] = "x" * 600_000
    # Construct the nonfinite request directly without depending on source whitespace.
    nonfinite = '{"conversation_id":"one","expected_conversation_revision":2,"patch":{"title":NaN}}'
    boundaries = [
        ("invalid-request", document, "null", now, "defaults", "request-invalid", 0),
        ("invalid-identifier", document, _json(bad_id), now, "defaults", "identifier-invalid", 0),
        ("foreign-profile", document, request, now, "other", "requires-legacy-owner", 0),
        ("invalid-document", "{}", request, now, "defaults", "document-invalid", 0),
        ("nonfinite", document, nonfinite, now, "defaults", "requires-legacy-owner", 0),
        ("document-over-limit", document.ljust(MAX_BYTES + 1), request, now, "defaults", "limit", 0),
        ("request-over-limit", document, request.ljust(MAX_BYTES + 1), now, "defaults", "limit", 0),
        ("request-utf8-byte-limit", document, '"' + "あ" * (MAX_BYTES // 3) + '"', now, "defaults", "limit", 0),
        ("output-over-limit", document, _json(big_title), now, "defaults", "limit", 1),
        ("clock-overflow", document, request, 2**64 - 1, "defaults", "limit", 1),
    ]
    linked = next(case for case in fixture["accepted"] if case["name"] == "linked_target")
    for label, field, value, reason in [
        ("context-shape", "version", "other", "context-link-invalid"),
        ("context-identity", "slot", "../bad", "context-identity-invalid"),
        ("context-linkage", "parent_conversation_id", "one", "context-parent-differs"),
    ]:
        state = json.loads(linked["document"])
        state["conversations"]["one"]["context_link"][field] = value
        boundaries.append((label, _json(state), linked["request_json"], now, "defaults", reason, 0))
    for label, doc, req, clock, profile, reason, clock_count in boundaries:
        actual = _invoke(engine, component, limits, doc, req, clock, profile)
        assert actual == (_error(reason), clock_count), (label, actual)
    return {
        "component_sha256": hashlib.sha256(component_path.read_bytes()).hexdigest(),
        "fixture_sha256": FIXTURE_SHA256, "interface": INTERFACE, "operation": OPERATION,
        "original_cases": dict(counts), "boundary_cases": len(boundaries),
        "host_imports": "one current-profile; zero clocks for precondition errors, one for valid ownership; every other import trapped",
        "limits_after_clock": "fallback requires retaining the observed timestamp; not a write or approval permit",
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    parser.add_argument("--report", type=Path)
    arguments = parser.parse_args()
    report = json.dumps(replay(arguments.component), indent=2) + "\n"
    if arguments.report is not None:
        arguments.report.write_text(report)
    print(report, end="")


if __name__ == "__main__":
    main()

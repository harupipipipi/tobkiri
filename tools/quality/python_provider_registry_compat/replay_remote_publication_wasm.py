"""Replay actual post-ACK Registry staging with every other Host capability trapped."""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
from typing import Any

from wasmtime import Config, Engine, Store, StoreContext, WasmtimeError
from wasmtime.component import Component, Linker, Record, Variant

ROOT = Path(__file__).resolve().parents[3]
PACK = ROOT / "packs/local.provider-registry-rust"
INTERFACE = "local:provider-registry/legacy-remote-publication@1.0.0"
OPERATION = "stage-remote"
FIXTURE_SHA256 = "bc2592705ebb0ec8fefe821cfa9536b79133c5f2cd37f84a7949b6c989e2f4c3"
MAX_BYTES = 1024 * 1024
CLOCK_MS = 1796128496000
CODES = {"source-value-error": "invalid", "source-conflict": "conflict", "source-failure": "internal",
         "requires-owner": "unavailable", "limit": "limit-exceeded", "resource": "unavailable", "clock": "unavailable"}


def error(reason: str) -> tuple[str, str]:
    return CODES[reason], "provider-remote-publication-" + reason


def invoke(engine: Engine, component: Component, limits: dict[str, int], prepared: str,
           handle: str, expected: str, document: str | None, clock_ms: int = CLOCK_MS,
           *, expected_fuel_refusal_clocks: int | None = None) -> tuple[Any, int]:
    store = Store(engine)
    store.set_limits(memory_size=limits["memory_mib"] * 1024**2, table_elements=limits["table_elements"])
    store.set_fuel(limits["fuel_per_call"])
    profiles = clocks = 0

    def profile(_store: StoreContext) -> str:
        nonlocal profiles
        profiles += 1
        return "defaults"

    def clock(_store: StoreContext) -> int:
        nonlocal clocks
        clocks += 1
        return clock_ms

    linker = Linker(engine)
    with linker.root() as root:
        with root.add_instance("tobkiri:core/flow@1.2.0") as flow:
            flow.add_func("current-profile", profile)
        with root.add_instance("tobkiri:core/clock@1.2.0") as time:
            time.add_func("now-ms", clock)
    # No credential, storage, observer callback, network or approval is provided.
    linker.define_unknown_imports_as_traps(component)
    instance = linker.instantiate(store, component)
    namespace = instance.get_export_index(store, INTERFACE)
    assert namespace is not None
    slot = instance.get_export_index(store, OPERATION, namespace)
    assert slot is not None
    operation = instance.get_func(store, slot)
    assert operation is not None
    try:
        result = operation(store, prepared, handle, expected, document)
    except WasmtimeError as failure:
        if expected_fuel_refusal_clocks is None:
            raise
        # The component API exposes this trap as WasmtimeError. Demand both
        # the exact runtime terminal cause and exhausted accounting; no other
        # trap or Host exception can satisfy this one stress-case assertion.
        assert type(failure) is WasmtimeError
        assert str(failure).rstrip().endswith("Caused by:\n    wasm trap: all fuel consumed by WebAssembly")
        assert store.get_fuel() == 0
        assert profiles == 1 and clocks == expected_fuel_refusal_clocks, (profiles, clocks)
        return {"capacity": "out-of-fuel", "clock_reads": clocks}, clocks
    operation.post_return(store)
    assert profiles == 1, "one trusted Profile observation required"
    if isinstance(result, Variant):
        assert result.tag in {"ok", "err"}
        result = result.payload
    if isinstance(result, str):
        assert len(result.encode()) <= MAX_BYTES
        return result, clocks
    assert isinstance(result, Record)
    pair = (result.code, result.message)
    assert pair in {error(reason) for reason in CODES}, "open diagnostic escaped WIT"
    return pair, clocks


def replay(component_path: Path, original_root: Path | None = None) -> dict[str, Any]:
    raw = (PACK / "evidence/remote-publication-python.json").read_bytes()
    assert hashlib.sha256(raw).hexdigest() == FIXTURE_SHA256
    fixture = json.loads(raw)
    assert fixture["format"] == "tobkiri.provider-remote-publication.python.v1"
    assert fixture["python_version"] == "3.13.9"
    for source in fixture["sources"]:
        path = source["path"]
        file = (original_root or ROOT) / path
        data = file.read_bytes() if file.is_file() else b""
        if original_root is None and hashlib.sha256(data).hexdigest() != source["sha256"]:
            # Candidate Host code can evolve, while every original source
            # remains bound to the capture commit and its frozen byte hash.
            data = subprocess.check_output(
                ["git", "show", f"{fixture['capture_commit']}:{path}"], cwd=ROOT,
            )
        assert len(data) == source["bytes"], path
        assert hashlib.sha256(data).hexdigest() == source["sha256"], path
    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, component_path)
    limits = json.loads((PACK / "pack.draft.json").read_text())["permissions"]["wasm"]
    counts: Counter[str] = Counter()
    for case in fixture["cases"]:
        if case["host_read_failure"]:
            assert not case["native_eligible"] and case["outcome"]["class"] == "PermissionError"
            assert case["writes"] == 0 and case["clock"] == []
            counts["host_read_failure_not_guest_input"] += 1
            continue
        result, clocks = invoke(engine, component, limits, case["prepared_record"],
                                case["credential_handle"], case["expected_revision"], case["document"])
        if not case["native_eligible"]:
            assert (result, clocks) == (error("requires-owner"), 0), (case["id"], result, clocks)
            counts["explicit_unsupported"] += 1
            continue
        outcome = case["outcome"]
        if outcome["status"] == "ok":
            assert isinstance(result, str), (case["id"], result)
            envelope = json.loads(result)
            assert list(envelope) == ["document", "owner_result"]
            assert envelope["document"] == outcome["document"], case["id"]
            assert envelope["owner_result"] == outcome["owner_result"], case["id"]
            counts["staged_save"] += 1
        else:
            reason = {"ValueError": "source-value-error", "ProviderRegistryConflict": "source-conflict"}.get(outcome["class"], "source-failure")
            assert result == error(reason), (case["id"], result)
            counts[reason] += 1
        assert clocks == len(case["clock"]), (case["id"], clocks)
    assert sum(counts.values()) == 25 and counts["staged_save"] == 9
    first = fixture["cases"][0]
    prepared, handle, expected = first["prepared_record"], first["credential_handle"], first["expected_revision"]
    state = {"version": "rumi.provider-registry.store.v1", "profile_id": "defaults", "revision": 0,
             "providers": {}, "migration": None, "extra": "\n" * 300_000}
    def compact(value: object) -> str:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))

    secret = json.loads(prepared)
    secret["key_value"] = "synthetic-forbidden"
    metadata = json.loads(prepared)
    metadata["metadata"]["api_key"] = "synthetic-forbidden"
    boundaries = [
        ("prepared-over-limit", prepared.ljust(MAX_BYTES + 1), handle, expected, None, CLOCK_MS, "limit", 0),
        ("handle-over-limit", prepared, handle.ljust(MAX_BYTES + 1), expected, None, CLOCK_MS, "limit", 0),
        ("revision-over-limit", prepared, handle, expected.ljust(MAX_BYTES + 1), None, CLOCK_MS, "limit", 0),
        ("document-over-limit", prepared, handle, expected, " " * (MAX_BYTES + 1), CLOCK_MS, "limit", 0),
        ("output-limit-after-clock", prepared, handle, expected, compact(state), CLOCK_MS, "limit", 1),
        ("clock-outside-calendar", prepared, handle, expected, None, 2**64 - 1, "clock", 1),
        ("reject-secret-field", compact(secret), handle, expected, None, CLOCK_MS, "requires-owner", 0),
        ("reject-secret-metadata", compact(metadata), handle, expected, None, CLOCK_MS, "requires-owner", 0),
        ("unchecked-opaque-handle", prepared, "opaque:unchecked", expected, None, CLOCK_MS, "requires-owner", 0),
    ]
    capacity_boundaries = []
    for label, record, ack, revision, document, clock_ms, reason, expected_clocks in boundaries:
        if label == "output-limit-after-clock":
            actual = invoke(engine, component, limits, record, ack, revision, document, clock_ms,
                            expected_fuel_refusal_clocks=1)
            assert actual == ({"capacity": "out-of-fuel", "clock_reads": 1}, 1)
            capacity_boundaries.append({"case": label, "kind": "existing-fuel-cap", "clock_reads": 1,
                                        "fuel_per_call": limits["fuel_per_call"]})
        else:
            actual = invoke(engine, component, limits, record, ack, revision, document, clock_ms)
            assert actual == (error(reason), expected_clocks), (label, actual)
        assert "synthetic-forbidden" not in str(actual)
    return {"component_sha256": hashlib.sha256(component_path.read_bytes()).hexdigest(),
            "fixture_sha256": FIXTURE_SHA256, "interface": INTERFACE, "operation": OPERATION,
            "cases": dict(counts), "boundary_cases": len(boundaries), "capacity_boundaries": capacity_boundaries,
            "exact_scope": "native differential checks source class/message/args; Wasm uses closed class slugs and exact successful JSON/file strings",
            "host_imports": "one Profile; original save clock count; all other imports trapped",
            "remaining_owner": "checked ACK, approval, generation budget, original lock, physical publication, reconciliation and compensation"}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--original-source-root", type=Path)
    args = parser.parse_args()
    report = json.dumps(replay(args.component, args.original_source_root), indent=2) + "\n"
    if args.report is not None:
        args.report.write_text(report)
    print(report, end="")


if __name__ == "__main__":
    main()

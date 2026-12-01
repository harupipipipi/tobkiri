"""Compare the actual model-access CAS component to the original locked owner."""

from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess
from typing import Any

from wasmtime import Config, Engine, Store, StoreContext
from wasmtime.component import Component, Linker, Record, Variant

ROOT = Path(__file__).resolve().parents[3]
PACK = ROOT / "packs/local.provider-registry-rust"
INTERFACE = "local:provider-registry/legacy-model-access-publication@1.0.0"
EXPORT = "stage-model-access"
FIXTURE_SHA = "cf81d0e740d2fc1c01ab5644fb4e50e802dd3a56db04263f7833f1ebf81c1e02"
CLOCK_MS = 1796128496000
MAX_BYTES = 1024 * 1024
CODES = {
    "source-value-error": "invalid",
    "source-conflict": "conflict",
    "source-key-error": "not-found",
    "source-failure": "internal",
    "requires-owner": "unavailable",
    "limit": "limit-exceeded",
    "resource": "unavailable",
    "clock": "unavailable",
}
SOURCE_REASONS = {
    "ValueError": "source-value-error",
    "ProviderRegistryConflict": "source-conflict",
    "KeyError": "source-key-error",
}


def error(reason: str) -> tuple[str, str]:
    """Return the fixed error class and diagnostic exposed at this WIT boundary."""
    return CODES[reason], f"provider-model-access-publication-{reason}"


def invoke(
    engine: Engine,
    component: Component,
    limits: dict[str, int],
    case: dict[str, Any],
    *,
    clock_ms: int = CLOCK_MS,
) -> tuple[str | tuple[str, str], int]:
    """Run one actual component call with only Profile and clock imports."""
    store = Store(engine)
    store.set_limits(
        memory_size=limits["memory_mib"] * 1024**2,
        table_elements=limits["table_elements"],
    )
    store.set_fuel(limits["fuel_per_call"])
    profiles = clocks = 0

    def profile(_store: StoreContext) -> str:
        nonlocal profiles
        profiles += 1
        return case["profile"]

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
    linker.define_unknown_imports_as_traps(component)
    instance = linker.instantiate(store, component)
    namespace = instance.get_export_index(store, INTERFACE)
    assert namespace is not None
    slot = instance.get_export_index(store, EXPORT, namespace)
    assert slot is not None
    operation = instance.get_func(store, slot)
    assert operation is not None
    result = operation(
        store,
        case["provider_instance_id"],
        case["policy"],
        case["expected_revision"],
        case["document"],
    )
    operation.post_return(store)
    assert profiles == 1
    if isinstance(result, Variant):
        assert result.tag in {"ok", "err"}
        result = result.payload
    if isinstance(result, str):
        assert len(result.encode()) <= MAX_BYTES
        return result, clocks
    assert isinstance(result, Record)
    pair = (result.code, result.message)
    assert pair in {error(reason) for reason in CODES}
    return pair, clocks


def original_fixture() -> dict[str, Any]:
    """Bind each captured source to the original commit and verify the producer."""
    raw = (
        PACK / "evidence/legacy-model-access-publication.python.v1.json"
    ).read_bytes()
    assert hashlib.sha256(raw).hexdigest() == FIXTURE_SHA
    fixture = json.loads(raw)
    assert fixture["format"] == "tobkiri.provider-model-access-publication.python.v1"
    assert fixture["python_version"] == "3.13.9"
    assert fixture["network_attempts"] == []
    producer = fixture["producer"]
    assert hashlib.sha256((ROOT / producer["path"]).read_bytes()).hexdigest() == (
        producer["sha256"]
    )
    for source in fixture["sources"]:
        path = ROOT / source["path"]
        data = path.read_bytes() if path.is_file() else b""
        if hashlib.sha256(data).hexdigest() != source["sha256"]:
            data = subprocess.check_output(
                ["git", "show", f"{fixture['capture_commit']}:{source['path']}"],
                cwd=ROOT,
            )
        assert len(data) == source["bytes"], source["path"]
        assert hashlib.sha256(data).hexdigest() == source["sha256"], source["path"]
    return fixture


def replay(component_path: Path) -> dict[str, Any]:
    """Compare successful proposals byte for byte and classify original failures."""
    fixture = original_fixture()
    config = Config()
    config.consume_fuel = True
    engine = Engine(config)
    component = Component.from_file(engine, component_path)
    draft = json.loads((PACK / "pack.draft.json").read_text(encoding="utf-8"))
    limits = draft["permissions"]["wasm"]
    counts: Counter[str] = Counter()
    for case in fixture["cases"]:
        result, clocks = invoke(engine, component, limits, case)
        case_id = case["id"]
        if not case["native_eligible"]:
            assert (result, clocks) == (error("requires-owner"), 0), case_id
            counts["requires-owner"] += 1
            continue
        outcome = case["outcome"]
        assert clocks == len(case["clock"]), case_id
        if outcome["status"] == "ok":
            assert isinstance(result, str), (case_id, result)
            envelope = json.loads(result)
            assert list(envelope) == ["document", "owner_result"], case_id
            assert envelope["document"] == outcome["document"], case_id
            assert envelope["owner_result"] == outcome["owner_result"], case_id
            counts["proposal"] += 1
        else:
            reason = SOURCE_REASONS.get(outcome["class"], "source-failure")
            assert result == error(reason), (case_id, result)
            counts[reason] += 1

    assert counts == {
        "proposal": 9,
        "source-conflict": 1,
        "source-failure": 1,
        "source-key-error": 3,
        "source-value-error": 5,
        "requires-owner": 3,
    }, counts
    base = fixture["cases"][0]
    boundaries = {
        "foreign-profile": ({**base, "profile": "foreign"}, "source-value-error"),
        "noninteger-revision": ({**base, "expected_revision": "4.0"}, "requires-owner"),
        "revision-over-range": (
            {**base, "expected_revision": "9007199254740992"},
            "requires-owner",
        ),
        "document-over-limit": (
            {**base, "document": " " * (MAX_BYTES + 1)},
            "limit",
        ),
    }
    for name, (case, reason) in boundaries.items():
        assert invoke(engine, component, limits, case) == (error(reason), 0), name
    assert invoke(engine, component, limits, base, clock_ms=2**64 - 1) == (
        error("clock"),
        1,
    )
    return {
        "cases": dict(counts),
        "boundaries": len(boundaries) + 1,
        "component_sha256": hashlib.sha256(component_path.read_bytes()).hexdigest(),
        "fixture_sha256": FIXTURE_SHA,
    }


def main() -> None:
    """Run the comparisons using the specified compiled component."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    arguments = parser.parse_args()
    print(json.dumps(replay(arguments.component), sort_keys=True))


if __name__ == "__main__":
    main()

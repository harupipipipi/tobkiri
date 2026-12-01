"""Replay the real pure WIT validator with every imported Host function trapped."""

from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
from typing import Any

from wasmtime import Config, Engine, Store
from wasmtime.component import Component, Linker, Record, Variant

ROOT = Path(__file__).resolve().parents[3]
PACK = ROOT / "packs/local.provider-registry-rust"
INTERFACE = "local:provider-registry/legacy-model-access-effect@1.0.0"
OPERATION = "validate-pending-effect"
FIXTURE_SHA256 = "eb94884de4533b1405ed2c0ce42ccd6ffc8780b5199b77913a0d7f6ccd3c3744"
MAX_ENVELOPE_BYTES = 1024 * 1024
INVALID = ("invalid", "model-access-effect-invalid")
CANONICAL = ("invalid", "model-access-effect-canonical")
LIMIT = ("limit-exceeded", "model-access-effect-input-limit")


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def _invoke(
    engine: Engine,
    component: Component,
    limits: dict[str, int],
    request: str,
    plan: str,
) -> str | tuple[str, str]:
    store = Store(engine)
    store.set_limits(
        memory_size=limits["memory_mib"] * 1024**2,
        table_elements=limits["table_elements"],
    )
    store.set_fuel(limits["fuel_per_call"])
    linker = Linker(engine)
    # No current-profile, clock, storage, capability or callback implementation
    # is installed. Any accidental Host import invocation traps this replay.
    linker.define_unknown_imports_as_traps(component)
    instance = linker.instantiate(store, component)
    namespace = instance.get_export_index(store, INTERFACE)
    assert namespace is not None, "compiled component omitted the private interface"
    index = instance.get_export_index(store, OPERATION, namespace)
    assert index is not None, "compiled component omitted the validator"
    function = instance.get_func(store, index)
    assert function is not None
    result = function(store, request, plan)
    function.post_return(store)
    if isinstance(result, Variant):
        assert result.tag in {"ok", "err"}
        result = result.payload
    if isinstance(result, str):
        assert result == "true", (
            "validator returned replacement DATA or nonliteral truth"
        )
        return result
    assert isinstance(result, Record)
    error = (result.code, result.message)
    assert error in {INVALID, CANONICAL, LIMIT}, "guest exposed an open diagnostic"
    return error


def replay(component_path: Path) -> dict[str, Any]:
    """Check all original cases, independent envelope bounds and closed failures."""
    fixture_bytes = (PACK / "evidence/model-access-effect-python.json").read_bytes()
    assert hashlib.sha256(fixture_bytes).hexdigest() == FIXTURE_SHA256
    fixture = json.loads(fixture_bytes)
    assert fixture["format"] == "tobkiri.model-access-effect.python.v1"
    cases = fixture["cases"]
    assert len(cases) == 35
    draft = json.loads((PACK / "pack.draft.json").read_text(encoding="utf-8"))
    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, component_path)
    counts: Counter[str] = Counter()
    limits = draft["permissions"]["wasm"]
    for case in cases:
        outcome = case["outcome"]
        expected: str | tuple[str, str]
        if outcome["status"] == "ok":
            expected = "true"
            label = "valid"
        elif outcome["class"] == "CanonicalizationError":
            expected = CANONICAL
            label = "canonical"
        else:
            assert outcome["class"] == "ValueError"
            expected = INVALID
            label = "invalid"
        actual = _invoke(
            engine, component, limits, _json(case["request"]), _json(case["plan"])
        )
        assert actual == expected, (case["name"], actual, expected)
        counts[label] += 1
    assert counts == {"valid": 7, "invalid": 26, "canonical": 2}

    ordinary = next(case for case in cases if case["name"] == "ordinary")
    request, plan = _json(ordinary["request"]), _json(ordinary["plan"])
    boundaries = [
        ("request-at-limit", request.ljust(MAX_ENVELOPE_BYTES), plan, "true"),
        ("plan-at-limit", request, plan.ljust(MAX_ENVELOPE_BYTES), "true"),
        (
            "both-at-limit",
            request.ljust(MAX_ENVELOPE_BYTES),
            plan.ljust(MAX_ENVELOPE_BYTES),
            "true",
        ),
        ("request-over-limit", request.ljust(MAX_ENVELOPE_BYTES + 1), plan, LIMIT),
        ("plan-over-limit", request, plan.ljust(MAX_ENVELOPE_BYTES + 1), LIMIT),
        (
            "request-utf8-byte-limit",
            '"' + "あ" * (MAX_ENVELOPE_BYTES // 3) + '"',
            plan,
            LIMIT,
        ),
        ("request-syntax", "{", plan, CANONICAL),
        ("plan-syntax", request, "{", CANONICAL),
        ("request-not-object", "null", plan, INVALID),
        ("plan-not-object", request, "[]", INVALID),
    ]
    for name, request_text, plan_text, expected in boundaries:
        actual = _invoke(engine, component, limits, request_text, plan_text)
        assert actual == expected, (name, actual, expected)
    return {
        "component_sha256": hashlib.sha256(component_path.read_bytes()).hexdigest(),
        "fixture_sha256": FIXTURE_SHA256,
        "interface": INTERFACE,
        "operation": OPERATION,
        "original_cases": dict(counts),
        "boundary_cases": len(boundaries),
        "host_imports": "all trapped; no host functions supplied",
    }


def main() -> None:
    """Run only the specified source-built component and optionally save evidence."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    parser.add_argument("--report", type=Path)
    arguments = parser.parse_args()
    report = replay(arguments.component)
    encoded = json.dumps(report, indent=2) + "\n"
    if arguments.report is not None:
        arguments.report.write_text(encoded, encoding="utf-8")
    print(encoded, end="")


if __name__ == "__main__":
    main()

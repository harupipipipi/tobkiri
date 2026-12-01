"""Freeze the original MCP request, result, and bridge size behavior."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tobkiri_runtime"))
from ecosystem.defaultspack.backend.sandbox.isolation.resources import (  # noqa: E402
    packvm_guest_runner as runner,
)
from ecosystem.rumi_mcp_gateway_pack.runtime import gateway  # noqa: E402


def _call(arguments: dict, **fields: str) -> dict:
    return {
        "connection_id": "mcp_fixture",
        "tool": "fixture:probe/v1",
        "arguments": arguments,
        **fields,
    }


def _prepare(payload: dict) -> tuple[dict, dict]:
    checked = runner._mcp_bridge_payload(payload)
    with patch.object(gateway.secrets, "token_hex", return_value="a" * 48):
        request = gateway.tobkiri_packvm_invoke(gateway.OPERATION_ID, checked)
    return checked, runner._validate_bridge_request(
        request, operation_id=gateway.OPERATION_ID,
    )


def _project(outcome: dict, continuation: dict) -> tuple[dict, dict]:
    outcome = runner._validate_bridge_outcome(outcome)
    result = runner._validate_bridge_result(
        {
            **continuation,
            "kind": runner.PACKVM_BRIDGE_RESULT_KIND,
            "result": outcome,
            "result_digest": runner._bridge_canonical_digest(outcome),
        },
        continuation,
    )
    if len(runner._bridge_canonical_json(result)) > runner.MAX_BRIDGE_RESULT_BYTES:
        raise ValueError("result exceeds the original bridge limit")
    return gateway.tobkiri_packvm_invoke(
        gateway.OPERATION_ID, {"continuation": continuation, "bridge_result": result},
    ), result


def _boundary(size: int, operation: str) -> dict:
    fields = {f"k{index:02}": "" for index in range(64)}
    if operation == "prepare-call":
        payload = _call(fields)
    else:
        payload = {"status": "ok", "value": fields}
    remaining = size - len(runner._bridge_canonical_json(payload))
    for key in fields:
        amount = min(16 * 1024, remaining)
        fields[key] = "q" * amount
        remaining -= amount
    assert remaining == 0 and len(runner._bridge_canonical_json(payload)) == size
    return payload


def _digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def main() -> None:
    """Write deterministic vectors with the genuine Python adapters as the oracle."""
    canonical = runner._bridge_canonical_json
    prepared, bridge = _prepare(_call({}))
    _, result = _project({"status": "ok", "value": {}}, bridge["continuation"])
    request_limit = runner.MAX_BRIDGE_REQUEST_BYTES - (
        len(canonical(bridge)) - len(canonical(prepared))
    )
    result_limit = runner.MAX_BRIDGE_RESULT_BYTES - (
        len(canonical(result)) - len(canonical(result["result"]))
    )
    cases = []
    for name, args in (
        ("empty-arguments", _call({})),
        ("sorted-utf8", _call({"😀": {"z": "\x01", "a": "会話"}, "é": [True, None]})),
        ("largest-safe-integers", _call({"min": -(2**53) + 1, "max": 2**53 - 1})),
        ("longest-name", _call({}, tool="n" * 256)),
        ("longest-key", _call({"町" * 128: "x"})),
        ("deepest-input", _call({"list": [[[[[[[None]]]]]]]})),
        ("missing-field", {"connection_id": "fixture", "tool": "probe"}),
        ("extra-authority-field", {**_call({}), "approved": True}),
        ("bad-connection", _call({}, connection_id="/fixture")),
        ("non-ascii-tool", _call({}, tool="道具")),
        ("overlong-tool", _call({}, tool="n" * 257)),
        ("arguments-array", {**_call({}), "arguments": []}),
        ("float", _call({"fraction": 0.5})),
        ("positive-integer-limit", _call({"value": 2**53})),
        ("negative-integer-limit", _call({"value": -(2**53)})),
        ("empty-key", _call({"": 1})),
        ("overlong-key", _call({"町" * 129: 1})),
        ("too-many-array-items", _call({"list": [None] * 65})),
        ("too-many-object-keys", _call({str(i): i for i in range(65)})),
        ("too-deep", _call({"list": [[[[[[[[None]]]]]]]]})),
    ):
        try:
            value, _ = _prepare(args)
            expected = canonical(value).decode("utf-8")
        except ValueError:
            expected = None
        cases.append(
            {"name": name, "operation": "prepare-call",
             "input": canonical(args).decode("utf-8"), "expected": expected},
        )

    for name, value in (
        ("tool-value", {"status": "ok", "value": {"result": {"z": 1, "a": "🌙"}}}),
        ("empty-value", {"status": "ok", "value": {}}),
        ("tool-error-value", {
            "status": "ok", "value": {"is_error": True, "result": "fixture"},
        }),
        ("redacted-host-error", {
            "status": "error",
            "error": {"code": "CONNECTION_FAILED", "message": "private fixture"},
        }),
        ("array-value", {"status": "ok", "value": []}),
        ("float-value", {"status": "ok", "value": {"number": 1.0}}),
        ("excess-outcome-key", {"status": "ok", "value": {}, "metadata": {}}),
        ("wrong-status", {"status": "success", "value": {}}),
        ("invalid-error-code", {
            "status": "error", "error": {"code": "small", "message": "x"},
        }),
        ("blank-host-error", {
            "status": "error", "error": {"code": "ERROR", "message": "\x1c "},
        }),
        ("unstructured-error", {"status": "error", "error": "private fixture"}),
    ):
        try:
            projected, _ = _project(value, bridge["continuation"])
            expected = canonical(projected).decode("utf-8")
        except ValueError:
            expected = None
        cases.append(
            {"name": name, "operation": "project-result",
             "input": canonical(value).decode("utf-8"), "expected": expected},
        )

    boundaries = []
    for operation, limit in (
        ("prepare-call", request_limit), ("project-result", result_limit),
    ):
        for size in (limit, limit + 1):
            payload = _boundary(size, operation)
            try:
                if operation == "prepare-call":
                    projected, _ = _prepare(payload)
                else:
                    projected, _ = _project(payload, bridge["continuation"])
                expected = _digest(canonical(projected))
            except ValueError:
                expected = None
            assert (expected is not None) == (size == limit)
            boundaries.append(
                {
                    "operation": operation,
                    "input_bytes": size,
                    "expected_sha256": expected,
                },
            )

    print(json.dumps({
        "format": "tobkiri.mcp-gateway-python-oracle/1",
        "python_source": {
            "gateway": _digest(Path(gateway.__file__).read_bytes()),
            "supervisor": _digest(Path(runner.__file__).read_bytes()),
        },
        "cases": cases,
        "boundaries": boundaries,
    }, ensure_ascii=False, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()

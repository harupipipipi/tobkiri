"""Compare import-free Rust Wasm with the sealed Shell classifier."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
from typing import Any

import pytest

from ecosystem.rumi_shell_policy_pack.runtime.policy import tobkiri_packvm_invoke
from tobkiri_host.errors import ProviderExecutionError
from tobkiri_host.wasm_component import PureComponent
from tobkiri_protocol.canonical import canonical_json, strict_loads

OPERATION = "rumi_shell_policy_pack.shell-inspect"
FIXTURE = (
    Path(__file__).resolve().parents[2]
    / "packs/local.shell-policy-python/tests/inspection.json"
)
MEMORY_LIMIT = 64 * 1024 * 1024


@pytest.fixture(scope="module")
def component() -> tuple[bytes, str]:
    """Read only the explicitly selected build artifact."""
    path = os.environ.get("TOBKIRI_TEST_SHELL_POLICY_WASM")
    if not path:
        pytest.skip("set TOBKIRI_TEST_SHELL_POLICY_WASM to the built guest")
    binary = Path(path).read_bytes()
    return binary, "sha256:" + hashlib.sha256(binary).hexdigest()


def test_classifies_frozen_cases_under_64_mib(component: tuple[bytes, str]) -> None:
    raw = FIXTURE.read_bytes()
    assert hashlib.sha256(raw).hexdigest() == (
        "504e542a6e4cec983e402753db7a3bf93a96f394b69400249d353d1e7442edd5"
    )
    inputs = [case["input"] for case in json.loads(raw)["cases"]]
    candidates = [
        {"operation": "classify", **case["payload"]}
        for case in inputs
        if case["operation"] == "classify"
    ]
    assert len(candidates) == 87
    candidates.extend(
        {"operation": "classify", **payload}
        for payload in (
            {"command": ["cat", "文書.txt"], "cwd": "作業場所", "shell": False},
            {"command": ["git", "ﬆatus"], "cwd": {"z": 1, "a": [True, None]}},
            {"command": ["cat", "文:/資料"], "cwd": ".", "shell": False},
            {"command": "lſ\x1f--write", "cwd": "."},
            {"command": r'cat "a\\b"', "cwd": "."},
            {"command": 'cat "unterminated', "cwd": "."},
            {"command": 'cat "missing escape\\', "cwd": "."},
            {"command": ["cat", "a" * (64 * 1024 - 3)], "cwd": "."},
        )
    )
    for index, candidate in enumerate(candidates):
        # The v4 broker sends canonical JSON rather than dict insertion order.
        payload = strict_loads(canonical_json(candidate))
        guest = PureComponent(*component)
        try:
            expected = tobkiri_packvm_invoke(OPERATION, payload)
        except ValueError:
            with pytest.raises(ProviderExecutionError, match="rejected"):
                guest.invoke(OPERATION, payload, memory_bytes=MEMORY_LIMIT)
        else:
            try:
                actual = guest.invoke(OPERATION, payload, memory_bytes=MEMORY_LIMIT)
            except ProviderExecutionError as error:
                error.add_note(f"Shell classification case {index}")
                raise
            assert actual == expected, f"Shell classification case {index}"


def test_full_escaped_shell_arguments_fit_a_finite_native_guest_budget(
    component: tuple[bytes, str],
) -> None:
    """Measure the same 64 MiB guest with fuel reserved for both 64 KiB inputs."""
    from wasmtime import Config, Engine, Store
    from wasmtime.component import Component, Linker, Variant

    payload = {
        "operation": "classify",
        "command": ["cat", "\x01" * (64 * 1024 - 3)],
        "cwd": ".",
        "env": {"LANG": "\x01" * (64 * 1024 - 64)},
        "shell": False,
        "timeout": 30,
    }
    encoded = canonical_json(payload)
    assert 760 * 1024 < len(encoded) < 1024 * 1024
    config = Config()
    config.target = "pulley64"
    config.consume_fuel = True
    engine = Engine(config)
    binary, _digest = component
    guest = Component(engine, binary)
    assert not guest.type.imports(engine)
    store = Store(engine)
    store.set_limits(memory_size=MEMORY_LIMIT, memories=1)
    store.set_fuel(180_000_000)
    instance = Linker(engine).instantiate(store, guest)
    invoke = instance.get_func(store, "invoke")
    assert invoke is not None
    outcome = invoke(store, OPERATION, encoded.decode())
    invoke.post_return(store)
    assert isinstance(outcome, Variant) and outcome.tag == "ok"
    assert strict_loads(outcome.payload) == tobkiri_packvm_invoke(OPERATION, payload)
    assert store.get_fuel() > 0


@pytest.mark.parametrize(
    ("operation", "payload"),
    [
        (OPERATION, {"operation": "tokenize", "command": "pwd"}),
        ("shell.execute", {"operation": "classify", "command": "pwd"}),
    ],
)
def test_wasm_entry_cannot_request_other_operations(
    component: tuple[bytes, str], operation: str, payload: dict[str, Any]
) -> None:
    with pytest.raises(ValueError):
        tobkiri_packvm_invoke(operation, payload)
    with pytest.raises(ProviderExecutionError, match="rejected"):
        PureComponent(*component).invoke(operation, payload, memory_bytes=MEMORY_LIMIT)

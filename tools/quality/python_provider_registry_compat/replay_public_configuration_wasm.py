"""Compare the source-built public Provider WIT export with the frozen Python cases."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any

from wasmtime import Config, Engine, Store, StoreContext
from wasmtime.component import Component, Linker, Record, Variant

ROOT = Path(__file__).resolve().parents[3]
PACK = ROOT / "packs/local.provider-registry-rust"
FLOW = "tobkiri:core/flow@1.2.0"
PUBLIC = "local:provider-registry/legacy-public-configuration-live@1.0.0"


def _replay_case(
    engine: Engine, component: Component, limits: dict[str, int], case: dict[str, Any],
) -> bool:
    store = Store(engine)
    store.set_limits(
        memory_size=limits["memory_mib"] * 1024**2,
        table_elements=limits["table_elements"],
    )
    store.set_fuel(limits["fuel_per_call"])
    documents = iter(case["documents"])
    profile_reads = observations = 0

    def profile(_store: StoreContext) -> str:
        nonlocal profile_reads
        profile_reads += 1
        return "defaults"

    def observe(_store: StoreContext, handle: Record, argument: str) -> str:
        nonlocal observations
        assert handle.id == 1 and argument == "null"
        observations += 1
        document = next(documents)
        raw = None if document is None else json.dumps(document, ensure_ascii=False)
        return json.dumps(raw)

    linker = Linker(engine)
    with linker.root() as root:
        with root.add_instance(FLOW) as flow:
            flow.add_func("current-profile", profile)
            flow.add_func("invoke-callback", observe)
    linker.define_unknown_imports_as_traps(component)
    instance = linker.instantiate(store, component)
    namespace = instance.get_export_index(store, PUBLIC)
    assert namespace is not None
    index = instance.get_export_index(store, "prepare-public", namespace)
    assert index is not None
    function = instance.get_func(store, index)
    assert function is not None

    request = Record()
    source = case["public_request"]
    assert "key_value" not in source
    for field in (
        "connection_name", "protocol", "endpoint",
        "catalog_provider_id", "display_name", "capabilities",
    ):
        setattr(request, field.replace("_", "-"), source.get(field))
    handle = Record()
    handle.id = 1
    result = function(store, request, case["request_digest"], handle)
    function.post_return(store)

    expected = case.get("result_json")
    success = expected is not None
    if isinstance(result, Variant):
        assert result.tag == ("ok" if success else "err"), case["id"]
        result = result.payload
    if success:
        assert isinstance(result, str) and result == expected, case["id"]
    else:
        error = case["error"]
        expected_code = "invalid"
        if error["class"] == "ProviderRegistryConflict":
            expected_code = "conflict"
        elif error["message"] == "provider registry profile binding is invalid":
            expected_code = "denied"
        assert isinstance(result, Record) and result.code == expected_code, case["id"]
    assert profile_reads == 1 and observations == case["reads"], case["id"]
    return success


def main() -> None:
    """Execute the public port with only the Profile and Registry imports."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    arguments = parser.parse_args()
    fixture = PACK / "evidence/public-configuration-prepare-python.json"
    cases = json.loads(fixture.read_text(encoding="utf-8"))["cases"]
    draft = json.loads((PACK / "pack.draft.json").read_text(encoding="utf-8"))
    settings = Config()
    settings.consume_fuel = True
    engine = Engine(settings)
    component = Component.from_file(engine, arguments.component)
    successes = sum(
        _replay_case(engine, component, draft["permissions"]["wasm"], case)
        for case in cases
    )
    assert (successes, len(cases) - successes) == (11, 9)
    print("Source-built Wasm matched 11 exact plans, 9 typed errors and all read counts.")


if __name__ == "__main__":
    main()

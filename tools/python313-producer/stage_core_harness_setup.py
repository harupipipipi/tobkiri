"""Assemble the Core Setup Profile from the installer’s verified assets."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

from harness_native_ci_inputs import (
    CORE_PACK_TOTAL_MAX_BYTES,
    ROOT,
    _physical_fingerprint,
)

sys.path.insert(0, str(ROOT / "tobkiri_runtime"))
from scripts.stage_core_harness_ui import (  # noqa: E402
    PACK_ID as UI,
    build_core_harness_ui,
)

MODEL = "local.model-registry"
PROVIDER = "local.provider-registry"
CONVERSATION = "local.saved-conversation"
LIST_MODELS = f"{MODEL}.legacy-source-settings@1.0"
LIST_CONVERSATIONS = f"{CONVERSATION}.legacy-source-list-presentation@1.0"
GET_CONVERSATION = f"{CONVERSATION}.legacy-source-read@1.0"
LIST_CONNECTIONS = f"{PROVIDER}.legacy-source-settings@1.0"
READ_PORTS = {
    MODEL: (LIST_MODELS,),
    PROVIDER: (LIST_CONNECTIONS,),
    CONVERSATION: (LIST_CONVERSATIONS, GET_CONVERSATION),
}
PROVIDER_RESOURCE = f"{PROVIDER}.resource@1.0"
UI_VERSION = "0.1.2"
RECEIPT_LIMIT = 64 * 1024


def _pin(pack_tool: Path, archive: Path) -> dict[str, str]:
    pack_id, version, manifest_sha256 = subprocess.check_output(
        [pack_tool, "pack", "verify", archive], text=True,
    ).split()
    return {
        "id": pack_id,
        "version": version,
        "sha256": manifest_sha256,
        "source": f"bundled:packs/{archive.name}",
    }


def _registry_pins(
    pack_tool: Path, registry: Path, expected_sha256: str, destination: Path,
) -> list[dict[str, str]]:
    receipt = registry / "receipt.json"
    identity = _physical_fingerprint(receipt, RECEIPT_LIMIT)
    with receipt.open("rb") as stream:
        data = stream.read(RECEIPT_LIMIT + 1)
    if (
        len(data) != identity["bytes"]
        or identity["sha256"] != expected_sha256
        or hashlib.sha256(data).hexdigest() != expected_sha256
    ):
        raise ValueError("Core Setup Registry receipt differs from the installer pin")
    records = json.loads(data)["packs"]
    pins = []
    for pack_id in (MODEL, PROVIDER, CONVERSATION):
        matching = [row for row in records if row["id"] == pack_id]
        if len(matching) != 1 or matching[0]["archive"] != f"{pack_id}.tpk":
            raise ValueError(f"missing or ambiguous Core Setup Registry Pack {pack_id}")
        row = matching[0]
        expected = {
            "bytes": row["archive_bytes"],
            "sha256": row["archive_sha256"].removeprefix("sha256:"),
        }
        source = registry / row["archive"]
        archive = destination / source.name
        if _physical_fingerprint(source, CORE_PACK_TOTAL_MAX_BYTES) != expected:
            raise ValueError(f"Registry archive differs from its receipt: {pack_id}")
        with source.open("rb") as reader, archive.open("xb") as writer:
            remaining = expected["bytes"]
            while remaining:
                block = reader.read(min(64 * 1024, remaining))
                if not block:
                    raise ValueError(f"Registry archive shrank before Setup: {pack_id}")
                writer.write(block)
                remaining -= len(block)
            if reader.read(1):
                raise ValueError(f"Registry archive grew before Setup: {pack_id}")
        if _physical_fingerprint(archive, CORE_PACK_TOTAL_MAX_BYTES) != expected:
            raise ValueError(f"Core Setup copied a different Registry archive: {pack_id}")
        pin = _pin(pack_tool, archive)
        if (pin["id"], pin["version"], pin["sha256"]) != (
            pack_id, row["version"], row["manifest_sha256"],
        ):
            raise ValueError(f"Core Setup manifest differs from Registry: {pack_id}")
        if pack_id in READ_PORTS:
            _require_read_ports(archive, READ_PORTS[pack_id])
        pins.append(pin)
    return pins


def _require_read_ports(archive: Path, required: tuple[str, ...]) -> None:
    # The Core CLI has already verified the archive and its declared WIT.
    with tarfile.open(archive, mode="r:") as pack:
        stream = pack.extractfile("pack.json")
        if stream is None:
            raise ValueError("verified Registry manifest is missing")
        with stream:
            manifest = json.load(stream)
    provides = {
        f"{entry['shape']}@{entry['version']}"
        for entry in manifest["ports"]["provides"]
    }
    if not provides.issuperset(required):
        raise ValueError(f"Registry Pack lacks the required read ports: {archive.name}")


def _read_limits() -> dict:
    return {
        "wasm": {
            "fuel_per_call": 100_000_000,
            "memory_mib": 32,
            "wall_ms": 10_000,
            "table_elements": 10_000,
            "output_bytes": 1_048_576,
        },
        "loops": {
            "max_iterations": 100,
            "max_wall_ms": 10_000,
            "max_cost_units": 10_000,
        },
    }


def _profile(pins: list[dict[str, str]], ui_policy: dict) -> dict:
    execution = _read_limits()
    return {
        "format": "tobkiri.published-profile/1",
        "packs": pins,
        "publishers": {},
        "ceiling": {**execution, "ports": [*ui_policy["ports"], PROVIDER_RESOURCE]},
        "pack_limits": {
            UI: ui_policy,
            MODEL: {**execution, "ports": [PROVIDER_RESOURCE]},
            PROVIDER: execution,
            CONVERSATION: execution,
        },
        "bindings": {f"{PROVIDER}.resource@1": PROVIDER},
        "overlay_order": [],
        "user_overlays": [],
        "startup": {"inputs": [], "ui": UI},
    }


def stage(
    defaultspack: Path, registry: Path, expected_sha256: str,
    pack_tool: Path, output: Path,
) -> None:
    """Publish the authenticated Shell closure beside the Setup component."""
    if output.exists() or output.is_symlink():
        raise ValueError("Core Setup output must be a new directory")
    with tempfile.TemporaryDirectory(
        prefix=".core-setup-", dir=output.parent,
    ) as scratch:
        candidate = Path(scratch) / output.name
        packs = candidate / "packs"
        packs.mkdir(parents=True)
        pins = _registry_pins(pack_tool, registry, expected_sha256, packs)
        archive = packs / f"{UI}.tpk"
        ui_policy = {
            **_read_limits(),
            "ports": [port for reads in READ_PORTS.values() for port in reads],
        }
        build_core_harness_ui(
            defaultspack, archive, version=UI_VERSION, pack_tool=pack_tool,
            permissions=ui_policy,
        )
        ui = _pin(pack_tool, archive)
        if (ui["id"], ui["version"]) != (UI, UI_VERSION):
            raise ValueError("the verified UI archive does not identify the Harness UI")
        definition = _profile([ui, *pins], ui_policy)
        (candidate / "profile.json").write_text(
            json.dumps(definition, indent=2, sort_keys=True) + "\n", encoding="utf-8",
        )
        candidate.rename(output)


def main() -> None:
    """Stage a Profile without loading keys or starting a Session."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--defaultspack", type=Path, required=True)
    parser.add_argument("--registry", type=Path, required=True)
    parser.add_argument("--registry-receipt-sha256", required=True)
    parser.add_argument("--pack-tool", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    stage(
        args.defaultspack, args.registry, args.registry_receipt_sha256,
        args.pack_tool.resolve(), args.output,
    )


if __name__ == "__main__":
    main()

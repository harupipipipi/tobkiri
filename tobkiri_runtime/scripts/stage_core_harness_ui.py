"""Build the Core UI archive from the existing bundled Harness frontend."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from core_runtime.external_pack_catalog_v4 import (  # noqa: E402
    _read_regular_from_root_descriptor,
)
from scripts.compiled_ui_artifacts_v4 import _open_root  # noqa: E402
from scripts.stage_compiled_ui_asset_pack_v4 import (  # noqa: E402
    capture_compiled_ui_assets,
)
from tobkiri_protocol.canonical import canonical_digest  # noqa: E402
from tobkiri_protocol.serialization import parse_json_document  # noqa: E402

PACK_ID = "local.tobkiri-harness-ui"
ENTRY = "ui/shell.html"
INDEX_MAX_BYTES = 256 * 1024


def stage_pack_source(
    defaultspack_root: Path, destination: Path, *, version: str,
    permissions: dict | None = None,
) -> None:
    """Stage exactly the public files pinned by the bundled Application index."""
    descriptor = _open_root(defaultspack_root)
    try:
        raw, _ = _read_regular_from_root_descriptor(
            descriptor, "artifact-index.v4.json", max_file_bytes=INDEX_MAX_BYTES,
        )
    finally:
        os.close(descriptor)
    index = parse_json_document(raw, "pack_artifact_index")
    if index["pack_id"] != "defaultspack":
        raise ValueError("Core Harness UI requires the bundled Defaultspack index")
    body = {key: value for key, value in index.items() if key != "integrity_seal"}
    if index["integrity_seal"]["signed_digest"] != canonical_digest(body):
        raise ValueError("bundled Defaultspack artifact index integrity seal is invalid")
    rows = index["artifacts"]
    if len({entry["path"] for entry in rows}) != len(rows):
        raise ValueError("bundled Defaultspack artifact index repeats a path")
    declared = {
        entry["path"]: entry["digest"]
        for entry in rows
        if entry["role"] == "asset" and entry["path"].startswith("ui/")
    }
    assets = capture_compiled_ui_assets(defaultspack_root / "ui", expected=declared)

    permissions = permissions or {}
    ports = permissions.get("ports", [])
    consumes = [
        {"shape": shape, "version": version, "optional": False}
        for shape, version in (port.rsplit("@", 1) for port in ports)
    ]
    manifest = {
        "format": "tobkiri.pack/1",
        "id": PACK_ID,
        "version": version,
        "publisher_key": None,
        "runtime": {"kind": "data"},
        "shapes": [],
        "ports": {"provides": [], "consumes": consumes, "untyped": []},
        "flows": [],
        "overlays": [],
        "stores": [],
        "permissions": permissions,
        "ui": {"entry": ENTRY, "ports_used": ports},
        "files": [
            {"path": path, "size": len(content), "sha256": declared[path]}
            for path, content in sorted(assets.items())
        ],
    }
    destination.mkdir(mode=0o700)
    for path, content in assets.items():
        file = destination / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(content)
    (destination / "pack.json").write_text(
        json.dumps(manifest, sort_keys=True, indent=2) + "\n", encoding="utf-8",
    )


def build_core_harness_ui(
    source: Path, output: Path, *, version: str, pack_tool: Path,
    permissions: dict | None = None,
) -> None:
    """Use the Core CLI to build and verify a new archive without replacing one."""
    if output.suffix != ".tpk":
        raise ValueError("Core Harness UI output must be a .tpk archive")
    with tempfile.TemporaryDirectory(prefix=".core-harness-ui-", dir=output.parent) as path:
        work = Path(path)
        staged = work / "pack"
        archive = work / "harness-ui.tpk"
        stage_pack_source(source, staged, version=version, permissions=permissions)
        subprocess.run(
            [pack_tool, "pack", "build", staged, "--output", archive], check=True,
        )
        subprocess.run([pack_tool, "pack", "verify", archive], check=True)
        os.link(archive, output, follow_symlinks=False)


def main() -> None:
    """Stage the existing Harness UI for use in a receipt-bound Core Profile."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--pack-tool", type=Path, required=True)
    args = parser.parse_args()
    build_core_harness_ui(
        args.source, args.output, version=args.version, pack_tool=args.pack_tool.resolve(),
    )


if __name__ == "__main__":
    main()

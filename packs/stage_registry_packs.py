"""Assemble the local Registry Wasm Packs with the standard Pack authoring CLI."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
from typing import Any, Mapping

from build import REPO, ROOT, sha256, write_json


# These names are source directories and the exact local Pack identities.
ORIGINAL_PACKS = ("provider-registry", "model-registry", "saved-conversation")
SETTLEMENT_PACK = "saved-turn-runtime"
ORCHESTRATION_PACK = "saved-orchestration"
PROVIDER_ADAPTER_PACK = "provider-adapter"
AI_ROUTING_PACK = "ai-routing"
APPLICATION_PRESENTATION_PACK = "application-presentation"
CONVERSATION_COMPLETE_PACK = "conversation-complete"
WORKFLOW_MESSAGES_PACK = "workflow-messages"
SHELL_POLICY_PACK = "shell-policy"
MCP_GATEWAY_PACK = "mcp-gateway"
MEDIA_INSPECT_PACK = "media-inspect"
UI_MODEL_STATE_PACK = "ui-model-state"
UI_PREFERENCES_PACK = "ui-preferences"
UI_SETTINGS_VIEW_PACK = "ui-settings-view"
CALCULATOR_PACK = "calculator"
SETTLEMENT_PACKS = (*ORIGINAL_PACKS, SETTLEMENT_PACK)
ORCHESTRATION_PACKS = (*SETTLEMENT_PACKS, ORCHESTRATION_PACK)
PROVIDER_ADAPTER_PACKS = (*ORCHESTRATION_PACKS, PROVIDER_ADAPTER_PACK)
AI_ROUTING_PACKS = (*PROVIDER_ADAPTER_PACKS, AI_ROUTING_PACK)
APPLICATION_PRESENTATION_PACKS = (*AI_ROUTING_PACKS, APPLICATION_PRESENTATION_PACK)
CONVERSATION_COMPLETE_PACKS = (
    *APPLICATION_PRESENTATION_PACKS,
    CONVERSATION_COMPLETE_PACK,
)
PACKS = (*CONVERSATION_COMPLETE_PACKS, WORKFLOW_MESSAGES_PACK)
SHELL_POLICY_PACKS = (*PACKS, SHELL_POLICY_PACK)
MCP_GATEWAY_PACKS = (*SHELL_POLICY_PACKS, MCP_GATEWAY_PACK)
MEDIA_INSPECT_PACKS = (*MCP_GATEWAY_PACKS, MEDIA_INSPECT_PACK)
UI_MODEL_STATE_PACKS = (*MEDIA_INSPECT_PACKS, UI_MODEL_STATE_PACK)
UI_PREFERENCES_PACKS = (*UI_MODEL_STATE_PACKS, UI_PREFERENCES_PACK)
UI_SETTINGS_VIEW_PACKS = (*UI_PREFERENCES_PACKS, UI_SETTINGS_VIEW_PACK)
CALCULATOR_PACKS = (*UI_SETTINGS_VIEW_PACKS, CALCULATOR_PACK)
PINNED_VERSIONS = {
    ORCHESTRATION_PACK: "0.1.1",
    PROVIDER_ADAPTER_PACK: "0.3.0",
    AI_ROUTING_PACK: "0.7.0",
    APPLICATION_PRESENTATION_PACK: "0.1.0",
    CONVERSATION_COMPLETE_PACK: "0.1.0",
    WORKFLOW_MESSAGES_PACK: "0.1.0",
    SHELL_POLICY_PACK: "0.1.0",
    MCP_GATEWAY_PACK: "0.1.0",
    MEDIA_INSPECT_PACK: "0.1.0",
    UI_MODEL_STATE_PACK: "0.1.0",
    UI_PREFERENCES_PACK: "0.1.0",
    UI_SETTINGS_VIEW_PACK: "0.1.0",
    CALCULATOR_PACK: "0.1.0",
}
REGISTRY_WIT_PACKS = {APPLICATION_PRESENTATION_PACK, SHELL_POLICY_PACK}
CORE_WIT = REPO / "crates/tobkiri-wit/wit/core-v1-2/core.wit"
PROVIDER_PUBLIC_PREPARE_SHAPE = (
    "local.provider-registry.legacy-public-configuration-live"
)
PROVIDER_PUBLIC_PREPARE_SIDECAR = (
    "wit/legacy-public-configuration-live.shape.json"
)


def _validate_provider_public_prepare(manifest: Mapping[str, Any]) -> None:
    """Require the coherent additive declaration in newly produced archives."""
    shapes = [
        shape for shape in manifest["shapes"]
        if shape["name"] == PROVIDER_PUBLIC_PREPARE_SHAPE
    ]
    provides = [
        port for port in manifest["ports"]["provides"]
        if port["shape"] == PROVIDER_PUBLIC_PREPARE_SHAPE
    ]
    sidecars = [
        entry for entry in manifest["files"]
        if entry["path"] == PROVIDER_PUBLIC_PREPARE_SIDECAR
    ]
    if (
        shapes != [{
            "name": PROVIDER_PUBLIC_PREPARE_SHAPE,
            "version": "1.0",
            "kind": "port",
            "wit": "wit/pack.wit",
        }]
        or provides != [{
            "shape": PROVIDER_PUBLIC_PREPARE_SHAPE,
            "version": "1.0",
            "optional": False,
        }]
        or len(sidecars) != 1
    ):
        raise ValueError(
            "new Provider Registry archive requires the complete "
            "public prepare declaration"
        )


def stage_pack(
    tobkiri: Path, name: str, components: Path, work: Path, output: Path
) -> dict[str, str | int]:
    """Build one archive and return its receipt record."""
    pack_id = f"local.{name}"
    source = ROOT / f"{pack_id}-rust"
    stage = work / pack_id
    dependencies = stage / "wit/deps"
    dependencies.mkdir(parents=True)
    component_name = name.replace("-", "_")
    component = components / f"tobkiri_pack_{component_name}_rust.wasm"
    shutil.copyfile(component, stage / "component.wasm")
    shutil.copyfile(CORE_WIT, dependencies / "core.wit")
    wit = source / (
        "registry-wit" if name in REGISTRY_WIT_PACKS else "wit"
    )
    shutil.copyfile(wit / "pack.wit", stage / "wit/pack.wit")
    for sidecar in sorted(wit.glob("*.shape.json")):
        shutil.copyfile(sidecar, stage / "wit" / sidecar.name)
    if name == "model-registry":
        shutil.copyfile(
            ROOT / "local.provider-registry-rust/wit/pack.wit",
            dependencies / "provider-registry.wit",
        )

    template = source / "pack.draft.json"
    expected_version = json.loads(template.read_bytes())["version"]
    manifest = stage / "pack.json"
    artifact = output / f"{pack_id}.tpk"
    subprocess.run(
        [
            tobkiri, "pack", "manifest", stage, "--template", template,
            "--output", manifest,
        ],
        check=True,
    )
    subprocess.run([tobkiri, "pack", "build", stage, "--output", artifact], check=True)
    verified = subprocess.check_output([tobkiri, "pack", "verify", artifact], text=True)
    verified_id, version, digest = verified.split()
    manifest_bytes = manifest.read_bytes()
    if (
        verified_id != pack_id
        or version != expected_version
        or digest != sha256(manifest_bytes)
    ):
        raise ValueError(f"verified Pack differs from the staged manifest for {pack_id}")
    if name in PINNED_VERSIONS and version != PINNED_VERSIONS[name]:
        raise ValueError(f"verified Pack version is invalid for {pack_id}")
    if name == "provider-registry":
        _validate_provider_public_prepare(json.loads(manifest_bytes))
    archive_digest = hashlib.sha256()
    with artifact.open("rb") as reader:
        while block := reader.read(64 * 1024):
            archive_digest.update(block)
    return {
        "id": pack_id,
        "version": version,
        "archive": artifact.name,
        "archive_bytes": artifact.stat().st_size,
        "archive_sha256": f"sha256:{archive_digest.hexdigest()}",
        "manifest_sha256": digest,
    }


def main() -> None:
    """Stage the selected archives and publish their receipt atomically."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tobkiri", required=True, type=Path)
    parser.add_argument("--components", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--pack", action="append", choices=CALCULATOR_PACKS)
    args = parser.parse_args()
    selected = set(args.pack or ORIGINAL_PACKS)
    receipt_version = 1
    if CALCULATOR_PACK in selected:
        if selected != set(CALCULATOR_PACKS):
            parser.error("the calculator Pack requires the full Registry Pack set")
        receipt_version = 15
    elif UI_SETTINGS_VIEW_PACK in selected:
        if selected != set(UI_SETTINGS_VIEW_PACKS):
            parser.error("the ui-settings-view Pack requires the full Registry Pack set")
        receipt_version = 14
    elif UI_PREFERENCES_PACK in selected:
        if selected != set(UI_PREFERENCES_PACKS):
            parser.error("the ui-preferences Pack requires the full Registry Pack set")
        receipt_version = 13
    elif UI_MODEL_STATE_PACK in selected:
        if selected != set(UI_MODEL_STATE_PACKS):
            parser.error("the ui-model-state Pack requires the full Registry Pack set")
        receipt_version = 12
    elif MEDIA_INSPECT_PACK in selected:
        if selected != set(MEDIA_INSPECT_PACKS):
            parser.error("the media-inspect Pack requires the full Registry Pack set")
        receipt_version = 11
    elif MCP_GATEWAY_PACK in selected:
        if selected != set(MCP_GATEWAY_PACKS):
            parser.error("the mcp-gateway Pack requires the full Registry Pack set")
        receipt_version = 10
    elif SHELL_POLICY_PACK in selected:
        if selected != set(SHELL_POLICY_PACKS):
            parser.error("the shell-policy Pack requires the full Registry Pack set")
        receipt_version = 9
    elif WORKFLOW_MESSAGES_PACK in selected:
        if selected != set(PACKS):
            parser.error(
                "the workflow-messages Pack requires the full Registry Pack set"
            )
        receipt_version = 8
    elif CONVERSATION_COMPLETE_PACK in selected:
        if selected != set(CONVERSATION_COMPLETE_PACKS):
            parser.error("the conversation-complete Pack requires the full Registry Pack set")
        receipt_version = 7
    elif APPLICATION_PRESENTATION_PACK in selected:
        if selected != set(APPLICATION_PRESENTATION_PACKS):
            parser.error("the application-presentation Pack requires the full Registry Pack set")
        receipt_version = 6
    elif AI_ROUTING_PACK in selected:
        if selected != set(AI_ROUTING_PACKS):
            parser.error("the ai-routing Pack requires the full Registry Pack set")
        receipt_version = 5
    elif PROVIDER_ADAPTER_PACK in selected:
        if selected != set(PROVIDER_ADAPTER_PACKS):
            parser.error("the provider-adapter Pack requires the full Registry Pack set")
        receipt_version = 4
    elif ORCHESTRATION_PACK in selected:
        if selected != set(ORCHESTRATION_PACKS):
            parser.error("the orchestration Pack requires the full Registry Pack set")
        receipt_version = 3
    elif SETTLEMENT_PACK in selected:
        if selected != set(SETTLEMENT_PACKS):
            parser.error("the settlement Pack requires the full Registry Pack set")
        receipt_version = 2
    output = args.output.absolute()
    if output.exists() or output.is_symlink():
        parser.error("output must be a new directory")

    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".registry-packs-") as scratch:
        work = Path(scratch)
        archives = work / "archives"
        archives.mkdir()
        records = [
            stage_pack(args.tobkiri.resolve(), name, args.components, work, archives)
            for name in CALCULATOR_PACKS
            if name in selected
        ]
        write_json(
            archives / "receipt.json",
            {"format": f"tobkiri.registry-packs/{receipt_version}", "packs": records},
        )
        archives.rename(output)


if __name__ == "__main__":
    main()

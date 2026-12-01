"""Receipt production retains the current additive Provider declaration."""

from __future__ import annotations

import copy
import hashlib
import importlib
import json
from pathlib import Path
import shutil

import pytest


ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def producer(tmp_path: Path, monkeypatch):
    monkeypatch.syspath_prepend(str(ROOT / "packs"))
    module = importlib.import_module("stage_registry_packs")
    source = ROOT / "packs/local.provider-registry-rust"
    packs = tmp_path / "packs"
    shutil.copytree(source / "wit", packs / source.name / "wit")
    shutil.copyfile(source / "pack.draft.json", packs / source.name / "pack.draft.json")
    monkeypatch.setattr(module, "ROOT", packs)
    components = tmp_path / "components"
    components.mkdir()
    (components / "tobkiri_pack_provider_registry_rust.wasm").write_bytes(b"component")
    work, output = tmp_path / "work", tmp_path / "output"
    work.mkdir()
    output.mkdir()
    state = {"mutate": lambda document: None, "commands": []}

    def run(command, *, check):
        assert check
        state["commands"].append(command)
        directory = Path(command[3])
        if command[2] == "manifest":
            template = Path(command[command.index("--template") + 1])
            document = json.loads(template.read_bytes())
            document["files"] = [
                {
                    "path": name,
                    "sha256": module.sha256((directory / name).read_bytes()),
                    "size": (directory / name).stat().st_size,
                }
                for name in document["files"]
            ]
            state["mutate"](document)
            manifest = Path(command[command.index("--output") + 1])
            manifest.write_text(json.dumps(document, sort_keys=True))
        else:
            assert command[2] == "build"
            artifact = Path(command[command.index("--output") + 1])
            artifact.write_bytes(
                b"archive fixture\n" + (directory / "pack.json").read_bytes()
            )

    def verify(command, *, text):
        assert text and command[2] == "verify"
        manifest = work / "local.provider-registry/pack.json"
        document = json.loads(manifest.read_bytes())
        return f"{document['id']} {document['version']} {module.sha256(manifest.read_bytes())}"

    monkeypatch.setattr(module.subprocess, "run", run)
    monkeypatch.setattr(module.subprocess, "check_output", verify)
    return module, components, work, output, state


def test_provider_stage_copies_current_declaration_and_pins_actual_bytes(producer):
    module, components, work, output, state = producer
    receipt = module.stage_pack(
        Path("tobkiri"), "provider-registry", components, work, output
    )
    staged = work / "local.provider-registry"
    source = module.ROOT / "local.provider-registry-rust"
    assert (staged / "wit/pack.wit").read_bytes() == (
        source / "wit/pack.wit"
    ).read_bytes()
    assert (staged / module.PROVIDER_PUBLIC_PREPARE_SIDECAR).read_bytes() == (
        source / module.PROVIDER_PUBLIC_PREPARE_SIDECAR
    ).read_bytes()
    archive = output / "local.provider-registry.tpk"
    assert receipt == {
        "id": "local.provider-registry",
        "version": json.loads((source / "pack.draft.json").read_bytes())["version"],
        "archive": archive.name,
        "archive_bytes": archive.stat().st_size,
        "archive_sha256": "sha256:" + hashlib.sha256(archive.read_bytes()).hexdigest(),
        "manifest_sha256": module.sha256((staged / "pack.json").read_bytes()),
    }
    assert [command[2] for command in state["commands"]] == ["manifest", "build"]


@pytest.mark.parametrize(
    "mutation",
    [
        "shape_missing",
        "provide_missing",
        "shape_version",
        "provide_version",
        "optional",
        "duplicate_shape",
        "duplicate_provide",
        "wrong_wit",
        "sidecar_missing",
    ],
)
def test_new_provider_stage_rejects_incoherent_public_declaration(producer, mutation):
    module, components, work, output, state = producer

    def mutate(document):
        shapes = document["shapes"]
        provides = document["ports"]["provides"]
        shape = next(
            item
            for item in shapes
            if item["name"] == module.PROVIDER_PUBLIC_PREPARE_SHAPE
        )
        provide = next(
            item
            for item in provides
            if item["shape"] == module.PROVIDER_PUBLIC_PREPARE_SHAPE
        )
        if mutation == "shape_missing":
            shapes.remove(shape)
        elif mutation == "provide_missing":
            provides.remove(provide)
        elif mutation == "shape_version":
            shape["version"] = "1.1"
        elif mutation == "provide_version":
            provide["version"] = "1.1"
        elif mutation == "optional":
            provide["optional"] = True
        elif mutation == "duplicate_shape":
            shapes.append(copy.deepcopy(shape))
        elif mutation == "duplicate_provide":
            provides.append(copy.deepcopy(provide))
        elif mutation == "wrong_wit":
            shape["wit"] = "wit/other.wit"
        else:
            document["files"] = [
                entry
                for entry in document["files"]
                if entry["path"] != module.PROVIDER_PUBLIC_PREPARE_SIDECAR
            ]

    state["mutate"] = mutate
    with pytest.raises(ValueError, match="complete public prepare declaration"):
        module.stage_pack(
            Path("tobkiri"), "provider-registry", components, work, output
        )


def test_provider_stage_rejects_verified_version_different_from_current_draft(producer):
    module, components, work, output, state = producer
    state["mutate"] = lambda document: document.update(version="99.0.0")
    with pytest.raises(ValueError, match="differs from the staged manifest"):
        module.stage_pack(
            Path("tobkiri"), "provider-registry", components, work, output
        )

"""Bind the actual native Harness artifact and current module index for Mac CI.

No artifact is executed here. The Rust consumer must perform Runtime.init and
the original calls under genuine physical-root funding before proving success.
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import sys

from build_native import fingerprint
from harness_native_dependencies import (
    APP_DIAGNOSTIC_FORMAT, DIAGNOSTIC_FORMAT, ENTRYPOINT, METADATA, _read,
    variant, verify_component_receipt,
)
from schema_probe.captured_loader import Tree

ROOT = Path(__file__).resolve().parents[2]
RUNTIME = "tobkiri-ui:harness-native/runtime@1.0.0"
TRANSPORT = "tobkiri-ui:harness-native/transport@1.0.0"
IMPORT = "tobkiri-native:harness/bindings@1.0.0"
NORMAL_SOURCE = "io.tobkiri.harness-native-component-source.v1"
DIAGNOSTIC_SOURCE = "io.tobkiri.harness-native-schema-call-diagnostic-source.v1"
NORMAL_DEPENDENCIES = "tobkiri.harness-native-dependencies/1"
CAPTURED_DATA = "harness_native_dependency_data.py"
CAPTURED_LOADER = "harness_native_captured_loader.py"
PROFILE_SCHEMA_PATHS = {
    version: f"tobkiri_protocol/schemas/profile_{version}.schema.json"
    for version in ("v4", "v5")
}
PROFILE_REFERENCE_IDS = {
    "common": "https://schemas.tobkiri.local/io.tobkiri/common.v1.schema.json",
    "content_projection": (
        "https://schemas.tobkiri.local/io.tobkiri/profile-content-projection.v1.schema.json"
    ),
}
PROFILE_REFERENCE_PATHS = {
    "common": "tobkiri_protocol/schemas/common_v1.schema.json",
    "content_projection": "tobkiri_protocol/schemas/profile_content_projection_v1.schema.json",
}


# The order matches BootstrapProfileSchemas::recovery.
RECOVERY_SCHEMA_IDS = {
    "profile_lock_v4": "profile-lock.v4",
    "profile_lock_v5": "profile-lock.v5",
    "resolved_plan_v1": "resolved-plan.v1",
    "resolved_plan_v2": "resolved-plan.v2",
    "activation_record_v1": "activation-record.v1",
    "activation_record_v2": "activation-record.v2",
    "function_principal_v1": "function-principal.v1",
}
RECOVERY_SCHEMA_PATHS = {
    key: f"tobkiri_protocol/schemas/{key}.schema.json" for key in RECOVERY_SCHEMA_IDS
}
CORE_PROFILE_MAX_BYTES = 1024 * 1024
CORE_PACK_TOTAL_MAX_BYTES = 512 * 1024 * 1024
CORE_PACK_MAX_COUNT = 128
LAUNCHER_RECEIPT_MAX_BYTES = 64 * 1024
CORE_PACK_FILE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,123}\.tpk\Z")


def verify_producer_selection(
    artifact: Path, build: dict, plan: dict, identity: dict, *, diagnostic: bool,
    app_backend: bool = False,
) -> None:
    """Bind this same-run component to its successful producer and all inputs."""
    bundle = artifact.parent.parent
    suffix, name = variant(diagnostic=diagnostic, app_backend=app_backend)
    receipt_path = bundle.parent / "components-build.json"
    fingerprint(receipt_path, 4 * 1024**2)
    receipt = json.loads(receipt_path.read_bytes())
    if (
        receipt.get("format") != f"tobkiri.python313-native-harness-{suffix}/1"
        or receipt.get("outcome") != "success"
        or receipt.get("inputs_unchanged") is not True
        or receipt.get("production_enabled") is not False
        or receipt.get("diagnostic_only", False) is not diagnostic
        or receipt.get("app_schema_backend", False) is not app_backend
        or set(receipt.get("components", {})) != {name}
        or bundle.name != name
    ):
        raise ValueError("native Harness producer selection differs")
    if diagnostic and app_backend and (
        receipt.get("provider_substitution") is not True
        or receipt.get("whole_catalog_acceptance") is not False
    ):
        raise ValueError("App schema diagnostic producer scope differs")
    member = receipt["components"][name]
    source = member["source"]
    inputs = bundle / "inputs"
    metadata = fingerprint(inputs / "python" / METADATA, 4 * 1024**2)
    # Artifact transport preserves file bytes but normalizes producer file modes.
    provenance_file = source["files"]["provenance.json"]
    metadata_file = source["files"]["python/" + METADATA]
    if (
        member["artifact"] != identity
        or member["build_receipt"] != fingerprint(
            artifact.with_name("component.build.json"), 4 * 1024**2
        )
        or {key: provenance_file[key] for key in ("bytes", "sha256")}
        != fingerprint(inputs / "provenance.json")
        or {key: metadata_file[key] for key in ("bytes", "sha256")} != metadata
        or source["source_files"] != plan["sources"]
        or build["compiler_executable_sha256"] != receipt["producer"]["sha256"]
        or build["producer_ci_receipt_sha256"] != receipt["producer_receipt"]["sha256"]
        or plan["entrypoint"] != ENTRYPOINT
    ):
        raise ValueError("native Harness files differ from the successful producer")
    verify_component_receipt(build, source, inputs)
    dependencies = build["harness_native_dependencies"]
    dependency_format = NORMAL_DEPENDENCIES
    if diagnostic:
        dependency_format = APP_DIAGNOSTIC_FORMAT if app_backend else DIAGNOSTIC_FORMAT
    if (
        dependencies.get("format") != dependency_format
        or dependencies.get("diagnostic_only", False) is not diagnostic
        or ("app_schema_backend" in dependencies) is not app_backend
        or dependencies.get("original_source_files_unchanged") is not (not diagnostic and not app_backend)
    ):
        raise ValueError("native Harness dependency mode differs")


def verify_app_source_bindings(
    build: dict, actual: dict, *, diagnostic_sources: dict[str, bytes] | None = None,
) -> None:
    from app_schema_extension_inputs import EXTENSION, PROVIDER_FILES, SOURCE
    from app_schema_extension_inputs import derive_harness_entry, verify_report

    evidence = build["harness_native_dependencies"]["app_schema_backend"]
    report = evidence["extension_build"]
    if evidence.get("validation_results_prepared") is not False:
        raise ValueError("App provider requires live schema evaluation")
    if evidence.get("catalog_document_shapes") is not (diagnostic_sources is None):
        raise ValueError("native catalog shape selection differs from the derived source")
    verify_report(report, ["app-schema-backend"])
    wrapper = derive_harness_entry((SOURCE.parent / "harness_native/entry_wrapper.py").read_bytes())
    expected = {EXTENSION: report["artifact"]["sha256"],
                ENTRYPOINT + ".py": hashlib.sha256(wrapper).hexdigest()}
    expected.update({name: report["source_files"][member]["sha256"]
                     for name, member in PROVIDER_FILES.items()})
    loader = SOURCE.parent / "schema_probe/captured_loader.py"
    expected[CAPTURED_LOADER] = fingerprint(loader)["sha256"]
    for name, digest in expected.items():
        row = actual.get("python/" + name, {})
        if row.get("sha256") != digest or row.get("destination") != name:
            raise ValueError(f"native Harness App dependency differs: {name}")
    if diagnostic_sources is not None:
        if evidence.get("derived_sources") != {
            name: hashlib.sha256(raw).hexdigest()
            for name, raw in diagnostic_sources.items()
        }:
            raise ValueError("native Harness App diagnostic source derivation differs")


def _captured_resources(
    inputs: Path, manifest: list[dict], profile_sources: set[str],
    app_sources: tuple[str, ...],
) -> dict[str, bytes]:
    """Read bounded fixed members from the exact captured-loader input."""
    def row_for(destination: str) -> dict:
        source = "python/" + destination
        rows = [row for row in manifest
                if row["source"] == source or row["destination"] == destination]
        if (len(rows) != 1 or rows[0]["source"] != source
                or rows[0]["destination"] != destination):
            raise ValueError(f"invalid fixed capture source: {destination}")
        return rows[0]

    capture = row_for(CAPTURED_DATA)
    tree = ast.parse(_read(inputs / capture["source"], capture))
    tables = [node.value for node in tree.body if isinstance(node, ast.Assign)
              and any(isinstance(target, ast.Name) and target.id == "FILES"
                      for target in node.targets)]
    if len(tables) != 1 or not isinstance(tables[0], ast.Tuple):
        raise ValueError("native captured DATA must have one literal FILES table")
    wanted = {*profile_sources, *app_sources}
    selected = tuple(ast.literal_eval(row) for row in tables[0].elts
                     if isinstance(row, ast.Tuple) and row.elts
                     and isinstance(row.elts[0], ast.Constant)
                     and row.elts[0].value in wanted)
    if len(selected) != len(wanted) or {row[0] for row in selected} != wanted:
        required = "fixed member" if app_sources else "Profile recovery schema"
        raise ValueError(f"native captured DATA must contain each {required} once")
    resources = Tree(selected, compressed=True)
    result = {}
    for name in wanted:
        row = row_for(name)
        raw, digest = resources.path(name)._read_verified_bytes()
        if not raw or len(raw) != row["bytes"] or digest != row["sha256"]:
            member = "Profile schema" if name in profile_sources else "App source"
            raise ValueError(f"captured {member} differs from original source: {name}")
        result[name] = raw
    return result


def _profile_schema_resources(
    inputs: Path, base: dict[str, bytes], manifest: list[dict], *,
    app_sources: tuple[str, ...] = (),
) -> dict[str, bytes]:
    """Select original Profile schemas and verify the captured App source hooks."""
    paths = {**PROFILE_SCHEMA_PATHS, **PROFILE_REFERENCE_PATHS, **RECOVERY_SCHEMA_PATHS}
    schema_ids = {
        **PROFILE_REFERENCE_IDS,
        **{key: f"https://schemas.tobkiri.local/io.tobkiri/{name}.schema.json"
           for key, name in RECOVERY_SCHEMA_IDS.items()},
    }
    captured = _captured_resources(inputs, manifest, set(paths.values()), app_sources)
    result = {}
    for key, name in paths.items():
        raw = captured[name]
        if raw != base.get("python/" + name):
            raise ValueError(f"captured Profile schema differs from original source: {name}")
        if key in schema_ids:
            document = json.loads(raw)
            if (not isinstance(document, dict)
                    or document.get("$id") != schema_ids[key]):
                raise ValueError(f"captured Profile recovery schema has an unexpected $id: {name}")
        result[key] = raw
    return result


def _rust_profile_schemas(component_sha256: str, schemas: dict[str, bytes]) -> bytes:
    """Write immutable Rust literals without source-language string ambiguities."""
    def literal(raw: bytes) -> str:
        chunks = ["".join(f"\\x{byte:02x}" for byte in raw[start:start + 20])
                  for start in range(0, len(raw), 20)]
        return 'b"' + "\\\n        ".join(chunks) + '"'

    lines = [
        "\npub static PROFILE_SCHEMAS: BootstrapProfileSchemas = BootstrapProfileSchemas {",
        f'    component_sha256: "sha256:{component_sha256}",',
        *(f"    {version}: {literal(schemas[version])}," for version in PROFILE_SCHEMA_PATHS),
        "    references: Some([",
        *(f"        {literal(schemas[key])}," for key in PROFILE_REFERENCE_PATHS),
        "    ]),",
        "    recovery: Some([",
        *(f"        {literal(schemas[key])}," for key in RECOVERY_SCHEMA_PATHS),
        "    ]),",
    ]
    return ("\n".join([*lines, "};", ""])).encode("ascii")


def _profile_schema_receipt(schemas: dict[str, bytes]) -> dict:
    def row(key: str) -> dict[str, str]:
        raw = schemas[key]
        return {"sha256": hashlib.sha256(raw).hexdigest(), "content": raw.decode("utf-8")}

    return {
        **{version: row(version) for version in PROFILE_SCHEMA_PATHS},
        "references": {key: row(key) for key in PROFILE_REFERENCE_PATHS},
        "recovery": {key: row(key) for key in RECOVERY_SCHEMA_PATHS},
    }


def _serialize_launcher_component_receipt(document: dict) -> bytes:
    """Serialize Launcher receipts with the stable bytes used by their pin."""
    return (json.dumps(document, sort_keys=True) + "\n").encode("utf-8")


def _core_bound_launcher_component_receipt(
    v3_document: dict,
    core_profile: dict,
    expected_v3_sha256: str,
) -> bytes:
    """Verify the independent v3 pin before extending it into its paired v4."""
    if v3_document.get("format") != "io.tobkiri.launcher-setup-component.v3":
        raise ValueError("Core Setup requires the app-backend v3 Launcher receipt")
    v3_bytes = _serialize_launcher_component_receipt(v3_document)
    if hashlib.sha256(v3_bytes).hexdigest() != expected_v3_sha256:
        raise ValueError("Core Setup v3 Launcher receipt differs from its verified pin")
    v4_document = dict(v3_document)
    v4_document["format"] = "io.tobkiri.launcher-setup-component.v4"
    v4_document["core_profile"] = core_profile
    v4_bytes = _serialize_launcher_component_receipt(v4_document)
    if len(v4_bytes) > LAUNCHER_RECEIPT_MAX_BYTES:
        raise ValueError("Core Setup launcher receipt exceeds 64 KiB")
    return v4_bytes


def _physical_directory(path: Path) -> None:
    """Require a fixed directory path with no symlink or path alias."""
    try:
        metadata = path.lstat()
    except OSError as error:
        raise ValueError(f"physical Core Setup directory required: {path}") from error
    if (not stat.S_ISDIR(metadata.st_mode)
            or path.resolve(strict=True) != path):
        raise ValueError(f"physical Core Setup directory required: {path}")


def _physical_fingerprint(path: Path, maximum: int) -> dict:
    """Stream a bounded physical regular file and reject aliases or mutation."""
    if maximum < 1:
        raise ValueError("no Core Setup archive bytes remain")
    if path.resolve(strict=True) != path:
        raise ValueError(f"physical Core Setup file required: {path}")
    before = path.lstat()
    if not stat.S_ISREG(before.st_mode) or before.st_nlink != 1:
        raise ValueError(f"unaliased regular Core Setup file required: {path}")

    def identity(metadata: os.stat_result) -> tuple[int, ...]:
        return (
            metadata.st_dev, metadata.st_ino, metadata.st_size,
            metadata.st_mtime_ns, metadata.st_ctime_ns, metadata.st_nlink,
        )

    original = identity(before)
    flags = os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK
    try:
        descriptor = os.open(path, flags)
    except OSError as error:
        raise ValueError(f"physical Core Setup file required: {path}") from error
    try:
        opened = os.fstat(descriptor)
        if not stat.S_ISREG(opened.st_mode) or identity(opened) != original:
            raise ValueError(f"Core Setup file changed or is aliased: {path}")

        digest = hashlib.sha256()
        size = 0
        with os.fdopen(descriptor, "rb", buffering=0, closefd=False) as stream:
            while True:
                data = stream.read(min(64 * 1024, maximum - size + 1))
                if not data:
                    break
                size += len(data)
                if size > maximum:
                    raise ValueError("Core Setup file size bound exceeded")
                digest.update(data)

        after_descriptor = os.fstat(descriptor)
        after_path = path.lstat()
        if (not stat.S_ISREG(after_descriptor.st_mode)
                or not stat.S_ISREG(after_path.st_mode)
                or after_descriptor.st_nlink != 1 or after_path.st_nlink != 1
                or identity(after_descriptor) != original
                or identity(after_path) != original
                or path.resolve(strict=True) != path
                or size != after_descriptor.st_size or size == 0):
            raise ValueError(f"Core Setup file changed or is aliased: {path}")
        return {"bytes": size, "sha256": digest.hexdigest()}
    finally:
        os.close(descriptor)


def _core_setup_receipt(artifact: Path) -> dict:
    """Return a bounded, deterministic pin for the sibling Core Setup closure."""
    root = artifact.parent / "core-setup"
    packs_root = root / "packs"
    _physical_directory(root)
    _physical_directory(packs_root)

    profile = _physical_fingerprint(root / "profile.json", CORE_PROFILE_MAX_BYTES)

    pack_paths = []
    for path in packs_root.iterdir():
        name = path.name
        # Catch extension case aliases too; the receipt contract requires a
        # lowercase .tpk suffix and ASCII names on case-insensitive filesystems.
        if name.lower().endswith(".tpk"):
            if not CORE_PACK_FILE.fullmatch(name):
                raise ValueError(f"unsafe Core Pack filename: {name}")
            if len(pack_paths) >= CORE_PACK_MAX_COUNT:
                raise ValueError("Core Setup requires between 1 and 128 Pack archives")
            pack_paths.append(path)
    pack_paths.sort(key=lambda path: path.name)
    if not 1 <= len(pack_paths) <= CORE_PACK_MAX_COUNT:
        raise ValueError("Core Setup requires between 1 and 128 Pack archives")

    seen_names: set[str] = set()
    seen_files: set[tuple[int, int]] = set()
    total_bytes = 0
    packs = []
    for path in pack_paths:
        name = path.name
        folded = name.lower()
        if folded in seen_names:
            raise ValueError("Core Pack filenames have a case-insensitive alias")
        seen_names.add(folded)
        metadata = path.lstat()
        file_identity = (metadata.st_dev, metadata.st_ino)
        if file_identity in seen_files:
            raise ValueError("Core Pack files have a physical alias")
        seen_files.add(file_identity)
        remaining = CORE_PACK_TOTAL_MAX_BYTES - total_bytes
        identity = _physical_fingerprint(path, remaining)
        total_bytes += identity["bytes"]
        packs.append({"file": name, **identity})

    return {**profile, "packs": packs}


def bind(
    artifact: Path, output: Path, github_env: Path, *,
    schema_call_diagnostic: bool = False,
    app_backend: bool = False,
    bundle_core_setup_sha256: str | None = None,
) -> dict:
    """Verify immutable source/build identities and emit data-only Rust bindings."""
    if type(schema_call_diagnostic) is not bool or type(app_backend) is not bool:
        raise TypeError("native Harness binding requires explicit variant booleans")
    if (bundle_core_setup_sha256 is not None
            and type(bundle_core_setup_sha256) is not str):
        raise TypeError("Core Setup requires a pinned v3 Launcher receipt SHA-256")
    if (bundle_core_setup_sha256 is not None
            and re.fullmatch(r"[0-9a-f]{64}", bundle_core_setup_sha256) is None):
        raise ValueError("Core Setup requires a lowercase v3 Launcher receipt SHA-256")
    if (bundle_core_setup_sha256 is not None
            and (not app_backend or schema_call_diagnostic)):
        raise ValueError(
            "Core Setup bundling requires the ordinary App-backend variant"
        )
    if sys.platform != "darwin" or os.environ.get("GITHUB_ACTIONS") != "true":
        raise ValueError("native Harness inputs are restricted to actual Mac CI")
    if not artifact.is_absolute() or artifact.resolve(strict=True) != artifact:
        raise ValueError("physical component artifact required")
    build_path = artifact.with_name("component.build.json")
    inputs = artifact.parent.parent / "inputs"
    for name in ("plan.json", "provenance.json"):
        fingerprint(inputs / name, 4 * 1024**2)
    fingerprint(build_path, 4 * 1024**2)
    build = json.loads(build_path.read_bytes())
    raw_plan = (inputs / "plan.json").read_bytes()
    plan = json.loads(raw_plan)
    identity = fingerprint(artifact, 32 * 1024**2)
    if (identity["bytes"] == 0
            or build["format"] != "tobkiri.component-build/2"
            or build["world"] != "harness-native"
            or plan["world"] != "harness-native"
            or build["artifact_sha256"] != identity["sha256"]
            or build["artifact_bytes"] != identity["bytes"]
            or build["build_plan_sha256"] != hashlib.sha256(raw_plan).hexdigest()
            or build["imports"] != [IMPORT]
            or build["exports"] != [RUNTIME, TRANSPORT]
            or build["production_enabled"] is not False):
        raise ValueError("actual native Harness artifact/source/ABI differs")
    previous = sys.path[:]
    sys.path.insert(0, str(ROOT / "scripts/wasm"))
    try:
        import stage_harness_native as stage

        base = (stage.captured(schema_call_diagnostic=True)
                if schema_call_diagnostic else stage.captured())
    finally:
        sys.path[:] = previous
    provenance = (inputs / "provenance.json").read_bytes()
    if provenance != base["provenance.json"]:
        raise ValueError("native Harness provenance differs from the selected source")
    derived = json.loads(provenance)
    if derived.get("format") != (DIAGNOSTIC_SOURCE if schema_call_diagnostic else NORMAL_SOURCE):
        raise ValueError("native Harness source mode differs")
    original_plan = (json.dumps(stage.plan_for(base), sort_keys=True, indent=2) + "\n").encode()
    diagnostic_sources = None
    captured_app_sources = ()
    if app_backend:
        from app_schema_extension_inputs import (
            EXTENSION, PROVIDER_FILES, derive_harness_sources,
        )

        changes = derive_harness_sources(
            {name.removeprefix("python/"): raw for name, raw in base.items()},
            catalog_shapes=not schema_call_diagnostic,
        )
        base.update({"python/" + name: raw for name, raw in changes.items()})
        captured_app_sources = (
            *changes, *PROVIDER_FILES, ENTRYPOINT + ".py", CAPTURED_LOADER,
        )
        if schema_call_diagnostic:
            from harness_native.schema_diagnostic_stage import HELPER

            diagnostic_sources = changes
            captured_app_sources += (HELPER.removeprefix("python/"),)
    diagnostic_contract = None
    if schema_call_diagnostic:
        diagnostic_contract = derived.get("checkpoint_contract", {})
        if (derived.get("diagnostic_only") is not True
                or derived.get("original_source_files_unchanged") is not False
                or derived.get("other_original_members_unchanged") is not True
                or diagnostic_contract.get("tag_count") != 69
                or len(diagnostic_contract.get("schema_tags", [])) != 69
                or diagnostic_contract.get("maximum_sequence") != 139
                or diagnostic_contract.get("overflow_sequence") != 140
                or diagnostic_contract.get("overflow_notification_limit") != 1
                or derived.get("production_enabled") is not False):
            raise ValueError("explicit bounded schema diagnostic source required")
    actual = {row["source"]: row for row in plan["sources"]}
    if len(actual) != len(plan["sources"]):
        raise ValueError("duplicate actual component input")
    for name, data in base.items():
        if name == "provenance.json":
            continue
        row = actual.get(name)
        if (row is None or row["sha256"] != hashlib.sha256(data).hexdigest()
                or row["destination"] != name.removeprefix("python/")):
            raise ValueError(f"actual component lacks current original source: {name}")
    verify_producer_selection(artifact, build, plan, identity, diagnostic=schema_call_diagnostic,
                              app_backend=app_backend)
    dependencies = build["harness_native_dependencies"]
    if app_backend:
        verify_app_source_bindings(build, actual, diagnostic_sources=diagnostic_sources)
        (extension,) = [
            row for row in build["source_manifest"]
            if row["source"] == "python/" + EXTENSION
        ]
        app_artifact = dependencies["app_schema_backend"]["extension_build"]["artifact"]
        if extension["bytes"] != app_artifact["bytes"]:
            raise ValueError("native Harness App extension size differs")
    if schema_call_diagnostic and app_backend and (
        dependencies.get("schema_diagnostic_source_sha256") != hashlib.sha256(provenance).hexdigest()
        or dependencies.get("source_index") != derived["source_index"]
        or dependencies.get("validation_derivation") != derived["validation_derivation"]
        or dependencies.get("checkpoint_contract") != diagnostic_contract
        or dependencies.get("staged_source_files_unchanged") is not False
        or dependencies.get("other_original_members_unchanged") is not True
        or dependencies.get("provider_substitution") is not True
        or dependencies.get("whole_catalog_acceptance") is not False
    ):
        raise ValueError("native Harness combined diagnostic provenance differs")
    if dependencies["original_plan_sha256"] != hashlib.sha256(
        original_plan
    ).hexdigest():
        raise ValueError("native Harness original source plan differs")
    profile_schemas = _profile_schema_resources(
        inputs, base, build["source_manifest"],
        app_sources=captured_app_sources,
    )
    tree = ast.parse(base["python/harness_native_source_index.py"])
    index = {row.targets[0].id: ast.literal_eval(row.value)
             for row in tree.body if isinstance(row, ast.Assign)}
    modules = {row[0]: row for row in index["MODULES"]}
    selected = []
    for name in index["PATH_MODULES"]:
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*", name):
            raise ValueError("invalid fixed module name")
        row = modules[name]
        relative = row[1].removeprefix("tobkiri_runtime/")
        path = PurePosixPath(relative)
        if (not relative.isascii() or path.is_absolute()
                or path.as_posix() != relative or any(p in (".", "..") for p in path.parts)
                or any(c in relative for c in "\\\0:\r\n")):
            raise ValueError("invalid fixed module resource path")
        selected.append((name, relative))
    if not selected or len(selected) > 128 or len(set(selected)) != len(selected):
        raise ValueError("invalid original module binding inventory")
    header = (
        "// Generated data from the hash-bound actual component source index.\n"
        "pub static INDEX: BootstrapModuleIndex = BootstrapModuleIndex {\n"
        f"    sha256: {json.dumps(index['INDEX_SHA256'])},\n    modules: &[\n"
        + "".join("        BootstrapModule { module: " + json.dumps(name)
                  + ", relative_file: " + json.dumps(relative) + " },\n"
                  for name, relative in selected)
        + "    ],\n};\n"
    ).encode() + _rust_profile_schemas(identity["sha256"], profile_schemas)
    if diagnostic_contract is not None:
        header += (
            '#[cfg(feature = "catalog-diagnostics-ci")]\n'
            'pub const CI_SCHEMA_TAG_COUNT: usize = 69;\n'
            '#[cfg(feature = "catalog-diagnostics-ci")]\n'
            f'pub const CI_SCHEMA_APP_BACKEND: bool = {str(app_backend).lower()};\n'
        ).encode()

    launcher_receipt = None
    launcher_receipt_bytes = None
    if not schema_call_diagnostic:
        # Data only. A separately pinned copy of this receipt can be consumed
        # by the Launcher build; this CI verification does not enable release.
        receipt_version = "v3" if app_backend else "v2"
        receipt_document = {
            "format": f"io.tobkiri.launcher-setup-component.{receipt_version}",
            "component": identity,
            "source_index_sha256": index["INDEX_SHA256"],
            "modules": [
                {"module": module, "relative_file": relative}
                for module, relative in selected
            ],
            "profile_schemas": _profile_schema_receipt(profile_schemas),
        }
        if bundle_core_setup_sha256 is not None:
            launcher_receipt_bytes = _core_bound_launcher_component_receipt(
                receipt_document, _core_setup_receipt(artifact),
                bundle_core_setup_sha256,
            )
        else:
            launcher_receipt_bytes = _serialize_launcher_component_receipt(
                receipt_document,
            )
        launcher_receipt = output / "launcher-component.json"

    if not output.is_absolute() or output.parent.resolve(strict=True) != output.parent:
        raise ValueError("new physical output directory required")
    output.mkdir(mode=0o700)
    index_path = output / "module-index.rs"
    index_path.write_bytes(header)
    if launcher_receipt is not None and launcher_receipt_bytes is not None:
        launcher_receipt.write_bytes(launcher_receipt_bytes)
    env = {
        "TOBKIRI_TEST_NATIVE_HARNESS_COMPONENT": str(artifact),
        "TOBKIRI_TEST_NATIVE_HARNESS_COMPONENT_SHA256": identity["sha256"],
        "TOBKIRI_HARNESS_NATIVE_MODULE_INDEX_RS": str(index_path),
        "TOBKIRI_TEST_NATIVE_HARNESS_RUNTIME_ROOT": str(ROOT / "tobkiri_runtime"),
        "TOBKIRI_TEST_NATIVE_HARNESS_CI": "1",
    }
    if schema_call_diagnostic:
        env["TOBKIRI_TEST_NATIVE_HARNESS_SCHEMA_DIAGNOSTIC"] = "1"
    if any("\n" in value or "\r" in value for value in env.values()):
        raise ValueError("native input path cannot contain an environment delimiter")
    report = {
        "format": "io.tobkiri.harness-native-ci-inputs.v1",
        "component": identity, "source_plan": fingerprint(inputs / "plan.json"),
        "source_index_sha256": index["INDEX_SHA256"], "module_anchors": len(selected),
        "native_rust_index": fingerprint(index_path), "current_sources_verified": True,
        "component_init_verified": False, "production_enabled": False,
        "producer_selection_verified": True,
    }
    if launcher_receipt is not None:
        report["launcher_component_receipt"] = fingerprint(launcher_receipt)
    if diagnostic_contract is not None:
        report.update({
            "schema_call_diagnostic": True,
            "original_source_files_unchanged": False,
            "actual_derived_source_index_verified": True,
            "diagnostic_source_provenance": fingerprint(inputs / "provenance.json"),
            "checkpoint_contract": diagnostic_contract,
            "whole_catalog_acceptance": False,
        })
    if app_backend:
        report.update(app_schema_backend=True, original_source_files_unchanged=False,
                      actual_derived_source_index_verified=True, whole_catalog_acceptance=False)
        if schema_call_diagnostic:
            report["app_schema_extension"] = dependencies["app_schema_backend"]["extension_build"]["artifact"]
    (output / "inputs.json").write_text(json.dumps(report, indent=2) + "\n")
    with github_env.open("a", encoding="utf-8") as stream:
        for name, value in env.items():
            stream.write(f"{name}={value}\n")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifact", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--github-env", type=Path, required=True)
    parser.add_argument("--schema-call-diagnostic", action="store_true")
    parser.add_argument("--app-backend", action="store_true")
    parser.add_argument("--bundle-core-setup", metavar="VERIFIED_V3_SHA256")
    args = parser.parse_args()
    print(json.dumps(bind(
        args.artifact, args.output, args.github_env,
        schema_call_diagnostic=args.schema_call_diagnostic,
        app_backend=args.app_backend,
        bundle_core_setup_sha256=args.bundle_core_setup,
    ), sort_keys=True))

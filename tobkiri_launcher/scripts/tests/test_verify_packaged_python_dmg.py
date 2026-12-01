from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import plistlib
import shutil
import stat
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

import pytest


SCRIPT = Path(__file__).resolve().parents[1] / "verify_packaged_python_dmg.py"
ROOT = SCRIPT.parents[2]
BUILDER_SCRIPT = ROOT / ".github/scripts/build_sealed_python_environment.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("verify_packaged_python_dmg", SCRIPT)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {SCRIPT}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


MODULE = _load_module()


def _load_builder():
    spec = importlib.util.spec_from_file_location(
        "verify_dmg_sealed_python_builder", BUILDER_SCRIPT
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {BUILDER_SCRIPT}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


BUILDER = _load_builder()


def _write_executable(path: Path, contents: str) -> None:
    path.write_text(contents, encoding="utf-8")
    path.chmod(0o755)


def _fake_tools(root: Path, mode: str, monkeypatch: pytest.MonkeyPatch) -> Path:
    bin_dir = root / "bin"
    bin_dir.mkdir()
    state = root / "hdiutil-state.json"
    state.write_text(json.dumps({"commands": []}), encoding="utf-8")
    victim = root / "external-victim"
    victim.mkdir()
    (victim / "keep.txt").write_text("keep", encoding="utf-8")
    _write_executable(
        bin_dir / "hdiutil",
        """#!/usr/bin/env python3
import json
import os
import plistlib
import sys
from pathlib import Path

state_path = Path(os.environ["FAKE_HDIUTIL_STATE"])
state = json.loads(state_path.read_text(encoding="utf-8"))
state["commands"].append(sys.argv[1:])
state_path.write_text(json.dumps(state), encoding="utf-8")
if sys.argv[1] == "detach":
    raise SystemExit(0)
mountpoint = Path(sys.argv[sys.argv.index("-mountpoint") + 1])
mode = os.environ["FAKE_HDIUTIL_MODE"]
if mode == "root_symlink":
    mountpoint.rmdir()
    mountpoint.symlink_to(Path(os.environ["FAKE_EXTERNAL_VICTIM"]), target_is_directory=True)
elif mode in {"root_replace", "wrong_device"}:
    mountpoint.rename(mountpoint.with_name(mountpoint.name + ".original"))
    mountpoint.mkdir()
elif mode == "ancestor_swap":
    parent = mountpoint.parent
    parent.rename(parent.with_name(parent.name + ".original"))
    parent.mkdir()
device = "/dev/disk0" if mode == "wrong_device" else "/dev/disk999"
payload = {"system-entities": [{"dev-entry": device, "mount-point": str(mountpoint)}]}
sys.stdout.buffer.write(plistlib.dumps(payload))
""",
    )
    _write_executable(bin_dir / "codesign", "#!/bin/sh\nexit 0\n")
    monkeypatch.setenv("PATH", f"{bin_dir}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.setenv("FAKE_HDIUTIL_STATE", os.fspath(state))
    monkeypatch.setenv("FAKE_HDIUTIL_MODE", mode)
    monkeypatch.setenv("FAKE_EXTERNAL_VICTIM", os.fspath(victim))
    return state


def _fake_mount(
    tmp_path: Path, mode: str, monkeypatch: pytest.MonkeyPatch
) -> tuple[object, Path, Path]:
    state = _fake_tools(tmp_path, mode, monkeypatch)
    parent = tmp_path / "mount-parent"
    parent.mkdir()
    dmg = tmp_path / "fixture.dmg"
    dmg.write_bytes(b"fixture")
    mount = MODULE.MountedDmg(dmg, temporary_parent=parent)
    return mount, state, tmp_path / "external-victim"


def _close_failed_fake_mount(mount: object) -> None:
    mount.close()


def test_var_system_alias_is_canonicalized_before_mountpoint_creation() -> None:
    canonical = MODULE.canonical_temporary_parent(Path("/var"))
    assert canonical == Path("/var").resolve(strict=True)
    assert canonical.resolve(strict=True) == canonical


def test_unapproved_symlinked_temporary_parent_is_rejected(tmp_path: Path) -> None:
    real = tmp_path / "real"
    real.mkdir()
    alias = tmp_path / "alias"
    alias.symlink_to(real, target_is_directory=True)

    with pytest.raises(MODULE.DmgVerificationError, match="unapproved symlink"):
        MODULE.canonical_temporary_parent(alias)


def test_attach_plist_requires_exact_canonical_mountpoint(tmp_path: Path) -> None:
    canonical = tmp_path / "mount"
    canonical.mkdir()
    payload = plistlib.dumps(
        {
            "system-entities": [
                {"dev-entry": "/dev/disk42s1", "mount-point": str(canonical)}
            ]
        }
    )
    assert MODULE._device_from_attach_plist(payload, canonical) == Path("/dev/disk42s1")

    alias = tmp_path / "alias"
    alias.symlink_to(canonical, target_is_directory=True)
    with pytest.raises(MODULE.DmgVerificationError, match="exactly one"):
        MODULE._device_from_attach_plist(payload, alias)


def test_attach_retries_only_bounded_resource_unavailability(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dmg = tmp_path / "fixture.dmg"
    dmg.write_bytes(b"fixture")
    parent = tmp_path / "mount-parent"
    parent.mkdir()
    mount = MODULE.MountedDmg(dmg, temporary_parent=parent)
    device = Path("/dev/disk999")
    payload = plistlib.dumps(
        {
            "system-entities": [
                {
                    "dev-entry": os.fspath(device),
                    "mount-point": os.fspath(mount.path),
                }
            ]
        }
    )
    results = iter(
        [
            subprocess.CompletedProcess(
                [],
                1,
                stdout=b"",
                stderr=b"Resource temporarily unavailable\n",
            ),
            subprocess.CompletedProcess([], 0, stdout=payload, stderr=b""),
        ]
    )
    calls: list[tuple[object, ...]] = []
    sleeps: list[float] = []
    monkeypatch.setattr(
        MODULE,
        "_run",
        lambda *args, **kwargs: calls.append((*args, kwargs)) or next(results),
    )
    monkeypatch.setattr(MODULE.time, "sleep", sleeps.append)
    monkeypatch.setattr(
        MODULE.MountedDmg,
        "_bind_mounted_path",
        lambda self, candidate: setattr(self, "device", candidate),
    )
    try:
        mount.attach()
    finally:
        mount.device = None
        mount.close()

    assert len(calls) == 2
    assert sleeps == [MODULE._ATTACH_TRANSIENT_DELAY_SECONDS]


def test_attach_does_not_retry_other_failures(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dmg = tmp_path / "fixture.dmg"
    dmg.write_bytes(b"fixture")
    parent = tmp_path / "mount-parent"
    parent.mkdir()
    mount = MODULE.MountedDmg(dmg, temporary_parent=parent)
    calls: list[tuple[object, ...]] = []
    monkeypatch.setattr(
        MODULE,
        "_run",
        lambda *args, **kwargs: calls.append((*args, kwargs))
        or subprocess.CompletedProcess(
            [], 1, stdout=b"", stderr=b"invalid image\n"
        ),
    )
    monkeypatch.setattr(
        MODULE.time,
        "sleep",
        lambda _delay: pytest.fail("non-transient failure was retried"),
    )
    try:
        with pytest.raises(MODULE.DmgVerificationError, match="attach failed"):
            mount.attach()
    finally:
        mount.close()

    assert len(calls) == 1


def test_attach_stops_after_bounded_transient_attempts(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dmg = tmp_path / "fixture.dmg"
    dmg.write_bytes(b"fixture")
    parent = tmp_path / "mount-parent"
    parent.mkdir()
    mount = MODULE.MountedDmg(dmg, temporary_parent=parent)
    calls: list[tuple[object, ...]] = []
    sleeps: list[float] = []
    monkeypatch.setattr(
        MODULE,
        "_run",
        lambda *args, **kwargs: calls.append((*args, kwargs))
        or subprocess.CompletedProcess(
            [],
            1,
            stdout=b"",
            stderr=b"Resource temporarily unavailable\n",
        ),
    )
    monkeypatch.setattr(MODULE.time, "sleep", sleeps.append)
    try:
        with pytest.raises(MODULE.DmgVerificationError, match="attach failed"):
            mount.attach()
    finally:
        mount.close()

    assert len(calls) == MODULE._ATTACH_TRANSIENT_ATTEMPTS
    assert sleeps == [MODULE._ATTACH_TRANSIENT_DELAY_SECONDS] * 2


@pytest.mark.parametrize("mode", ["root_symlink", "root_replace"])
def test_fake_hdiutil_rejects_root_swap_and_never_detaches_unbound_device(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    mode: str,
) -> None:
    mount, state_path, victim = _fake_mount(tmp_path, mode, monkeypatch)
    try:
        with pytest.raises((MODULE.DmgVerificationError, FileNotFoundError)):
            mount.attach()
    finally:
        _close_failed_fake_mount(mount)

    state = json.loads(state_path.read_text(encoding="utf-8"))
    assert all(command[0] != "detach" for command in state["commands"])
    assert (victim / "keep.txt").read_text(encoding="utf-8") == "keep"


@pytest.mark.skipif(sys.platform != "darwin", reason="requires macOS block devices")
def test_fake_hdiutil_rejects_wrong_mounted_device(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mount, state_path, victim = _fake_mount(tmp_path, "wrong_device", monkeypatch)
    try:
        with pytest.raises(MODULE.DmgVerificationError, match="wrong device identity"):
            mount.attach()
    finally:
        _close_failed_fake_mount(mount)

    state = json.loads(state_path.read_text(encoding="utf-8"))
    assert all(command[0] != "detach" for command in state["commands"])
    assert (victim / "keep.txt").is_file()


def test_fake_hdiutil_rejects_ancestor_swap_without_touching_external_victim(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mount, state_path, victim = _fake_mount(tmp_path, "ancestor_swap", monkeypatch)
    try:
        with pytest.raises(
            MODULE.DmgVerificationError, match="parent path identity changed"
        ):
            mount.attach()
    finally:
        _close_failed_fake_mount(mount)

    state = json.loads(state_path.read_text(encoding="utf-8"))
    assert all(command[0] != "detach" for command in state["commands"])
    assert (victim / "keep.txt").is_file()


def test_primary_error_wins_over_cleanup_error(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    dmg = tmp_path / "fixture.dmg"
    dmg.write_bytes(b"fixture")
    repository = tmp_path / "repository"
    repository.mkdir()

    class FailingMount:
        def __init__(self, _dmg: Path) -> None:
            pass

        def attach(self) -> None:
            raise MODULE.DmgVerificationError("primary attach failure")

        def cleanup(self) -> None:
            raise MODULE.DmgVerificationError("cleanup failure")

        def close(self) -> None:
            pass

    executable_path = tmp_path / "tool"
    _write_executable(executable_path, "#!/bin/sh\nexit 0\n")
    metadata = executable_path.lstat()
    executable = MODULE.Executable(
        executable_path,
        MODULE.Identity.from_stat(metadata),
    )
    monkeypatch.setattr(MODULE, "MountedDmg", FailingMount)
    monkeypatch.setattr(MODULE, "_resolve_executable", lambda _name: executable)
    monkeypatch.setattr(MODULE, "_bind_executable", lambda _path, _label: executable)
    args = MODULE.argparse.Namespace(
        expected_native_core_setup=None,
        dmg=dmg,
        repo_root=repository,
        target="aarch64-apple-darwin",
        expected_manifest_sha256="a" * 64,
        expected_native_setup_component_bytes=None,
        expected_native_setup_component_sha256=None,
        expected_native_registry_packs_receipt_sha256=None,
        installed_boot_diagnostics_dir=None,
        expect_no_packvm=False,
    )

    with pytest.raises(MODULE.DmgVerificationError, match="primary attach failure"):
        MODULE.verify_dmg(args)
    assert "cleanup also failed: cleanup failure" in capsys.readouterr().err


@pytest.mark.parametrize(
    ("digest", "size", "error"),
    [
        ("a" * 64, None, "must be supplied together"),
        (None, "1", "must be supplied together"),
        ("A" * 64, "1", "SHA-256 is invalid"),
        ("a" * 64, str(32 * 1024 * 1024 + 1), "byte count is out of range"),
        ("a" * 64, "0", "byte count is out of range"),
        ("a" * 64, " 1", "byte count is out of range"),
    ],
)
def test_expected_setup_component_requires_a_valid_pin_and_size(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    digest: str | None,
    size: str | None,
    error: str,
) -> None:
    argv = [
        os.fspath(SCRIPT),
        "--dmg", "fixture.dmg",
        "--repo-root", ".",
        "--target", "aarch64-apple-darwin",
        "--expected-manifest-sha256", "b" * 64,
    ]
    if digest is not None:
        argv.extend(("--expected-native-setup-component-sha256", digest))
    if size is not None:
        argv.extend(("--expected-native-setup-component-bytes", size))
    monkeypatch.setattr(sys, "argv", argv)

    with pytest.raises(SystemExit, match="2"):
        MODULE.parse_args()
    assert error in capsys.readouterr().err


@pytest.mark.parametrize("digest", ["a" * 64, "A" * 64, "sha256:" + "a" * 64, "a"])
def test_registry_receipt_cli_accepts_only_bare_lowercase_sha256(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    digest: str,
) -> None:
    monkeypatch.setattr(sys, "argv", [
        os.fspath(SCRIPT),
        "--dmg", "fixture.dmg",
        "--repo-root", ".",
        "--target", "aarch64-apple-darwin",
        "--expected-manifest-sha256", "b" * 64,
        "--expected-native-registry-packs-receipt-sha256", digest,
    ])
    if digest == "a" * 64:
        args = MODULE.parse_args()
        assert args.expected_native_registry_packs_receipt_sha256 == digest
    else:
        with pytest.raises(SystemExit, match="2"):
            MODULE.parse_args()
        assert "expected native Registry Packs receipt SHA-256 is invalid" in (
            capsys.readouterr().err
        )


def test_mounted_packvm_absence_rejects_a_dangling_asset_link(tmp_path: Path) -> None:
    bundle = tmp_path / "Launcher.app"
    (bundle / "Contents/MacOS").mkdir(parents=True)
    (bundle / "Contents/Resources/app").mkdir(parents=True)
    MODULE._verify_no_packvm_assets(bundle)
    (bundle / "Contents/Resources/packvm-vz-provisioning").symlink_to(tmp_path / "missing")
    with pytest.raises(MODULE.DmgVerificationError, match="unexpected asset"):
        MODULE._verify_no_packvm_assets(bundle)


def test_packvm_free_mount_requires_runtime_verification(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.setattr(sys, "argv", [
        os.fspath(SCRIPT), "--dmg", "fixture.dmg", "--repo-root", ".",
        "--target", "aarch64-apple-darwin", "--expected-manifest-sha256", "b" * 64,
        "--expect-no-packvm",
    ])
    with pytest.raises(SystemExit, match="2"):
        MODULE.parse_args()
    assert "requires --expect-packvm-disabled" in capsys.readouterr().err


@pytest.mark.parametrize(("setup", "seconds", "model", "error"), [
    (False, "60", "gemma-3-1b", "requires --wait-for-user-setup-seconds"),
    (True, "invalid", "gemma-3-1b", "timeout must be numeric"),
    (True, "nan", "gemma-3-1b", "requires a 5–900 second timeout"),
    (True, "60", "broken model id", "valid route IDs"),
    (True, "60", "gemma-3-1b", ""),
])
def test_observing_gui_chat_requires_valid_setup_and_route_arguments(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str],
    setup: bool, seconds: str, model: str, error: str,
) -> None:
    argv = [
        os.fspath(SCRIPT), "--dmg", "fixture.dmg", "--repo-root", ".",
        "--target", "aarch64-apple-darwin", "--expected-manifest-sha256", "b" * 64,
        "--expected-native-setup-component-sha256", "c" * 64,
        "--expected-native-setup-component-bytes", "10000",
        "--expected-native-registry-packs-receipt-sha256", "d" * 64,
        "--installed-boot-diagnostics-dir", "diagnostics",
        "--wait-for-user-chat", seconds, "connection/llama", model,
    ]
    if setup:
        argv.extend(("--wait-for-user-setup-seconds", "60"))
    monkeypatch.setattr(sys, "argv", argv)
    if error:
        with pytest.raises(SystemExit, match="2"):
            MODULE.parse_args()
        assert error in capsys.readouterr().err
    else:
        assert MODULE.parse_args().wait_for_user_chat == [seconds, "connection/llama", model]


@pytest.mark.parametrize(("extra_args", "expected_error"), [
    (
        ["--expected-native-registry-packs-receipt-sha256", "A" * 64],
        "expected native Registry Packs receipt SHA-256 is invalid",
    ),
    (
        ["--require-chat-credential"],
        "--require-chat-credential requires --wait-for-user-chat",
    ),
])
def test_validation_options_are_forwarded_by_shell_wrapper(
    tmp_path: Path, extra_args: list[str], expected_error: str,
) -> None:
    dmg = tmp_path / "fixture.dmg"
    dmg.touch()
    result = subprocess.run(
        [
            "bash",
            os.fspath(SCRIPT.with_suffix(".sh")),
            "--dmg",
            os.fspath(dmg),
            "--target",
            "aarch64-apple-darwin",
            "--expected-manifest-sha256",
            "a" * 64,
            *extra_args,
        ],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 2
    assert expected_error in result.stderr


def _write_registry_packs(
    app: Path,
    *,
    version: int = 1,
    adapter_version: str = "0.3.0",
    ai_routing_version: str = "0.7.0",
    orchestration_version: str = "0.1.0",
    gateway_version: str = "0.1.0",
    media_inspect_version: str = "0.1.0",
    ui_model_state_version: str = "0.1.0",
    ui_preferences_version: str = "0.1.0",
    ui_settings_view_version: str = "0.1.0",
    calculator_version: str = "0.1.0",
) -> str:
    directory = app / "Contents/Resources/app/native-registry-packs"
    directory.mkdir(parents=True)
    records = []
    pack_ids = [
        "local.provider-registry", "local.model-registry", "local.saved-conversation"
    ]
    if version >= 2:
        pack_ids.append("local.saved-turn-runtime")
    if version >= 3:
        pack_ids.append("local.saved-orchestration")
    if version >= 4:
        pack_ids.append("local.provider-adapter")
    if version >= 5:
        pack_ids.append("local.ai-routing")
    if version >= 6:
        pack_ids.append("local.application-presentation")
    if version >= 7:
        pack_ids.append("local.conversation-complete")
    if version >= 8:
        pack_ids.append("local.workflow-messages")
    if version >= 9:
        pack_ids.append("local.shell-policy")
    if version >= 10:
        pack_ids.append("local.mcp-gateway")
    if version >= 11:
        pack_ids.append("local.media-inspect")
    if version >= 12:
        pack_ids.append("local.ui-model-state")
    if version >= 13:
        pack_ids.append("local.ui-preferences")
    if version >= 14:
        pack_ids.append("local.ui-settings-view")
    if version >= 15:
        pack_ids.append("local.calculator")
    pack_versions = {
        "local.saved-orchestration": orchestration_version,
        "local.provider-adapter": adapter_version,
        "local.ai-routing": ai_routing_version,
        "local.mcp-gateway": gateway_version,
        "local.media-inspect": media_inspect_version,
        "local.ui-model-state": ui_model_state_version,
        "local.ui-preferences": ui_preferences_version,
        "local.ui-settings-view": ui_settings_view_version,
        "local.calculator": calculator_version,
    }
    for pack_id in pack_ids:
        archive = f"{pack_id}.tpk"
        contents = f"fixture archive for {pack_id}".encode()
        (directory / archive).write_bytes(contents)
        records.append({
            "id": pack_id,
            "version": pack_versions.get(pack_id, "0.1.0"),
            "archive": archive,
            "archive_bytes": len(contents),
            "archive_sha256": "sha256:" + hashlib.sha256(contents).hexdigest(),
            "manifest_sha256": "sha256:" + "a" * 64,
        })
    receipt = {"format": f"tobkiri.registry-packs/{version}", "packs": records}
    data = (json.dumps(receipt, sort_keys=True, indent=2) + "\n").encode()
    (directory / "receipt.json").write_bytes(data)
    return hashlib.sha256(data).hexdigest()


@pytest.fixture(
    params=[
        pytest.param((1, {}), id="three-packs"),
        pytest.param((2, {}), id="with-settlement"),
        pytest.param((3, {}), id="with-orchestration"),
        pytest.param(
            (3, {"orchestration_version": "0.1.1"}),
            id="with-orchestration-0.1.1",
        ),
        pytest.param((4, {"adapter_version": "0.1.0"}), id="with-provider-adapter-0.1.0"),
        pytest.param((4, {"adapter_version": "0.2.0"}), id="with-provider-adapter-0.2.0"),
        pytest.param((4, {}), id="with-provider-adapter-0.3.0"),
        pytest.param((5, {"ai_routing_version": "0.1.0"}), id="with-ai-routing-0.1.0"),
        pytest.param((5, {"ai_routing_version": "0.2.0"}), id="with-ai-routing-0.2.0"),
        pytest.param((5, {"ai_routing_version": "0.3.0"}), id="with-ai-routing-0.3.0"),
        pytest.param((5, {"ai_routing_version": "0.4.0"}), id="with-ai-routing-0.4.0"),
        pytest.param((5, {"ai_routing_version": "0.5.0"}), id="with-ai-routing-0.5.0"),
        pytest.param((5, {"ai_routing_version": "0.6.0"}), id="with-ai-routing-0.6.0"),
        pytest.param((5, {}), id="with-ai-routing-0.7.0"),
        pytest.param((6, {}), id="with-application-presentation-0.1.0"),
        pytest.param((7, {}), id="with-conversation-complete-0.1.0"),
        pytest.param((8, {}), id="with-workflow-messages-0.1.0"),
        pytest.param(
            (8, {"orchestration_version": "0.1.1"}),
            id="with-workflow-messages-and-orchestration-0.1.1",
        ),
        pytest.param((9, {}), id="with-shell-policy-0.1.0"),
        pytest.param((10, {}), id="with-mcp-gateway-0.1.0"),
        pytest.param((11, {}), id="with-media-inspect-0.1.0"),
        pytest.param((12, {}), id="with-ui-model-state-0.1.0"),
        pytest.param((13, {}), id="with-ui-preferences-0.1.0"),
        pytest.param((14, {}), id="with-ui-settings-view-0.1.0"),
        pytest.param((15, {}), id="with-calculator-0.1.0"),
    ],
)
def registry_mount(
    tmp_path: Path, request: pytest.FixtureRequest,
) -> Iterator[tuple[MODULE.MountedDmg, Path, str]]:
    root = tmp_path.resolve() / "mounted"
    app = root / "Fixture.app"
    version, options = request.param
    receipt_digest = _write_registry_packs(app, version=version, **options)
    mount = MODULE.MountedDmg.__new__(MODULE.MountedDmg)
    mount.path = root
    mount.name = root.name
    mount.parent = root.parent
    mount.parent_fd = os.open(root.parent, MODULE._directory_flags())
    try:
        mount.parent_identity = MODULE.Identity.from_stat(os.fstat(mount.parent_fd))
        mount.mounted_fd = os.open(root, MODULE._directory_flags())
        try:
            metadata = os.fstat(mount.mounted_fd)
            mount.mounted_identity = MODULE.Identity.from_stat(metadata)
            yield mount, app, receipt_digest
        finally:
            os.close(mount.mounted_fd)
    finally:
        os.close(mount.parent_fd)


def test_registry_verifier_checks_all_archive_contents(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, receipt_digest = registry_mount
    mount.verify_native_registry_packs(app, receipt_digest)
    for archive in sorted((app / MODULE.NATIVE_REGISTRY_PACKS).glob("*.tpk")):
        data = archive.read_bytes()
        archive.write_bytes(b"x" * len(data))
        with pytest.raises(MODULE.DmgVerificationError, match="SHA-256 differs"):
            mount.verify_native_registry_packs(app, receipt_digest)
        archive.write_bytes(data + b"x")
        with pytest.raises(MODULE.DmgVerificationError, match="size differs"):
            mount.verify_native_registry_packs(app, receipt_digest)
        archive.write_bytes(data)


@pytest.mark.parametrize(
    ("entry", "change", "error"),
    [
        ("local.model-registry.tpk", "missing", "missing required entries"),
        ("extra", "extra", "extra entries"),
        ("local.saved-conversation.tpk", "symlink", "without following links"),
        ("local.provider-registry.tpk", "hardlink", "physical regular file"),
        ("local.model-registry.tpk", "fifo", "physical regular file"),
        ("receipt.json", "symlink", "without following links"),
        ("receipt.json", "hardlink", "physical regular file"),
        ("receipt.json", "oversize", "size is out of range"),
        (".", "symlink", "without following links"),
    ],
)
def test_registry_verifier_requires_the_exact_physical_files(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
    entry: str,
    change: str,
    error: str,
) -> None:
    mount, app, receipt_digest = registry_mount
    target = app / MODULE.NATIVE_REGISTRY_PACKS / entry
    external = mount.path.parent / "external"
    if change == "missing":
        target.unlink()
    elif change == "extra":
        target.touch()
    elif change == "oversize":
        target.write_bytes(b"x" * (MODULE.MAX_REGISTRY_RECEIPT_BYTES + 1))
    elif change == "fifo":
        target.unlink()
        os.mkfifo(target)
    else:
        target.rename(external)
        if change == "symlink":
            target.symlink_to(external, target_is_directory=entry == ".")
        else:
            os.link(external, target)

    with pytest.raises(MODULE.DmgVerificationError, match=error):
        mount.verify_native_registry_packs(app, receipt_digest)


def test_registry_verifier_rejects_replaced_mount_root(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, receipt_digest = registry_mount
    mount.path.rename(mount.path.with_name("original"))
    _write_registry_packs(app)
    with pytest.raises(MODULE.DmgVerificationError, match="mounted DMG root identity"):
        mount.verify_native_registry_packs(app, receipt_digest)


def test_registry_receipt_pin_is_checked_before_parsing(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, receipt_digest = registry_mount
    (app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json").write_bytes(b"invalid JSON")
    with pytest.raises(MODULE.DmgVerificationError, match="receipt SHA-256 differs"):
        mount.verify_native_registry_packs(app, receipt_digest)


@pytest.mark.parametrize(
    ("field", "replacement"),
    [
        ("id", "local.provider-registry"),
        ("archive", "../local.model-registry.tpk"),
        ("archive_bytes", True),
        ("archive_bytes", 0),
        ("archive_bytes", 512 * 1024 * 1024 + 1),
        ("archive_sha256", "a" * 64),
        ("manifest_sha256", "sha256:" + "A" * 64),
        ("version", "01.0.0"),
        ("unknown", None),
    ],
)
def test_registry_receipt_rejects_invalid_records_even_with_matching_digest(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
    field: str,
    replacement: object,
) -> None:
    mount, app, _ = registry_mount
    path = app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json"
    receipt = json.loads(path.read_bytes())
    receipt["packs"][1][field] = replacement
    payload = json.dumps(receipt).encode()
    path.write_bytes(payload)
    with pytest.raises(MODULE.DmgVerificationError, match="receipt has an invalid"):
        mount.verify_native_registry_packs(app, hashlib.sha256(payload).hexdigest())


def test_registry_receipt_rejects_duplicate_json_keys(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, _ = registry_mount
    path = app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json"
    payload = path.read_bytes().replace(
        b'"archive_bytes": ', b'"archive_bytes": 1, "archive_bytes": ', 1
    )
    path.write_bytes(payload)
    with pytest.raises(MODULE.DmgVerificationError, match="receipt is invalid"):
        mount.verify_native_registry_packs(app, hashlib.sha256(payload).hexdigest())


def test_registry_receipt_requires_the_producer_pack_order(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, _ = registry_mount
    path = app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json"
    receipt = json.loads(path.read_bytes())
    receipt["packs"].reverse()
    payload = json.dumps(receipt).encode()
    path.write_bytes(payload)
    with pytest.raises(
        MODULE.DmgVerificationError, match="receipt has an invalid archive"
    ):
        mount.verify_native_registry_packs(app, hashlib.sha256(payload).hexdigest())


def test_registry_receipt_version_requires_its_exact_pack_set(
    registry_mount: tuple[MODULE.MountedDmg, Path, str],
) -> None:
    mount, app, receipt_digest = registry_mount
    directory = app / MODULE.NATIVE_REGISTRY_PACKS
    path = directory / "receipt.json"
    receipt = json.loads(path.read_bytes())
    if len(receipt["packs"]) > 3:
        (directory / receipt["packs"][-1]["archive"]).unlink()
        with pytest.raises(MODULE.DmgVerificationError, match="missing required entries"):
            mount.verify_native_registry_packs(app, receipt_digest)
        receipt["format"] = f'tobkiri.registry-packs/{len(receipt["packs"]) - 3}'
    else:
        (directory / "local.saved-turn-runtime.tpk").touch()
        with pytest.raises(MODULE.DmgVerificationError, match="extra entries"):
            mount.verify_native_registry_packs(app, receipt_digest)
        receipt["format"] = "tobkiri.registry-packs/2"

    payload = json.dumps(receipt).encode()
    path.write_bytes(payload)
    with pytest.raises(MODULE.DmgVerificationError, match="receipt has the wrong format"):
        mount.verify_native_registry_packs(app, hashlib.sha256(payload).hexdigest())


@pytest.mark.parametrize(
    "mutation",
    [
        "missing-calculator",
        "extra-calculator",
        "reordered-calculator",
        "v14-with-calculator",
    ],
)
def test_calculator_receipt_requires_the_exact_v15_pack_set(
    tmp_path: Path, mutation: str,
) -> None:
    app = tmp_path / "Fixture.app"
    _write_registry_packs(app, version=15)
    path = app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json"
    receipt = json.loads(path.read_bytes())
    if mutation == "missing-calculator":
        receipt["packs"].pop()
    elif mutation == "extra-calculator":
        receipt["packs"].append(dict(receipt["packs"][-1]))
    elif mutation == "reordered-calculator":
        receipt["packs"][-1], receipt["packs"][-2] = (
            receipt["packs"][-2], receipt["packs"][-1]
        )
    else:
        receipt["format"] = MODULE.UI_SETTINGS_VIEW_RECEIPT_FORMAT
    with pytest.raises(
        MODULE.DmgVerificationError,
        match="receipt has the wrong format|receipt has an invalid archive",
    ):
        MODULE._registry_archive_pins(json.dumps(receipt).encode())


@pytest.mark.parametrize(
    ("receipt_version", "unapproved"),
    [
        (3, "0.1.2"), (3, "0.2.0"), (4, "0.1.1"), (4, "0.2.1"), (4, "0.3.1"),
        (5, "0.1.1"), (5, "0.2.1"), (5, "0.3.1"), (5, "0.4.1"), (5, "0.5.1"),
        (5, "0.6.1"), (5, "0.7.1"),
        (8, "0.1.1"),
        (9, "0.1.1"),
        (10, "0.1.1"),
        (11, "0.1.1"),
        (12, "0.1.1"),
        (13, "0.1.1"),
        (14, "0.1.1"),
        (15, "0.1.1"),
    ],
)
def test_registry_receipt_rejects_unapproved_pack_releases(
    tmp_path: Path, receipt_version: int, unapproved: str,
) -> None:
    app = tmp_path / "Fixture.app"
    _write_registry_packs(app, version=receipt_version)
    path = app / MODULE.NATIVE_REGISTRY_PACKS / "receipt.json"
    receipt = json.loads(path.read_bytes())
    receipt["packs"][-1]["version"] = unapproved
    with pytest.raises(MODULE.DmgVerificationError, match="receipt has an invalid pin"):
        MODULE._registry_archive_pins(json.dumps(receipt).encode())


@pytest.mark.skipif(
    sys.platform != "darwin" or shutil.which("hdiutil") is None,
    reason="requires a real macOS disk image mount",
)
def test_actual_read_only_dmg_mount_is_identity_bound_and_cleanup_is_idempotent(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    source = tmp_path / "source"
    app = source / "Fixture.app"
    sealed_root = app / "Contents/Resources/app/python-runtime"
    sealed_root.mkdir(parents=True)
    (sealed_root / BUILDER.MANIFEST_FILENAME).write_text(
        "fixture", encoding="utf-8"
    )
    component = app / MODULE.NATIVE_SETUP_COMPONENT
    component.parent.mkdir()
    component_bytes = b"fixed Wasm fixture"
    component.write_bytes(component_bytes)
    component_digest = hashlib.sha256(component_bytes).hexdigest()
    registry_digest = _write_registry_packs(app, version=9)
    registry = app / MODULE.NATIVE_REGISTRY_PACKS
    core_root = app / MODULE.NATIVE_CORE_SETUP
    core_packs = core_root / "packs"
    core_packs.mkdir(parents=True)
    profile = b'{"format":"tobkiri.published-profile/1"}'
    (core_root / "profile.json").write_bytes(profile)
    archive_pins = []
    for name in sorted(MODULE.CORE_SETUP_ARCHIVES):
        data = (
            (registry / name).read_bytes()
            if name in MODULE.CORE_SETUP_REGISTRIES else b"verified Harness UI fixture"
        )
        (core_packs / name).write_bytes(data)
        archive_pins.append({
            "file": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(),
        })
    receipt = tmp_path / "core-receipt.json"
    document = {
        "format": "io.tobkiri.launcher-setup-component.v4",
        "component": {"bytes": len(component_bytes), "sha256": component_digest},
        "core_profile": {
            "bytes": len(profile),
            "sha256": hashlib.sha256(profile).hexdigest(),
            "packs": archive_pins,
        },
    }
    receipt.write_text(json.dumps(document), encoding="utf-8")
    receipt_digest = hashlib.sha256(receipt.read_bytes()).hexdigest()
    component_pin = {
        "component_bytes": len(component_bytes), "component_sha256": component_digest,
    }
    core_pins = MODULE._core_setup_pins(receipt, receipt_digest, **component_pin)
    with pytest.raises(MODULE.DmgVerificationError, match="receipt differs"):
        MODULE._core_setup_pins(receipt, "0" * 64, **component_pin)
    for mismatch in (
        {"component_bytes": len(component_bytes) + 1}, {"component_sha256": "0" * 64},
    ):
        with pytest.raises(
            MODULE.DmgVerificationError, match="receipt and Setup Wasm pins differ"
        ):
            MODULE._core_setup_pins(receipt, receipt_digest, **(component_pin | mismatch))
    dmg = tmp_path / "fixture.dmg"
    subprocess.run(
        [
            "hdiutil",
            "create",
            "-quiet",
            "-srcfolder",
            os.fspath(source),
            "-format",
            "UDZO",
            os.fspath(dmg),
        ],
        check=True,
    )
    monkeypatch.setenv("TMPDIR", tempfile_parent := tempfile_parent_value())
    mount = MODULE.MountedDmg(dmg)
    assert os.fspath(mount.parent).startswith("/private/")
    mount_path = mount.path
    try:
        mount.attach()
        mounted_app = mount.application_bundle()
        assert mounted_app.name == "Fixture.app"
        mount.verify_native_setup_component(
            mounted_app, len(component_bytes), component_digest
        )
        registry_pins = mount.verify_native_registry_packs(mounted_app, registry_digest)
        mount.verify_native_core_setup(mounted_app, core_pins)
        assert {pin for pin in core_pins.packs if pin.name in MODULE.CORE_SETUP_REGISTRIES}.issubset(
            registry_pins
        )
        broken = MODULE._CoreSetupPins(
            MODULE._ArchivePin("profile.json", len(profile), "0" * 64), core_pins.packs,
        )
        with pytest.raises(MODULE.DmgVerificationError, match="profile.json SHA-256 differs"):
            mount.verify_native_core_setup(mounted_app, broken)
        with pytest.raises(MODULE.DmgVerificationError, match="Wasm size differs"):
            mount.verify_native_setup_component(
                mounted_app, len(component_bytes) + 1, component_digest
            )
        with pytest.raises(MODULE.DmgVerificationError, match="Wasm SHA-256 differs"):
            mount.verify_native_setup_component(
                mounted_app, len(component_bytes), "b" * 64
            )
        mounted_sealed_root = mounted_app / "Contents/Resources/app/python-runtime"
        before = tuple(
            (path.relative_to(mounted_app).as_posix(), path.lstat().st_mode)
            for path in (mounted_app, *sorted(mounted_app.rglob("*")))
        )
        with BUILDER._native_smoke_workspace(mounted_sealed_root) as workspace:
            environment = BUILDER._native_smoke_environment(
                mounted_sealed_root,
                BUILDER.target_spec("aarch64-apple-darwin"),
                workspace,
            )
            for key in ("HOME", "USERPROFILE", "TMPDIR", "TEMP", "TMP"):
                assert Path(environment[key]).is_relative_to(workspace.path)
            assert not workspace.path.is_relative_to(mounted_app)
        after = tuple(
            (path.relative_to(mounted_app).as_posix(), path.lstat().st_mode)
            for path in (mounted_app, *sorted(mounted_app.rglob("*")))
        )
        assert after == before
        mount.cleanup()
        mount.cleanup()
        assert not mount_path.exists()
    finally:
        if mount.device is not None and not mount.detached:
            subprocess.run(["hdiutil", "detach", str(mount.device)], check=False)
        mount.close()
    assert tempfile_parent.startswith("/var/")

    mismatch_mount = MODULE.MountedDmg(dmg)
    monkeypatch.setattr(MODULE, "MountedDmg", lambda _dmg: mismatch_mount)
    args = MODULE.argparse.Namespace(
        expected_native_core_setup=None,
        dmg=dmg,
        repo_root=ROOT,
        target="aarch64-apple-darwin",
        expected_manifest_sha256="a" * 64,
        expected_native_setup_component_bytes=len(component_bytes),
        expected_native_setup_component_sha256=component_digest,
        expected_native_registry_packs_receipt_sha256="b" * 64,
        installed_boot_diagnostics_dir=None,
        expect_no_packvm=False,
    )
    try:
        with pytest.raises(
            MODULE.DmgVerificationError, match="receipt SHA-256 differs"
        ):
            MODULE.verify_dmg(args)
        assert mismatch_mount.detached
        assert not mismatch_mount.path.exists()
    finally:
        if mismatch_mount.device is not None and not mismatch_mount.detached:
            subprocess.run(
                ["hdiutil", "detach", str(mismatch_mount.device)], check=False
            )


@pytest.mark.parametrize("shutdown_verified", [False, True])
@pytest.mark.parametrize("expect_packvm_disabled", [False, True])
@pytest.mark.parametrize("verify_native_memory_entitlements", [False, True])
@pytest.mark.parametrize(("user_setup_timeout_seconds", "user_chat", "require_credential"), [
    (None, None, False),
    (180.0, None, False),
    (180.0, ["180", "connection/llama", "gemma-3-1b"], False),
    (180.0, ["180", "provider.openai.default", "gpt-4.1-mini"], True),
])
def test_installed_boot_uses_the_verified_copy_after_detach(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, shutdown_verified: bool,
    user_setup_timeout_seconds: float | None, user_chat: list[str] | None,
    require_credential: bool, expect_packvm_disabled: bool,
    verify_native_memory_entitlements: bool,
) -> None:
    source = tmp_path / "mounted" / "Tobkiri Launcher CI E2E.app"
    source.mkdir(parents=True)
    (source / "exact-resource").write_bytes(b"verified")
    diagnostics = tmp_path / "diagnostics"
    diagnostics.mkdir()
    events: list[str] = []
    installed_paths: list[Path] = []

    class Mount:
        def verify_mounted(self) -> None:
            assert source.is_dir()
            events.append("verify-mount")

        def cleanup(self) -> None:
            shutil.rmtree(source)
            events.append("detach")

    def run(tool, arguments):
        events.append(tool)
        if tool == "ditto":
            assert Path(arguments[0]) == source
            shutil.copytree(source, arguments[1])
            installed_paths.append(Path(arguments[1]))
        elif tool == "codesign":
            assert not source.exists()
            assert Path(arguments[-1]) == installed_paths[0]
        else:
            assert not source.exists()
            assert Path(arguments[arguments.index("--app-bundle") + 1]) == installed_paths[0]
            assert (installed_paths[0] / "exact-resource").read_bytes() == b"verified"
            assert arguments[arguments.index("--diagnostics-dir") + 1] == str(diagnostics)
            assert "--expect-setup" in arguments
            assert ("--expect-packvm-disabled" in arguments) is expect_packvm_disabled
            assert not Path(arguments[arguments.index("--app-data-dir") + 1]).exists()
            wait_option = "--wait-for-user-setup-seconds"
            if user_setup_timeout_seconds is None:
                assert wait_option not in arguments
            else:
                assert arguments[arguments.index(wait_option) + 1] == "180.0"
            chat_option = "--wait-for-user-chat"
            assert ("--require-chat-credential" in arguments) is require_credential
            if user_chat is None:
                assert chat_option not in arguments
            else:
                start = arguments.index(chat_option) + 1
                assert arguments[start:start + len(user_chat)] == user_chat
            return subprocess.CompletedProcess(arguments, 0 if shutdown_verified else 1)
        return subprocess.CompletedProcess(arguments, 0)

    temporary = MODULE.tempfile.mkdtemp
    monkeypatch.setattr(
        MODULE.tempfile, "mkdtemp", lambda *, prefix, dir: temporary(prefix=prefix, dir=tmp_path),
    )
    monkeypatch.setattr(MODULE, "_resolve_executable", lambda name: name)
    monkeypatch.setattr(MODULE, "_run", run)
    def verify_entitlements(bundle, codesign):
        assert not source.exists()
        assert bundle == installed_paths[0]
        assert codesign == "codesign"
        events.append("entitlements")

    monkeypatch.setattr(MODULE, "_verify_native_launcher_memory_entitlements", verify_entitlements)
    inputs = (
        Mount(), source, diagnostics, "python", "codesign", user_setup_timeout_seconds,
        user_chat, expect_packvm_disabled,
    )
    if shutdown_verified:
        MODULE._cold_boot_installed_launcher(
            *inputs, require_chat_credential=require_credential,
            verify_native_memory_entitlements=verify_native_memory_entitlements,
        )
    else:
        with pytest.raises(MODULE.DmgVerificationError, match="installed Launcher verification failed"):
            MODULE._cold_boot_installed_launcher(
                *inputs, require_chat_credential=require_credential,
                verify_native_memory_entitlements=verify_native_memory_entitlements,
            )
    expected_events = ["verify-mount", "ditto", "verify-mount", "detach", "codesign"]
    if verify_native_memory_entitlements:
        expected_events.append("entitlements")
    assert events == [*expected_events, "python"]
    assert installed_paths[0].parent.name == "Applications"
    assert installed_paths[0].exists() is not shutdown_verified


@pytest.mark.parametrize(
    "mode", [
        "fresh", "paired-core", "setup", "chat", "credential-chat", "failed",
        "changed", "metadata-only", "same-size-rewrite", "native-executable-memory",
    ]
)
def test_installed_dmg_receipt_records_only_completed_checks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str,
) -> None:
    dmg = tmp_path / "fixture.dmg"
    image = b"verified image fixture"
    dmg.write_bytes(image)
    diagnostics = tmp_path / "diagnostics"
    diagnostics.mkdir()
    receipt = diagnostics / MODULE.INSTALLED_BOOT_RECEIPT
    app = tmp_path / "mounted" / "Launcher.app"
    events = []
    core_setup_args = None
    registry_pins = tuple(
        MODULE._ArchivePin(name, 1, "f" * 64)
        for name in sorted(MODULE.CORE_SETUP_REGISTRIES)
    )
    if mode == "paired-core":
        core_receipt = tmp_path / "core-receipt.json"
        core_receipt.write_text(json.dumps({
            "format": "io.tobkiri.launcher-setup-component.v4",
            "component": {"bytes": 12, "sha256": "c" * 64},
            "core_profile": {
                "bytes": 1, "sha256": "e" * 64,
                "packs": [
                    {"file": name, "bytes": 1, "sha256": "f" * 64}
                    for name in sorted(MODULE.CORE_SETUP_ARCHIVES)
                ],
            },
        }), encoding="utf-8")
        core_setup_args = (str(core_receipt), hashlib.sha256(core_receipt.read_bytes()).hexdigest())

    class Mount:
        def __init__(self, source):
            assert source == dmg

        def attach(self):
            events.append("attach")
            if mode == "metadata-only":
                before = dmg.stat()
                original_mode = stat.S_IMODE(before.st_mode)
                dmg.chmod(original_mode ^ stat.S_IXUSR)
                dmg.chmod(original_mode)
                assert dmg.stat().st_ctime_ns != before.st_ctime_ns
            if mode == "same-size-rewrite":
                before = dmg.stat()
                original = dmg.read_bytes()
                dmg.write_bytes(bytes([original[0] ^ 1]) + original[1:])
                os.utime(dmg, ns=(before.st_atime_ns, before.st_mtime_ns))
                after = dmg.stat()
                assert (
                    after.st_dev, after.st_ino, after.st_mode,
                    after.st_size, after.st_mtime_ns,
                ) == (
                    before.st_dev, before.st_ino, before.st_mode,
                    before.st_size, before.st_mtime_ns,
                )
                assert after.st_ctime_ns != before.st_ctime_ns

        def application_bundle(self):
            return app

        def verify_mounted(self):
            pass

        def verify_native_setup_component(self, bundle, size, digest):
            assert (bundle, size, digest) == (app, 12, "c" * 64)

        def verify_native_registry_packs(self, bundle, digest):
            assert (bundle, digest) == (app, "d" * 64)
            return registry_pins

        def verify_native_core_setup(self, bundle, pins):
            assert bundle == app
            assert {pin.name for pin in pins.packs} == MODULE.CORE_SETUP_ARCHIVES
            events.append("core-setup")

        def cleanup(self):
            assert not receipt.exists()
            events.append("cleanup")

        def close(self):
            events.append("close")

    def boot(*_, require_chat_credential, verify_native_memory_entitlements):
        assert require_chat_credential is (mode == "credential-chat")
        assert verify_native_memory_entitlements
        assert not receipt.exists()
        events.append("boot")
        if mode == "failed":
            raise MODULE.DmgVerificationError("installed Launcher verification failed")
        if mode == "changed":
            dmg.write_bytes(image + b" changed")

    monkeypatch.setattr(MODULE, "MountedDmg", Mount)
    monkeypatch.setattr(MODULE, "_resolve_executable", lambda name: name)
    monkeypatch.setattr(MODULE, "_bind_executable", lambda _path, label: label)
    monkeypatch.setattr(
        MODULE, "_run", lambda *args, **_: subprocess.CompletedProcess(
            args, 0, stdout=(
                plistlib.dumps({"com.apple.security.cs.allow-jit": True})
                if mode == "native-executable-memory" else b""
            ),
        ),
    )
    monkeypatch.setattr(MODULE, "_verify_no_packvm_assets", lambda bundle: events.append("no-packvm"))
    monkeypatch.setattr(MODULE, "_cold_boot_installed_launcher", boot)
    args = MODULE.argparse.Namespace(
        expected_native_core_setup=core_setup_args,
        dmg=dmg, repo_root=ROOT, target="aarch64-apple-darwin",
        expected_manifest_sha256="b" * 64,
        expected_native_setup_component_sha256="c" * 64,
        expected_native_setup_component_bytes=12,
        expected_native_registry_packs_receipt_sha256="d" * 64,
        installed_boot_diagnostics_dir=diagnostics,
        expect_packvm_disabled=True, expect_no_packvm=True,
        wait_for_user_setup_seconds=60.0 if mode in {"setup", "chat", "credential-chat"} else None,
        wait_for_user_chat=(
            ["60", "private-provider", "private-model"]
            if mode in {"chat", "credential-chat"} else None
        ),
        require_chat_credential=mode == "credential-chat",
    )
    if mode in {"failed", "changed", "same-size-rewrite", "native-executable-memory"}:
        with pytest.raises(
            MODULE.DmgVerificationError,
            match="verification failed|DMG changed|executable-memory entitlement",
        ):
            MODULE.verify_dmg(args)
        assert not receipt.exists()
    else:
        MODULE.verify_dmg(args)
        checks = [
            "mounted_bundle_signature", "installed_copy_signature", "fresh_setup_reachable",
            "installed_launcher_clean_shutdown", "mounted_native_memory_entitlements",
            "installed_native_memory_entitlements", "mounted_packvm_assets_absent",
            "installed_packvm_disabled",
        ]
        if mode in {"setup", "chat", "credential-chat"}:
            checks.append("setup_activation_verified")
        if mode in {"chat", "credential-chat"}:
            checks.append("saved_chat_verified")
        if mode == "credential-chat":
            checks.append("chat_credential_configured")
        expected = {
            "schema": "io.tobkiri.launcher.installed-dmg.v1",
            "target": "aarch64-apple-darwin",
            "dmg": {"sha256": hashlib.sha256(image).hexdigest(), "bytes": len(image)},
            "sealed_python_manifest_sha256": "b" * 64,
            "native_setup_wasm": {"sha256": "c" * 64, "bytes": 12},
            "native_registry_receipt_sha256": "d" * 64,
            "checks": checks,
        }
        if core_setup_args is not None:
            expected["native_core_setup_receipt_sha256"] = core_setup_args[1]
            checks.append("mounted_native_core_setup_verified")
        assert json.loads(receipt.read_text(encoding="utf-8")) == expected
        assert stat.S_IMODE(receipt.stat().st_mode) == 0o600
    expected_events = (
        ["attach", "cleanup", "close"] if mode == "same-size-rewrite"
        else ["attach", "no-packvm", "cleanup", "close"]
        if mode == "native-executable-memory"
        else ["attach", "no-packvm", "boot", "cleanup", "close"]
    )
    if mode == "paired-core":
        expected_events.insert(2, "core-setup")
    assert events == expected_events


@pytest.mark.parametrize("key", sorted(MODULE.EXECUTABLE_MEMORY_ENTITLEMENTS))
@pytest.mark.parametrize("value", [True, False, 1])
def test_native_launcher_rejects_executable_memory_entitlements(
    monkeypatch: pytest.MonkeyPatch, key: str, value: object,
) -> None:
    monkeypatch.setattr(
        MODULE, "_run", lambda *_, **__: subprocess.CompletedProcess(
            [], 0, stdout=plistlib.dumps({key: value}),
        ),
    )
    with pytest.raises(MODULE.DmgVerificationError, match="executable-memory entitlement"):
        MODULE._verify_native_launcher_memory_entitlements(Path("/Native.app"), "codesign")


@pytest.mark.parametrize("payload", [
    b"", plistlib.dumps({}),
    plistlib.dumps({"com.apple.security.device.audio-input": True}),
    plistlib.dumps({"com.apple.security.app-sandbox": True}, fmt=plistlib.FMT_BINARY),
])
def test_native_launcher_preserves_unrelated_feature_entitlements(
    monkeypatch: pytest.MonkeyPatch, payload: bytes,
) -> None:
    def run(tool, arguments, *, capture_output):
        assert tool == "codesign"
        assert arguments == ["-d", "--entitlements", "-", "/Native.app"]
        assert capture_output
        return subprocess.CompletedProcess(arguments, 0, stdout=payload, stderr=b"diagnostic banner")

    monkeypatch.setattr(MODULE, "_run", run)
    MODULE._verify_native_launcher_memory_entitlements(Path("/Native.app"), "codesign")


@pytest.mark.parametrize(("status", "payload", "message"), [
    (1, b"", "could not be read"),
    (0, b"invalid plist", "plist is invalid"),
    (0, None, "plist is invalid"),
    (0, plistlib.dumps([]), "not a dictionary"),
])
def test_native_launcher_requires_readable_entitlement_evidence(
    monkeypatch: pytest.MonkeyPatch, status: int, payload: bytes | None, message: str,
) -> None:
    monkeypatch.setattr(
        MODULE, "_run", lambda *_, **__: subprocess.CompletedProcess([], status, stdout=payload),
    )
    with pytest.raises(MODULE.DmgVerificationError, match=message):
        MODULE._verify_native_launcher_memory_entitlements(Path("/Native.app"), "codesign")


def test_installed_native_memory_exception_is_rejected_before_launch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    source = tmp_path / "Mounted.app"
    source.mkdir()
    diagnostics = tmp_path / "diagnostics"
    diagnostics.mkdir()
    launched = []

    class Mount:
        def verify_mounted(self):
            pass

        def cleanup(self):
            shutil.rmtree(source)

    def run(tool, arguments, *, capture_output=False):
        if tool == "ditto":
            shutil.copytree(arguments[0], arguments[1])
        elif tool == "codesign" and capture_output:
            assert not source.exists()
            return subprocess.CompletedProcess(
                arguments, 0, stdout=plistlib.dumps({
                    "com.apple.security.cs.allow-unsigned-executable-memory": True,
                }),
            )
        elif tool == "python":
            launched.append(True)
        return subprocess.CompletedProcess(arguments, 0)

    temporary = MODULE.tempfile.mkdtemp
    monkeypatch.setattr(
        MODULE.tempfile, "mkdtemp", lambda *, prefix, dir: temporary(prefix=prefix, dir=tmp_path),
    )
    monkeypatch.setattr(MODULE, "_resolve_executable", lambda name: name)
    monkeypatch.setattr(MODULE, "_run", run)
    with pytest.raises(MODULE.DmgVerificationError, match="executable-memory entitlement"):
        MODULE._cold_boot_installed_launcher(
            Mount(), source, diagnostics, "python", "codesign",
            verify_native_memory_entitlements=True,
        )
    assert not launched
    assert not list(tmp_path.glob("tbk.*"))


@pytest.mark.parametrize(("setup_pin", "registry_pin"), [
    (None, None), ("a" * 64, None), (None, "b" * 64), ("a" * 64, "b" * 64),
])
def test_native_memory_policy_requires_both_verified_resource_pins(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    setup_pin: str | None, registry_pin: str | None,
) -> None:
    events = []
    app = tmp_path / "Launcher.app"
    (tmp_path / "fixture.dmg").write_bytes(b"fixture")

    class Mount:
        def __init__(self, _dmg):
            pass

        def attach(self):
            pass

        def application_bundle(self):
            return app

        def verify_mounted(self):
            pass

        def verify_native_setup_component(self, *_):
            events.append("setup-pin")

        def verify_native_registry_packs(self, *_):
            events.append("registry-pin")
            return ()

        def cleanup(self):
            pass

        def close(self):
            pass

    monkeypatch.setattr(MODULE, "MountedDmg", Mount)
    monkeypatch.setattr(MODULE, "_resolve_executable", lambda name: name)
    monkeypatch.setattr(MODULE, "_bind_executable", lambda *_: "python")
    monkeypatch.setattr(MODULE, "_run", lambda *args: subprocess.CompletedProcess(args, 0))
    monkeypatch.setattr(
        MODULE, "_verify_native_launcher_memory_entitlements",
        lambda *args: events.append("memory-entitlements"),
    )
    MODULE.verify_dmg(MODULE.argparse.Namespace(
        dmg=tmp_path / "fixture.dmg", repo_root=ROOT,
        expected_native_core_setup=None, expect_no_packvm=False,
        expected_native_setup_component_sha256=setup_pin,
        expected_native_setup_component_bytes=12 if setup_pin else None,
        expected_native_registry_packs_receipt_sha256=registry_pin,
        expected_manifest_sha256="c" * 64, target="aarch64-apple-darwin",
        installed_boot_diagnostics_dir=None,
    ))
    expected = ["setup-pin"] if setup_pin else []
    if registry_pin:
        expected.append("registry-pin")
    if setup_pin and registry_pin:
        expected.append("memory-entitlements")
    assert events == expected


def tempfile_parent_value() -> str:
    """Return macOS's legal /var alias to exercise the CI failure path."""
    candidate = os.environ.get("TMPDIR", "/var/tmp")
    if candidate.startswith("/var/"):
        return candidate
    return "/var/tmp"

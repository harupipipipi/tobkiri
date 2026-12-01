"""Focused no-download tests for direct macOS VZ allocation facts."""

from __future__ import annotations

import ast
import hashlib
import hmac
import io
import json
import os
import runpy
from collections.abc import Iterator
from dataclasses import replace
from contextlib import contextmanager
from pathlib import Path
import shutil
import threading
import textwrap
import time
from types import SimpleNamespace

import pytest

import ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner as macos_vz_provisioner
from ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner import (
    MacOSVZAssetManifest,
    MacOSVZProvisioner,
    PackVMHostCapacityError,
    VZ_ASSET_MANIFEST_SCHEMA,
    VZ_BUNDLE_MANIFEST_SCHEMA,
    VZ_RAW_EFI_IMAGE_DECLARED_BYTES,
    _MacOSVZHelperProcess,
    _file_digest,
    _parse_image_descriptor,
)
from core_runtime.packvm_lifecycle_v4 import (
    PackVMLifecycleV4,
    _cleanup_binding_is_retryable,
)
from core_runtime.process_identity import ProcessIdentityEvidence
from ecosystem.defaultspack.backend.sandbox.isolation.lima_runtime import (
    PackVMLimaProvisioner,
)
from ecosystem.defaultspack.backend.sandbox.isolation.packvm_image_cache import (
    PackVMPinnedImage,
    PackVMVerifiedImage,
)
from core_runtime.bootstrap.production_v4 import _authenticated_packvm_backend
from tobkiri_host.errors import BackendUnavailableError
from tobkiri_host.artifact_materialization import (
    MaterializedArtifactFile,
    MaterializedPackArtifact,
    _materialization_digest,
)
from tobkiri_host.macos_vz_supervisor import (
    MacOSVZAgentIdentity,
    MacOSVZHelperIdentity,
    MacOSVZLaunchAssets,
    MacOSVZSupervisorDriver,
)
from scripts.build_packvm_guest_bundle import build_guest_bundle


def _digest(value: bytes) -> str:
    return "sha256:" + hashlib.sha256(value).hexdigest()


def _private_file(path: Path, payload: bytes, mode: int = 0o600) -> Path:
    path.write_bytes(payload)
    path.chmod(mode)
    return path


def test_prelaunch_canonical_json_matches_cross_language_hmac_vector() -> None:
    """Keep Python prelaunch HMAC bytes aligned with the Swift helper."""

    payload = {"path": "/Users/é"}
    encoded = macos_vz_provisioner._canonical_bytes(payload)

    assert encoded == b'{"path":"/Users/\xc3\xa9"}'
    assert hmac.new(
        b"01234567890123456789012345678901", encoded, hashlib.sha256
    ).hexdigest() == "fd5fa037f203e451dd633ca6810db1125a6760b57851c0518ff963368d5d36cc"


def test_nocloud_network_seed_is_local_only_and_has_no_egress_configuration() -> None:
    """A local dummy link satisfies cloud-final without attaching a VZ NIC."""

    network_seed = macos_vz_provisioner._NOCLOUD_LOCAL_ONLY_NETWORK_CONFIG

    assert network_seed == (
        b"version: 2\n"
        b"renderer: networkd\n"
        b"dummy-devices:\n"
        b"  tobkiri0:\n"
        b"    addresses: [192.0.2.1/32]\n"
    )
    for forbidden in (b"gateway", b"routes", b"nameservers", b"dhcp", b"ethernet"):
        assert forbidden not in network_seed


def test_cloud_bootstrap_loads_packaged_guest_zipapp(tmp_path: Path) -> None:
    """Cloud-init must load the packaged runner format staged in the VM."""

    workspace = Path(__file__).resolve().parents[2]
    runtime_root = workspace / "tobkiri_runtime"
    runner_path = tmp_path / "packvm_guest_runner.py"
    runner_path.write_bytes(build_guest_bundle(runtime_root))
    template_path = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    )
    template = template_path.read_text(encoding="utf-8")
    assert 'runpy.run_path(str(install_dir / "packvm_guest_runner.py"))' in template
    assert "spec_from_file_location" not in template

    runner_globals = runpy.run_path(str(runner_path))
    assert runner_globals["__name__"] == "<run_path>"
    assert callable(runner_globals.get("materialize_seed_artifact"))


def test_cloud_bootstrap_emits_only_bounded_nonsecret_materialization_markers() -> None:
    """Debug console milestones identify bootstrap failure without seed/key data."""

    workspace = Path(__file__).resolve().parents[2]
    template = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    ).read_text(encoding="utf-8")

    assert 'phase "bootstrap-exit-${status}"' in template
    for marker in (
        "install-dir-ready",
        "runner-import-begin",
        "runner-imported",
        "seed-materialize-begin",
        "seed-materialize-oserror",
        "seed-materialize-capacity-rejected",
        "seed-materialize-validation-rejected",
        "seed-materialize-memory-rejected",
        "seed-materialize-unexpected-rejected",
        "seed-materialized",
        "service-written",
    ):
        assert f'phase("{marker}")' in template
    assert "os.open(\"/dev/hvc0\", os.O_WRONLY | os.O_CLOEXEC)" in template
    assert "agent-ed25519.pem" not in template.split("def phase(code: str)", 1)[1].split(
        "def regular", 1
    )[0]


def test_cloud_bootstrap_python_phase_writes_a_real_newline(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Rendered CIDATA code emits line-delimited, non-secret hvc0 milestones."""

    workspace = Path(__file__).resolve().parents[2]
    template = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    ).read_text(encoding="utf-8")
    start = template.index("      python3 - ")
    start = template.index("\n", start) + 1
    end = template.index("      PY\n", start)
    script = textwrap.dedent(template[start:end])
    parsed = ast.parse(script)
    phase = next(
        node
        for node in parsed.body
        if isinstance(node, ast.FunctionDef) and node.name == "phase"
    )
    namespace: dict[str, object] = {}
    exec("import os", namespace)
    exec(
        compile(
            ast.fix_missing_locations(ast.Module(body=[phase], type_ignores=[])),
            "rendered-cloud-init-phase.py",
            "exec",
        ),
        namespace,
    )
    opened: list[int] = []
    written: list[bytes] = []
    module_os = namespace["os"]
    monkeypatch.setattr(module_os, "open", lambda *_args: 41)
    monkeypatch.setattr(module_os, "write", lambda descriptor, value: written.append(value))
    monkeypatch.setattr(module_os, "close", lambda descriptor: opened.append(descriptor))

    phase_function = namespace["phase"]
    assert callable(phase_function)
    phase_function("seed-materialize-begin")

    assert written == [b"TOBKIRI_BOOTSTRAP:seed-materialize-begin\n"]
    assert opened == [41]


def test_cloud_bootstrap_starts_guest_service_without_multi_user_cycle() -> None:
    """Cloud-final must not wait on the target that waits on cloud-final."""

    workspace = Path(__file__).resolve().parents[2]
    template = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    ).read_text(encoding="utf-8")
    service = json.loads(
        (
            workspace
            / "tobkiri_launcher"
            / "packvm-vz-helper"
            / "Provisioning"
            / "guest_service_template.v1.json"
        ).read_text(encoding="utf-8")
    )

    unit = service["service_unit"]
    assert "After=local-fs.target" in unit
    assert "After=multi-user.target" not in unit
    assert "WantedBy=multi-user.target" in unit
    assert (
        "ExecStart=/usr/bin/python3 "
        "/usr/local/lib/tobkiri-packvm/packvm_guest_runner.py --serve-vsock"
    ) in unit
    assert "systemctl enable --now tobkiri-packvm-guest.service" not in template
    assert "systemctl enable tobkiri-packvm-guest.service" in template
    assert "systemctl start tobkiri-packvm-guest.service" in template


def test_cloud_bootstrap_runner_is_readable_to_the_unprivileged_pack_child(
    tmp_path: Path,
) -> None:
    """The bwrap child must read its separately bound runner after dropping UID."""

    workspace = Path(__file__).resolve().parents[2]
    template = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    ).read_text(encoding="utf-8")

    assert 'install_dir.mkdir(mode=0o700, exist_ok=False)' in template
    assert (
        'copy_private(runner_path, install_dir / "packvm_guest_runner.py", 0o755)'
        in template
    )
    assert 'copy_private(agent_config, runtime_dir / "agent-config.json", 0o600)' in template
    assert 'copy_private(agent_key, runtime_dir / "agent-ed25519.pem", 0o600)' in template

    embedded = textwrap.dedent(template.split("<<'PY'\n", 1)[1].split("\n      PY", 1)[0])
    module = ast.parse(embedded)
    bootstrap_copy = ast.Module(
        body=[
            node
            for node in module.body
            if isinstance(node, (ast.Import, ast.ImportFrom))
            or isinstance(node, ast.FunctionDef)
            and node.name in {"regular", "copy_private"}
        ],
        type_ignores=[],
    )
    namespace: dict[str, object] = {}
    exec(compile(bootstrap_copy, str(template), "exec"), namespace)
    source = tmp_path / "runner.py"
    source.write_bytes(b"runner")
    source.chmod(0o600)
    private_parent = tmp_path / "private"
    private_parent.mkdir(mode=0o700)
    installed = private_parent / "packvm_guest_runner.py"
    previous_umask = os.umask(0o077)
    try:
        namespace["copy_private"](source, installed, 0o755)  # type: ignore[operator]
    finally:
        os.umask(previous_umask)

    assert private_parent.stat().st_mode & 0o777 == 0o700
    assert installed.stat().st_mode & 0o777 == 0o755


def test_cloud_bootstrap_completes_dpkg_triggers_before_auditing() -> None:
    """The offline package install must not manufacture a pending trigger."""

    workspace = Path(__file__).resolve().parents[2]
    template = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Provisioning"
        / "cloud_init_template.yaml"
    ).read_text(encoding="utf-8")

    install = 'dpkg -i "$agent_mount/bubblewrap_arm64.deb"'
    audit = 'if [ -n "$(dpkg --audit)" ]; then'
    assert install in template
    assert "dpkg --no-triggers" not in template
    assert template.index(install) < template.index(audit)


def _materialized_artifact(seed: str = "fixture") -> MaterializedPackArtifact:
    """Build one small, fully self-consistent Host-captured artifact."""

    content = f"def tobkiri_packvm_invoke(*_): return {{'seed': '{seed}'}}\n".encode()
    implementation_digest = _digest(content)
    artifact_digest = _digest(f"artifact:{seed}".encode())
    files = (
        MaterializedArtifactFile(
            path="runtime/entry.py",
            digest=implementation_digest,
            executable=False,
            content=content,
        ),
    )
    materialization_digest = _materialization_digest(
        "fixture-pack",
        artifact_digest,
        "fixture-pack.entry",
        implementation_digest,
        "runtime/entry.py",
        files,
    )
    return MaterializedPackArtifact(
        pack_id="fixture-pack",
        artifact_digest=artifact_digest,
        function_id="fixture-pack.entry",
        implementation_digest=implementation_digest,
        implementation_path="runtime/entry.py",
        materialization_digest=materialization_digest,
        root_device=1,
        root_inode=1,
        files=files,
    )


def test_packvm_lifecycle_exposes_only_its_verified_backend_registration(
    tmp_path: Path,
) -> None:
    """Production capture reuses the lifecycle-owned provisioner facts."""

    facts = object()

    class Provisioner:
        state_path = tmp_path / "packvm-vz-attestation.json"

        def prepare_direct_vz(self) -> object:
            return facts

    lifecycle = PackVMLifecycleV4(provisioner=Provisioner())  # type: ignore[arg-type]

    assert lifecycle.production_backend_registration() is facts


def test_failed_cleanup_binding_can_be_retried() -> None:
    cleanup_id = "11111111-1111-1111-1111-111111111111"
    operations = {
        cleanup_id: {"operation_kind": "cleanup", "state": "failed"},
    }

    assert _cleanup_binding_is_retryable(
        operations, cleanup_id, "22222222-2222-2222-2222-222222222222"
    )
    operations[cleanup_id]["state"] = "running"
    assert not _cleanup_binding_is_retryable(
        operations, cleanup_id, "22222222-2222-2222-2222-222222222222"
    )


def test_failed_source_with_authenticated_state_uses_attested_cleanup(
    tmp_path: Path,
) -> None:
    """Keep authenticated-state cleanup out of orphan recovery."""

    cleaned = threading.Event()

    class Provisioner:
        state_path = tmp_path / "packvm-vz-attestation.json"

        def doctor(self) -> SimpleNamespace:
            return SimpleNamespace(instance=macos_vz_provisioner.VZ_INSTANCE)

        def cleanup(self, _confirmation: str) -> None:
            cleaned.set()

        def cleanup_failed_provision(
            self, _confirmation: str, _proof: dict[str, object]
        ) -> dict[str, object]:
            raise AssertionError("authenticated state must use ordinary cleanup")

    provisioner = Provisioner()
    provisioner.state_path.write_text("authenticated-state", encoding="utf-8")
    lifecycle = PackVMLifecycleV4(provisioner=provisioner)  # type: ignore[arg-type]
    session_id = "panel-session"
    source_id = "11111111-1111-1111-1111-111111111111"
    cleanup_id = "22222222-2222-2222-2222-222222222222"
    with lifecycle._journal_transaction():
        lifecycle._operations[source_id] = {
            "operation_id": source_id,
            "operation_kind": "provision",
            "state": "failed",
            "session_digest": _digest(session_id.encode()),
            "plan_digest": _digest(b"plan"),
            "recovery_proof": {"untrusted_by_provisioner": True},
            "updated_unix": 1,
        }
        lifecycle._persist_operations()

    queued = lifecycle.cleanup(
        {
            "confirmation": (
                f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
                f"{macos_vz_provisioner.VZ_INSTANCE}"
            ),
            "operation_id": cleanup_id,
            "source_operation_id": source_id,
        },
        session_id=session_id,
    )

    assert queued["cleanup_mode"] == "attested"
    assert cleaned.wait(timeout=2)


@pytest.fixture
def provisioner_fixture(tmp_path: Path) -> tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path]:
    """Build tiny verified inputs without a VM image download or VZ helper."""

    assets = tmp_path / "assets"
    assets.mkdir(mode=0o700)
    helper = _private_file(assets / "tobkiri-packvm-vz-helper", b"test-helper", 0o700)
    runner = _private_file(assets / "runner.py", b"print('runner')\n", 0o444)
    service = _private_file(
        assets / "guest_service_template.v1.json", b'{"service":"test"}\n', 0o444
    )
    bubblewrap = _private_file(assets / "bubblewrap_arm64.deb", b"deb", 0o444)
    descriptor = _private_file(
        assets / "bubblewrap_descriptor.v1.json", b'{"descriptor":"test"}\n', 0o444
    )
    cloud = _private_file(assets / "cloud-init.yaml", b"#cloud-config\n", 0o444)
    base = _private_file(tmp_path / "verified-base.raw", b"raw-efi-image")
    manifest = MacOSVZAssetManifest(
        helper_path=helper,
        helper_digest=_digest(helper.read_bytes()),
        helper_bundle_id="dev.tobkiri.launcher.packvm-vz-helper",
        helper_team_id="ABCDEFGHIJ",
        helper_signing_identity="Developer ID Application: Test (ABCDEFGHIJ)",
        agent_path=runner,
        agent_digest=_digest(runner.read_bytes()),
        guest_service_path=service,
        guest_service_digest=_digest(service.read_bytes()),
        bubblewrap_path=bubblewrap,
        bubblewrap_digest=_digest(bubblewrap.read_bytes()),
        bubblewrap_descriptor_path=descriptor,
        bubblewrap_descriptor_digest=_digest(descriptor.read_bytes()),
        config_path=cloud,
        config_digest=_digest(cloud.read_bytes()),
        image_source="https://example.invalid/direct.raw",
        image_digest=_file_digest(base),
        image_sha512=None,
        image_size_bytes=VZ_RAW_EFI_IMAGE_DECLARED_BYTES,
        architecture="aarch64-apple-darwin",
        manifest_digest=_digest(b"fixture"),
    )

    def prepare_efi(_root: Path, domain: str, path: Path, _key: bytes) -> dict[str, object]:
        _private_file(path, b"efi-store")
        metadata = path.stat()
        return {
            "domain_id": domain,
            "state": "prepared",
            "path": str(path),
            "digest": _file_digest(path),
            "device": str(metadata.st_dev),
            "inode": str(metadata.st_ino),
        }

    provisioner = MacOSVZProvisioner(
        state_dir=(tmp_path / "state").resolve(),
        platform_system="darwin",
        machine="arm64",
        clone_file=shutil.copyfile,
        disk_usage=lambda _path: SimpleNamespace(free=16 * 1024**3),
        efi_store_preparer=prepare_efi,
        helper_identity_verifier=lambda _manifest: (True, None),
    )
    state = {
        "base_image_path": str(base),
        "image_digest": manifest.image_digest,
        "attestation_digest": _digest(b"attestation"),
    }
    provisioner._require_manifest = lambda: manifest  # type: ignore[method-assign]
    provisioner._load_state = lambda: state  # type: ignore[method-assign]
    provisioner._verify_state_bindings = (  # type: ignore[method-assign]
        lambda _state, _manifest: None
    )
    return provisioner, manifest, base


@pytest.fixture
def attested_provisioner(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path]:
    """Use real authenticated lifecycle state with tiny verified assets."""
    provisioner, manifest, base = provisioner_fixture
    del provisioner._load_state
    del provisioner._verify_state_bindings
    provisioner._ensure_state_root()
    root = provisioner.state_path.parent / "instances" / macos_vz_provisioner.VZ_INSTANCE
    root.mkdir(mode=0o700)
    _private_file(root / "base-image.json", b"{}")
    state = {
        "version": macos_vz_provisioner.VZ_STATE_VERSION,
        "backend_id": macos_vz_provisioner.PACKVM_BACKEND_ID,
        "platform": macos_vz_provisioner.VZ_PLATFORM,
        "instance": macos_vz_provisioner.VZ_INSTANCE,
        "image_digest": manifest.image_digest,
        "image_source": manifest.image_source,
        "cloud_template_digest": manifest.config_digest,
        "helper_digest": manifest.helper_digest,
        "guest_runner_digest": manifest.agent_digest,
        "bubblewrap_digest": manifest.bubblewrap_digest,
        "host_build_digest": manifest.helper_digest,
        "instance_root": str(root),
        "instance_root_device": root.stat().st_dev,
        "instance_root_inode": root.stat().st_ino,
        "base_image_path": str(base),
        "stopped": False,
        **provisioner.recovery_identity(),
    }
    state["attestation_digest"] = macos_vz_provisioner._canonical_digest(state)
    state["authentication"] = provisioner._sign_state(state)
    macos_vz_provisioner._atomic_private_json(provisioner.state_path, state)
    return provisioner, manifest, root


def test_doctor_does_not_repeat_state_verification(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Doctor must not repeat state and image checks while building facts."""

    provisioner, _manifest, _base_image = attested_provisioner
    state_checks = 0

    def counted_verification(_state: object, _manifest: object) -> None:
        nonlocal state_checks
        state_checks += 1

    monkeypatch.setattr(provisioner, "_verify_state_bindings", counted_verification)
    provisioner.doctor()
    assert state_checks == 1


def _write_failed_recovery(
    provisioner: MacOSVZProvisioner,
    manifest: MacOSVZAssetManifest,
) -> tuple[Path, dict[str, object]]:
    """Create one signed tiny orphan fixture and return its public proof."""

    provisioner._ensure_state_root()
    root = (
        provisioner.state_path.parent
        / "instances"
        / macos_vz_provisioner.VZ_INSTANCE
    )
    root.mkdir(mode=0o700)
    _private_file(root / "partial", b"orphan")
    recovery: dict[str, object] = {
        "version": macos_vz_provisioner.VZ_STATE_VERSION,
        "backend_id": macos_vz_provisioner.PACKVM_BACKEND_ID,
        "instance": macos_vz_provisioner.VZ_INSTANCE,
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
        "config_digest": manifest.config_digest,
        "image_digest": manifest.image_digest,
        "guest_runner_digest": manifest.agent_digest,
        "host_build_digest": manifest.helper_digest,
        "instance_root": str(root),
        "instance_root_device": root.stat().st_dev,
        "instance_root_inode": root.stat().st_ino,
        **provisioner.recovery_identity(),
    }
    macos_vz_provisioner._atomic_private_json(
        provisioner.recovery_path,
        provisioner._signed_recovery(recovery),
    )
    return root, recovery


def test_stopped_instance_remains_authenticated_and_can_be_cleaned(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Stopping must not corrupt the state needed for subsequent cleanup."""
    provisioner, _manifest, root = attested_provisioner
    provisioner.stop(
        f"{macos_vz_provisioner.PACKVM_STOP_PREFIX} {macos_vz_provisioner.VZ_INSTANCE}"
    )
    assert provisioner._load_state()["stopped"] is True
    assert provisioner.doctor().ready is False
    provisioner.cleanup(
        f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} {macos_vz_provisioner.VZ_INSTANCE}"
    )
    assert not root.exists()
    assert not provisioner.state_path.exists()


def test_updated_assets_do_not_trap_authenticated_old_instance(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """A release update blocks execution but must permit exact explicit cleanup."""
    provisioner, manifest, root = attested_provisioner
    provisioner._require_manifest = lambda: replace(
        manifest, config_digest=_digest(b"new release template")
    )
    assert provisioner.doctor().ready is False
    provisioner.cleanup(
        f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} {macos_vz_provisioner.VZ_INSTANCE}"
    )
    assert not root.exists()


@pytest.mark.parametrize("failure", ["tampered_state", "replaced_root", "live_domain"])
def test_lifecycle_cleanup_retains_unverified_or_live_resources(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    failure: str,
) -> None:
    """Release recovery must retain authentication, ownership and live-domain fences."""
    provisioner, _manifest, root = attested_provisioner
    if failure == "tampered_state":
        state = json.loads(provisioner.state_path.read_text())
        state["stopped"] = True
        macos_vz_provisioner._atomic_private_json(provisioner.state_path, state)
    elif failure == "replaced_root":
        root.rename(root.with_name("original-retained"))
        root.mkdir(mode=0o700)
        _private_file(root / "foreign", b"preserve")
    else:
        domains = provisioner.state_path.parent / "domains"
        domains.mkdir(mode=0o700)
        (domains / "active").mkdir(mode=0o700)
    with pytest.raises(ValueError):
        provisioner.cleanup(
            f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} {macos_vz_provisioner.VZ_INSTANCE}"
        )
    assert root.exists()
    assert provisioner.state_path.exists()


@pytest.mark.parametrize("operation", ["stop", "cleanup", "allocate"])
def test_lifecycle_rechecks_state_after_acquiring_mutation_lock(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    operation: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An authenticated state replacement cannot inherit an older mutation claim."""
    provisioner, _manifest, root = attested_provisioner
    gate = provisioner.operation_gate

    @contextmanager
    def gate_after_state_rotation(
        name: str,
        binding: dict[str, str | int],
        **options: bool,
    ) -> Iterator[None]:
        with gate(name, binding, **options):
            updated = provisioner._load_state()
            updated["created_unix"] = 123
            provisioner._write_attested_state(updated)
            yield

    monkeypatch.setattr(provisioner, "operation_gate", gate_after_state_rotation)
    prefix = (
        macos_vz_provisioner.PACKVM_STOP_PREFIX if operation == "stop"
        else macos_vz_provisioner.PACKVM_CLEANUP_PREFIX
    )
    with pytest.raises(ValueError, match="lifecycle state changed"):
        if operation == "allocate":
            artifact = _materialized_artifact()
            provisioner.allocate(
                domain_id="domain.rotated",
                reservation_id="reservation-rotated",
                lease_id="lease-rotated",
                channel_key=b"k" * 32,
                artifact_digest=artifact.artifact_digest,
                executable_digest=artifact.implementation_digest,
                materialization_digest=artifact.materialization_digest,
                artifact=artifact,
            )
        else:
            getattr(provisioner, operation)(f"{prefix} {macos_vz_provisioner.VZ_INSTANCE}")
    assert root.exists()
    assert provisioner._load_state()["stopped"] is False
    assert not (provisioner.state_path.parent / "domains").exists()


@pytest.mark.parametrize("changed", [None, "config_digest", "plan_digest", "session_digest"])
def test_provision_recovery_uses_the_attested_cloud_template(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    changed: str | None,
) -> None:
    """Reconcile the real state format without accepting a different receipt."""
    provisioner, manifest, _root = attested_provisioner
    state = provisioner._load_state()
    state.update({
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
        "protocol_ready": True,
    })
    provisioner._write_attested_state(state)
    proof = {key: state.get(key) for key in macos_vz_provisioner._recovery_fields()}
    proof["config_digest"] = manifest.config_digest
    before = provisioner.state_path.read_bytes()
    if changed:
        proof[changed] = _digest(b"different")
        with pytest.raises(ValueError, match="recovery proof changed"):
            provisioner.recover_provision_operation(proof)
    else:
        assert provisioner.recover_provision_operation(proof).ready is True
    assert provisioner.state_path.read_bytes() == before


def test_operation_gate_adopts_only_an_exact_stale_owner_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    provisioner, _manifest, _base = provisioner_fixture
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }
    provisioner.mutation_claim_path.parent.mkdir(parents=True, mode=0o700)
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": "tobkiri-packvm-v4",
                "owner_pid": 99_999_999,
                "binding": binding,
            }
        ).encode(),
    )
    monkeypatch.setattr(macos_vz_provisioner, "_process_is_alive", lambda _pid: False)

    with provisioner.operation_gate("provision", binding, recover_claim=True):
        claim = json.loads(provisioner.mutation_claim_path.read_text())
        assert claim["owner_pid"] == os.getpid()

    assert not provisioner.mutation_claim_path.exists()


def test_preflight_provision_failure_does_not_strand_owner_claim(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Only failures with orphan recovery evidence retain a provision claim."""

    provisioner, _manifest, _root = attested_provisioner
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }

    with pytest.raises(ValueError, match="already provisioned"):
        with provisioner.operation_gate(
            "provision", binding, preserve_claim_on_error=True
        ):
            raise ValueError("PackVM VZ is already provisioned")

    assert not provisioner.recovery_path.exists()
    assert not provisioner.mutation_claim_path.exists()


def test_invalid_recovery_does_not_preserve_failed_provision_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Existence alone is not enough to retain a failed mutation owner."""

    provisioner, _manifest, _base = provisioner_fixture
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }

    with pytest.raises(ValueError, match="failed after invalid evidence"):
        with provisioner.operation_gate(
            "provision", binding, preserve_claim_on_error=True
        ):
            _private_file(provisioner.recovery_path, b"{}")
            raise ValueError("failed after invalid evidence")

    assert provisioner.recovery_path.exists()
    assert not provisioner.mutation_claim_path.exists()


def test_cleanup_adopts_stale_preflight_claim_for_authenticated_instance(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Explicit attested cleanup can retire a legacy preflight owner claim."""

    provisioner, _manifest, root = attested_provisioner
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"new plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }
    provisioner.mutation_claim_path.parent.mkdir(
        parents=True, mode=0o700, exist_ok=True
    )
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": binding,
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )

    provisioner.cleanup(
        f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
        f"{macos_vz_provisioner.VZ_INSTANCE}"
    )

    assert not root.exists()
    assert not provisioner.state_path.exists()
    assert not provisioner.mutation_claim_path.exists()


def test_cleanup_rejects_live_preflight_claim(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """An active provision owner still fences explicit attested cleanup."""

    provisioner, _manifest, root = attested_provisioner
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": os.getpid(),
                "binding": {
                    "session_digest": _digest(b"session"),
                    "plan_digest": _digest(b"plan"),
                    "ceremony_nonce_digest": _digest(b"nonce"),
                },
            }
        ).encode(),
    )

    with pytest.raises(ValueError, match="unresolved owner claim"):
        provisioner.cleanup(
            f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
            f"{macos_vz_provisioner.VZ_INSTANCE}"
        )

    assert root.exists()
    assert provisioner.state_path.exists()
    assert provisioner.mutation_claim_path.exists()


def test_cleanup_reclaims_reused_pid_claim(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A live PID with a mismatched start identity is a dead reused owner."""

    provisioner, _manifest, root = attested_provisioner
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": os.getpid(),
                "owner_identity": "darwin:1:1:000000",
                "binding": {
                    "session_digest": _digest(b"session"),
                    "plan_digest": _digest(b"plan"),
                    "ceremony_nonce_digest": _digest(b"nonce"),
                },
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner,
        "process_start_identity",
        lambda pid: ProcessIdentityEvidence(
            "live", f"darwin:{pid}:9:000001"
        ),
    )

    provisioner.cleanup(
        f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
        f"{macos_vz_provisioner.VZ_INSTANCE}"
    )

    assert not root.exists()
    assert not provisioner.mutation_claim_path.exists()


def test_cleanup_rejects_matching_identity_claim(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A live PID with a matching start identity is still the owner."""

    provisioner, _manifest, root = attested_provisioner
    identity = f"darwin:{os.getpid()}:9:000001"
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": os.getpid(),
                "owner_identity": identity,
                "binding": {
                    "session_digest": _digest(b"session"),
                    "plan_digest": _digest(b"plan"),
                    "ceremony_nonce_digest": _digest(b"nonce"),
                },
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner,
        "process_start_identity",
        lambda pid: ProcessIdentityEvidence("live", identity),
    )

    with pytest.raises(ValueError, match="unresolved owner claim"):
        provisioner.cleanup(
            f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
            f"{macos_vz_provisioner.VZ_INSTANCE}"
        )

    assert root.exists()
    assert provisioner.mutation_claim_path.exists()


def test_interrupted_allocation_recovery_is_exact_and_idempotent(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A dead pre-launch allocation yields one durable supervisor receipt."""

    provisioner, manifest, _instance_root = attested_provisioner
    lifecycle = PackVMLifecycleV4(provisioner)
    state = provisioner._load_state()
    driver = MacOSVZSupervisorDriver(
        transport_factory=None,
        helper_path=manifest.helper_path,
        helper_identity=MacOSVZHelperIdentity(
            binary_digest=manifest.helper_digest,
            code_digest=manifest.helper_digest,
            bundle_id=manifest.helper_bundle_id,
            team_id=manifest.helper_team_id,
            signing_identity=manifest.helper_signing_identity,
        ),
        launch_assets=MacOSVZLaunchAssets(
            base_image_digest=manifest.image_digest,
            base_image_path=str(state["base_image_path"]),
            agent_template_digest=manifest.agent_digest,
            config_template_digest=manifest.config_digest,
            base_image_read_only=True,
        ),
        agent_identity=MacOSVZAgentIdentity(agent_digest=manifest.agent_digest),
        domain_allocator=provisioner,
    )
    domain_id = "domain.provider.0123456789abcdef01234567.1"
    reservation_id = "reservation-fixture"
    executable_digest = _digest(b"implementation")
    lease_id = macos_vz_provisioner._canonical_digest(
        {
            "reservation_id": reservation_id,
            "executable": executable_digest,
            "backend": driver.backend_digest,
        }
    )
    binding = {
        "domain_digest": macos_vz_provisioner._digest_text(domain_id),
        "reservation_digest": macos_vz_provisioner._digest_text(reservation_id),
        "lease_digest": macos_vz_provisioner._digest_text(lease_id),
    }
    allocation_name = macos_vz_provisioner._digest_text(
        f"{domain_id}\0{reservation_id}\0{lease_id}"
    )[7:]
    root = provisioner.state_path.parent / "domains" / allocation_name
    root.mkdir(parents=True, mode=0o700)
    _private_file(root / "agent-seed.iso", b"partial")
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "allocate",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": binding,
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )
    _private_file(root / "allocation.json", b"{}")
    assert not lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    assert root.is_dir()
    assert provisioner.mutation_claim_path.is_file()
    assert not provisioner.allocation_recovery_path.exists()
    (root / "allocation.json").unlink()

    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: True
    )
    assert not lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    assert root.is_dir()
    assert provisioner.mutation_claim_path.is_file()
    assert not provisioner.allocation_recovery_path.exists()

    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )

    assert lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    assert not root.exists()
    assert not provisioner.mutation_claim_path.exists()
    assert provisioner.allocation_recovery_path.is_file()
    assert lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    assert not lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id="other-reservation",
        executable_digest=executable_digest,
    )


@pytest.mark.parametrize("owner_pid", [None, True, 0, -1, "123"])
def test_cleanup_rejects_malformed_preflight_claim_owner(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    owner_pid: object,
) -> None:
    """Malformed durable owner identity is unresolved, never assumed dead."""

    provisioner, _manifest, root = attested_provisioner
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": owner_pid,
                "binding": {
                    "session_digest": _digest(b"session"),
                    "plan_digest": _digest(b"plan"),
                    "ceremony_nonce_digest": _digest(b"nonce"),
                },
            }
        ).encode(),
    )

    with pytest.raises(ValueError, match="unresolved owner claim"):
        provisioner.cleanup(
            f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
            f"{macos_vz_provisioner.VZ_INSTANCE}"
        )

    assert root.exists()
    assert provisioner.state_path.exists()
    assert provisioner.mutation_claim_path.exists()


def test_failed_provision_cleanup_rejects_missing_owner_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Signed orphan proof cannot fabricate the durable mutation owner."""

    provisioner, manifest, _base = provisioner_fixture
    root, proof = _write_failed_recovery(provisioner, manifest)

    with pytest.raises(ValueError, match="recovery claim is unavailable"):
        provisioner.cleanup_failed_provision(
            (
                f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
                f"{macos_vz_provisioner.VZ_INSTANCE}"
            ),
            proof,
        )

    assert root.exists()
    assert provisioner.recovery_path.exists()


def test_failed_provision_cleanup_rejects_mismatched_owner_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Orphan cleanup cannot adopt a claim from a different failed ceremony."""

    provisioner, manifest, _base = provisioner_fixture
    root, proof = _write_failed_recovery(provisioner, manifest)
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": {
                    "session_digest": proof["session_digest"],
                    "plan_digest": _digest(b"other-plan"),
                    "ceremony_nonce_digest": proof["ceremony_nonce_digest"],
                },
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )

    with pytest.raises(ValueError, match="unresolved owner claim"):
        provisioner.cleanup_failed_provision(
            (
                f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
                f"{macos_vz_provisioner.VZ_INSTANCE}"
            ),
            proof,
        )

    assert root.exists()
    assert provisioner.recovery_path.exists()


def test_failed_provision_cleanup_adopts_exact_stale_owner_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exact signed orphan proof may recover only its stale durable claim."""

    provisioner, manifest, _base = provisioner_fixture
    root, proof = _write_failed_recovery(provisioner, manifest)
    binding = {
        field: proof[field]
        for field in (
            "session_digest",
            "plan_digest",
            "ceremony_nonce_digest",
        )
    }
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": binding,
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )

    result = provisioner.cleanup_failed_provision(
        (
            f"{macos_vz_provisioner.PACKVM_CLEANUP_PREFIX} "
            f"{macos_vz_provisioner.VZ_INSTANCE}"
        ),
        proof,
    )

    assert result == {"missing": False}
    assert not root.exists()
    assert not provisioner.recovery_path.exists()
    assert not provisioner.mutation_claim_path.exists()


def test_legacy_empty_recovery_root_is_bound_before_cleanup(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    provisioner, _manifest, _base = provisioner_fixture
    root = provisioner.mutation_claim_path.parent / "instances" / "tobkiri-packvm-v4"
    root.mkdir(parents=True, mode=0o700)
    recovery = {"instance_root": str(root)}

    bound = provisioner._bind_legacy_empty_recovery_root(root, recovery)

    assert bound["instance_root_device"] == root.stat().st_dev
    assert bound["instance_root_inode"] == root.stat().st_ino


def test_allocate_creates_per_domain_cow_efi_and_seeds(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Each allocation owns generated keys/seeds and cleans all mutable files."""

    provisioner, manifest, base = provisioner_fixture
    artifact = _materialized_artifact()
    allocation = provisioner.allocate(
        domain_id="domain.conversation",
        reservation_id="reservation-1",
        lease_id="lease-1",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    root = Path(allocation.run_root)
    assert Path(allocation.cow_disk_path).read_bytes() == base.read_bytes()
    assert Path(allocation.cow_disk_path).stat().st_size == base.stat().st_size
    assert allocation.cow_disk_digest == manifest.image_digest
    assert Path(allocation.efi_store_path).is_file()
    assert Path(allocation.agent_seed_path).stat().st_size % 512 == 0
    assert Path(allocation.config_seed_path).stat().st_size % 512 == 0
    agent_seed = Path(allocation.agent_seed_path).read_bytes()
    config_seed = Path(allocation.config_seed_path).read_bytes()
    assert b"guest_service_template.v1.json;1" in agent_seed
    assert b"bubblewrap_descriptor.v1.json;1" in agent_seed
    assert b"bubblewrap_arm64.deb;1" in agent_seed
    assert b"agent-config.json;1" in config_seed
    assert b"agent-ed25519.pem;1" in config_seed
    assert b"artifact-seed.v1.bin;1" in config_seed
    assert b"tobkiri-packvm-artifact-seed.v1\0" in config_seed
    assert b"BEGIN PRIVATE KEY" in config_seed
    assert artifact.artifact_digest in config_seed.decode("latin1")
    assert allocation.guest_public_key_digest in config_seed.decode("latin1")
    assert not (root / "artifact-seed.v1.bin").exists()
    assert not (root / "agent-ed25519.pem").exists()
    assert not (root / "agent-config.json").exists()

    provisioner.release(allocation)
    assert not root.exists()


def test_allocate_sweeps_dead_owner_domain_roots(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """A dead owner's resident domain is reclaimed before capacity is checked."""

    provisioner, _manifest, _base = provisioner_fixture
    artifact = _materialized_artifact()
    stale = provisioner.allocate(
        domain_id="domain.stale",
        reservation_id="reservation-stale",
        lease_id="lease-stale",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )
    stale_root = Path(stale.run_root)
    record = json.loads((stale_root / "allocation.json").read_text())
    assert record["owner_pid"] == os.getpid()
    record["owner_pid"] = 99_999_999
    macos_vz_provisioner._atomic_private_json(
        stale_root / "allocation.json", record
    )

    live = provisioner.allocate(
        domain_id="domain.live",
        reservation_id="reservation-live",
        lease_id="lease-live",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    assert not stale_root.exists()
    assert Path(live.run_root).is_dir()
    live_record = json.loads(
        (Path(live.run_root) / "allocation.json").read_text()
    )
    assert live_record["owner_pid"] == os.getpid()
    provisioner.release(live)


def test_allocate_keeps_live_and_untracked_domain_roots(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Live-owner and ownerless roots are never swept by another allocate."""

    provisioner, _manifest, _base = provisioner_fixture
    artifact = _materialized_artifact()
    live = provisioner.allocate(
        domain_id="domain.retained",
        reservation_id="reservation-retained",
        lease_id="lease-retained",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )
    live_root = Path(live.run_root)
    legacy_root = provisioner._state_dir / "domains" / "legacy-root"
    legacy_root.mkdir(mode=0o700)
    macos_vz_provisioner._atomic_private_json(
        legacy_root / "allocation.json",
        {
            "domain_id": "domain.legacy",
            "reservation_id": "reservation-legacy",
            "lease_id": "lease-legacy",
            "run_root": str(legacy_root),
            "cow_disk_path": str(legacy_root / "boot-cow.raw"),
            "efi_store_path": str(legacy_root / "efi-variable-store.bin"),
        },
    )

    other = provisioner.allocate(
        domain_id="domain.other",
        reservation_id="reservation-other",
        lease_id="lease-other",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    assert live_root.is_dir()
    assert legacy_root.is_dir()
    provisioner.release(live)
    provisioner.release(other)


def test_routine_operation_reclaims_dead_owner_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A crashed mutation's claim cannot deadlock later routine lifecycle ops."""

    provisioner, _manifest, _base = provisioner_fixture
    provisioner.mutation_claim_path.parent.mkdir(parents=True, mode=0o700)
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "allocate",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": {"domain_digest": _digest(b"other-domain")},
            }
        ).encode(),
    )
    monkeypatch.setattr(macos_vz_provisioner, "_process_is_alive", lambda _pid: False)

    artifact = _materialized_artifact()
    allocation = provisioner.allocate(
        domain_id="domain.reclaimed",
        reservation_id="reservation-reclaimed",
        lease_id="lease-reclaimed",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    assert Path(allocation.run_root).is_dir()
    assert not provisioner.mutation_claim_path.exists()
    provisioner.release(allocation)


def test_provision_ceremony_keeps_strict_dead_claim_semantics(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Provision never adopts a dead claim bound to a different ceremony."""

    provisioner, _manifest, _base = provisioner_fixture
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }
    provisioner.mutation_claim_path.parent.mkdir(parents=True, mode=0o700)
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "provision",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": {
                    **binding,
                    "plan_digest": _digest(b"other-plan"),
                },
            }
        ).encode(),
    )
    monkeypatch.setattr(macos_vz_provisioner, "_process_is_alive", lambda _pid: False)

    with pytest.raises(ValueError, match="unresolved owner claim"):
        with provisioner.operation_gate("provision", binding):
            pass


def test_allocate_sweeps_incomplete_domain_roots(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Roots abandoned before ``allocation.json`` are reclaimable residue."""

    provisioner, _manifest, _base = provisioner_fixture
    provisioner._state_dir.mkdir(mode=0o700)
    (provisioner._state_dir / "domains").mkdir(mode=0o700)
    partial = provisioner._state_dir / "domains" / "partial-root"
    partial.mkdir(mode=0o700)
    _private_file(partial / "cow.partial", b"partial")

    artifact = _materialized_artifact()
    allocation = provisioner.allocate(
        domain_id="domain.after-partial",
        reservation_id="reservation-after-partial",
        lease_id="lease-after-partial",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    assert not partial.exists()
    assert Path(allocation.run_root).is_dir()
    provisioner.release(allocation)


def test_helper_exchange_bound_derives_from_request_deadline() -> None:
    """Invoke exchanges outlive the fixed bound only until the op deadline."""

    envelope = {"deadline_monotonic": str(time.monotonic() + 200.0)}
    bound = macos_vz_provisioner._exchange_wait_bound(envelope)
    assert bound == pytest.approx(230.0, abs=1.0)
    assert macos_vz_provisioner._exchange_wait_bound({}) == 120.0
    expired = {"deadline_monotonic": str(time.monotonic() - 5.0)}
    assert macos_vz_provisioner._exchange_wait_bound(expired) == 30.0


def test_helper_exchange_bound_reads_nested_request_deadline() -> None:
    """Real supervisor envelopes nest the deadline inside ``request``."""

    envelope = {"request": {"deadline_monotonic": str(time.monotonic() + 200.0)}}
    bound = macos_vz_provisioner._exchange_wait_bound(envelope)
    assert bound == pytest.approx(230.0, abs=1.0)
    huge = {"request": {"deadline_monotonic": str(time.monotonic() + 10_000.0)}}
    assert macos_vz_provisioner._exchange_wait_bound(huge) == 600.0
    malformed = {"request": {"deadline_monotonic": "not-a-number"}}
    assert macos_vz_provisioner._exchange_wait_bound(malformed) == 120.0


def test_provision_adopts_dead_routine_claim(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A dead routine claim cannot block provision or recovery ceremonies."""

    provisioner, _manifest, _base = provisioner_fixture
    provisioner.mutation_claim_path.parent.mkdir(parents=True, mode=0o700)
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "release",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": {"domain_digest": _digest(b"other-domain")},
            }
        ).encode(),
    )
    monkeypatch.setattr(macos_vz_provisioner, "_process_is_alive", lambda _pid: False)
    binding = {
        "session_digest": _digest(b"session"),
        "plan_digest": _digest(b"plan"),
        "ceremony_nonce_digest": _digest(b"nonce"),
    }

    with provisioner.operation_gate("provision", binding):
        pass

    assert not provisioner.mutation_claim_path.exists()


def test_allocate_recovers_same_domain_retry_residue(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """A crashed allocate's own residue cannot deadlock its retry."""

    provisioner, _manifest, _base = provisioner_fixture
    provisioner._state_dir.mkdir(mode=0o700)
    (provisioner._state_dir / "domains").mkdir(mode=0o700)
    allocation_name = macos_vz_provisioner._digest_text(
        "domain.retry\0reservation-retry\0lease-retry"
    )[7:]
    residue = provisioner._state_dir / "domains" / allocation_name
    residue.mkdir(mode=0o700)
    _private_file(residue / "cow.partial", b"partial")

    artifact = _materialized_artifact()
    allocation = provisioner.allocate(
        domain_id="domain.retry",
        reservation_id="reservation-retry",
        lease_id="lease-retry",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )

    assert Path(allocation.run_root).is_dir()
    provisioner.release(allocation)


def test_adopted_allocate_claim_still_recovers_interrupted_allocation(
    attested_provisioner: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Adopting a dead ``allocate`` claim preserves its recovery proof.

    A routine op that adopts a crashed allocation's claim must leave enough
    durable evidence for ``recover_interrupted_allocation`` to complete the
    admission-ledger release ceremony.
    """

    provisioner, manifest, _instance_root = attested_provisioner
    lifecycle = PackVMLifecycleV4(provisioner)
    state = provisioner._load_state()
    driver = MacOSVZSupervisorDriver(
        transport_factory=None,
        helper_path=manifest.helper_path,
        helper_identity=MacOSVZHelperIdentity(
            binary_digest=manifest.helper_digest,
            code_digest=manifest.helper_digest,
            bundle_id=manifest.helper_bundle_id,
            team_id=manifest.helper_team_id,
            signing_identity=manifest.helper_signing_identity,
        ),
        launch_assets=MacOSVZLaunchAssets(
            base_image_digest=manifest.image_digest,
            base_image_path=str(state["base_image_path"]),
            agent_template_digest=manifest.agent_digest,
            config_template_digest=manifest.config_digest,
            base_image_read_only=True,
        ),
        agent_identity=MacOSVZAgentIdentity(agent_digest=manifest.agent_digest),
        domain_allocator=provisioner,
    )
    domain_id = "domain.provider.0123456789abcdef01234567.9"
    reservation_id = "reservation-orphaned"
    executable_digest = _digest(b"implementation")
    lease_id = macos_vz_provisioner._canonical_digest(
        {
            "reservation_id": reservation_id,
            "executable": executable_digest,
            "backend": driver.backend_digest,
        }
    )
    binding = {
        "domain_digest": macos_vz_provisioner._digest_text(domain_id),
        "reservation_digest": macos_vz_provisioner._digest_text(reservation_id),
        "lease_digest": macos_vz_provisioner._digest_text(lease_id),
    }
    _private_file(
        provisioner.mutation_claim_path,
        json.dumps(
            {
                "version": 1,
                "operation": "allocate",
                "instance": macos_vz_provisioner.VZ_INSTANCE,
                "owner_pid": 99_999_999,
                "binding": binding,
            }
        ).encode(),
    )
    monkeypatch.setattr(
        macos_vz_provisioner, "_process_is_alive", lambda _pid: False
    )

    artifact = _materialized_artifact()
    allocation = provisioner.allocate(
        domain_id="domain.adopter",
        reservation_id="reservation-adopter",
        lease_id="lease-adopter",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )
    assert not provisioner.mutation_claim_path.exists()
    assert provisioner.orphaned_allocation_claims_path.is_file()
    provisioner.release(allocation)

    assert lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    assert provisioner.allocation_recovery_path.is_file()
    assert lifecycle.recover_interrupted_allocation(
        domain_id=domain_id,
        reservation_id=reservation_id,
        executable_digest=executable_digest,
    )
    journal = json.loads(
        provisioner.orphaned_allocation_claims_path.read_text()
    )
    assert not journal["entries"]


def test_prepare_declares_three_gib_download_without_downloading(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The plan asks for explicit consent and capacity before fetching 3 GiB."""

    provisioner, manifest, _base = provisioner_fixture
    monkeypatch.setattr(provisioner, "_load_manifest_for_plan", lambda: (manifest, None))
    monkeypatch.setattr(provisioner.image_cache, "status", lambda _authority: ("absent", None))
    monkeypatch.setattr(
        provisioner,
        "_disk_usage",
        lambda _path: SimpleNamespace(free=20 * 1024 * 1024 * 1024),
    )

    plan = provisioner.prepare()

    assert plan.image_download_required is True
    assert plan.image_download_bytes == VZ_RAW_EFI_IMAGE_DECLARED_BYTES
    assert plan.image_size_bytes == VZ_RAW_EFI_IMAGE_DECLARED_BYTES
    assert plan.disk_size_bytes == VZ_RAW_EFI_IMAGE_DECLARED_BYTES
    assert plan.host_free_space_required_bytes == (
        3 * VZ_RAW_EFI_IMAGE_DECLARED_BYTES
        + macos_vz_provisioner.VZ_HOST_STORAGE_RESERVE_BYTES
        + (
            macos_vz_provisioner.VZ_DEFAULT_INTERACTIVE_SEED_COPIES
            * macos_vz_provisioner._MAX_ARTIFACT_SEED_BYTES
        )
    )


def test_prepare_reserves_exact_raw_cow_size_when_the_image_is_cached(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A verified 3 GiB raw image gets a 3 GiB clone, never a 4 GiB sparse disk."""

    provisioner, manifest, _base = provisioner_fixture
    required = (
        2 * VZ_RAW_EFI_IMAGE_DECLARED_BYTES
        + macos_vz_provisioner.VZ_HOST_STORAGE_RESERVE_BYTES
        + (
            macos_vz_provisioner.VZ_DEFAULT_INTERACTIVE_SEED_COPIES
            * macos_vz_provisioner._MAX_ARTIFACT_SEED_BYTES
        )
    )
    monkeypatch.setattr(provisioner, "_load_manifest_for_plan", lambda: (manifest, None))
    monkeypatch.setattr(
        provisioner.image_cache,
        "status",
        lambda _authority: ("verified_source", None),
    )
    monkeypatch.setattr(
        provisioner,
        "_disk_usage",
        lambda _path: SimpleNamespace(free=required),
    )

    plan = provisioner.prepare()

    assert plan.launcher_reason is None
    assert plan.image_download_required is False
    assert plan.disk_size_bytes == VZ_RAW_EFI_IMAGE_DECLARED_BYTES
    assert plan.host_free_space_required_bytes == required


def test_allocate_rechecks_exact_artifact_peak_capacity_before_mutation(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A valid large seed cannot fail midway after a stale generic preflight."""

    provisioner, _manifest, _base = provisioner_fixture
    artifact = _materialized_artifact("capacity")
    required = provisioner._required_allocation_space(artifact)
    monkeypatch.setattr(
        provisioner,
        "_disk_usage",
        lambda _path: SimpleNamespace(free=required - 1),
    )

    with pytest.raises(PackVMHostCapacityError) as raised:
        provisioner.allocate(
            domain_id="domain.capacity",
            reservation_id="reservation-capacity",
            lease_id="lease-capacity",
            channel_key=b"k" * 32,
            artifact_digest=artifact.artifact_digest,
            executable_digest=artifact.implementation_digest,
            materialization_digest=artifact.materialization_digest,
            artifact=artifact,
        )

    assert raised.value.to_dict() == {
        "code": "PACKVM_HOST_CAPACITY_INSUFFICIENT",
        "required_bytes": required,
        "available_bytes": required - 1,
    }

    domains = provisioner._state_dir / "domains"
    assert not domains.exists()


def test_prepare_accepts_exact_two_domain_capacity(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Cached setup accepts the exact presentation-plus-saved capacity floor."""

    provisioner, manifest, _base = provisioner_fixture
    required = provisioner._required_host_space(0)
    monkeypatch.setattr(provisioner, "_load_manifest_for_plan", lambda: (manifest, None))
    monkeypatch.setattr(
        provisioner.image_cache,
        "status",
        lambda _authority: ("verified_source", None),
    )
    monkeypatch.setattr(
        provisioner,
        "_disk_usage",
        lambda _path: SimpleNamespace(free=required),
    )

    plan = provisioner.prepare()

    assert plan.launcher_reason is None
    assert plan.host_free_space_required_bytes == required
    assert required == 8_640_266_360


def test_direct_terminate_keeps_domain_owned_until_stop_and_diagnostics_close() -> None:
    """Binding failures and VZ stop failures must leave termination retryable."""

    workspace = Path(__file__).resolve().parents[2]
    source = (
        workspace
        / "tobkiri_launcher"
        / "packvm-vz-helper"
        / "Sources"
        / "PackVMVZCore"
        / "VZSupervisor.swift"
    ).read_text(encoding="utf-8")
    body = source.split("public func directTerminate(", 1)[1].split(
        "public func invoke(", 1
    )[0]

    assert body.index("activeDirectDomain(domainID)") < body.index(
        "DOMAIN_BINDING_MISMATCH"
    )
    assert body.index("DOMAIN_BINDING_MISMATCH") < body.index("try stop(")
    assert body.index("try stop(") < body.index("domain.diagnostics.close()")
    assert body.index("domain.diagnostics.close()") < body.index(
        "removeDirectDomain(domainID)"
    )


def test_instance_creation_compares_descriptor_bare_sha512(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """The image descriptor's SHA-512 value has no ``sha512:`` prefix."""

    provisioner, manifest, base = provisioner_fixture
    metadata = base.stat()
    image = PackVMPinnedImage(
        verified=PackVMVerifiedImage(
            path=base,
            digest=manifest.image_digest,
            size_bytes=metadata.st_size,
            device=metadata.st_dev,
            inode=metadata.st_ino,
            source_url=manifest.image_source,
        ),
        descriptor=-1,
    )
    with_sha512 = replace(
        manifest,
        image_sha512=hashlib.sha512(base.read_bytes()).hexdigest(),
    )

    root = provisioner._state_dir / "sha512-instance"
    provisioner._ensure_state_root()
    recovery = {
        "version": macos_vz_provisioner.VZ_STATE_VERSION,
        "backend_id": macos_vz_provisioner.PACKVM_BACKEND_ID,
        "instance": macos_vz_provisioner.VZ_INSTANCE,
        "instance_root": str(root),
        **provisioner.recovery_identity(),
    }
    macos_vz_provisioner._atomic_private_json(
        provisioner.recovery_path,
        provisioner._signed_recovery(recovery),
    )

    provisioner._create_instance(
        root,
        image,
        with_sha512,
        None,
    )


def test_doctor_reports_bounded_reason_before_provisioning(tmp_path: Path) -> None:
    """A fresh install reports not-provisioned without exposing its host path."""

    state_dir = (tmp_path / "private-user-state" / "packvm-vz").resolve()
    provisioner = MacOSVZProvisioner(
        state_dir=state_dir,
        platform_system="darwin",
        machine="arm64",
    )

    doctor = provisioner.doctor()

    assert doctor.ready is False
    assert doctor.reason == "PackVM VZ has not completed authenticated provisioning"
    assert str(tmp_path) not in str(doctor.reason)


def test_windows_packvm_reports_unsupported_before_vz_files_are_created(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A Windows Host must never enter the macOS VZ lock or advertise VZ readiness."""

    from core_runtime.pack_api_server import _exception_error_code, _public_error_result

    state_dir = tmp_path / "packvm-vz"
    provisioner = MacOSVZProvisioner(
        state_dir=state_dir,
        platform_system="Windows",
        machine="AMD64",
    )
    lifecycle = PackVMLifecycleV4(provisioner)

    doctor = lifecycle.doctor()
    assert doctor["ready"] is False
    assert doctor["platform"] == "windows-amd64"
    assert doctor["attestation_digest"] is None
    assert doctor["reason"] == macos_vz_provisioner.UNSUPPORTED_PACKVM_HOST_REASON

    def unexpected_private_file(*_args: object, **_kwargs: object) -> None:
        raise AssertionError("Windows must not open a VZ private file")

    monkeypatch.setattr(macos_vz_provisioner, "_open_private_file", unexpected_private_file)
    with pytest.raises(macos_vz_provisioner.PackVMUnsupportedPlatformError) as error:
        lifecycle.prepare(session_id="windows-session")
    assert _exception_error_code(error.value) == "UNSUPPORTED_PLATFORM"
    assert _public_error_result(_exception_error_code(error.value))["retryable"] is False
    assert not state_dir.exists()


def test_seed_and_template_tampering_are_rejected_separately(
    provisioner_fixture: tuple[MacOSVZProvisioner, MacOSVZAssetManifest, Path],
) -> None:
    """Generated CIDATA and immutable cloud-init are independently measured."""

    provisioner, manifest, base = provisioner_fixture
    artifact = _materialized_artifact("first")
    allocation = provisioner.allocate(
        domain_id="domain.first",
        reservation_id="reservation-1",
        lease_id="lease-1",
        channel_key=b"k" * 32,
        artifact_digest=artifact.artifact_digest,
        executable_digest=artifact.implementation_digest,
        materialization_digest=artifact.materialization_digest,
        artifact=artifact,
    )
    driver = MacOSVZSupervisorDriver(
        transport_factory=lambda _allocation: None,
        helper_path=manifest.helper_path,
        helper_identity=MacOSVZHelperIdentity(
            binary_digest=manifest.helper_digest,
            code_digest=manifest.helper_digest,
            bundle_id=manifest.helper_bundle_id,
            team_id=manifest.helper_team_id,
            signing_identity=manifest.helper_signing_identity,
        ),
        launch_assets=MacOSVZLaunchAssets(
            base_image_digest=_file_digest(base),
            base_image_path=str(base),
            agent_template_digest=manifest.agent_digest,
            config_template_digest=manifest.config_digest,
            base_image_read_only=True,
        ),
        agent_identity=MacOSVZAgentIdentity(agent_digest=manifest.agent_digest),
        domain_allocator=None,
    )
    driver._verify_launch_assets(allocation)
    config_seed = Path(allocation.config_seed_path)
    _private_file(config_seed, config_seed.read_bytes() + b"tampered")
    with pytest.raises(BackendUnavailableError, match="config seed digest mismatch"):
        driver._verify_launch_assets(allocation)

    provisioner.release(allocation)
    manifest.config_path.chmod(0o600)
    _private_file(manifest.config_path, b"#cloud-config\ntampered\n", 0o444)
    with pytest.raises(ValueError, match="asset changed"):
        second = _materialized_artifact("second")
        provisioner.allocate(
            domain_id="domain.second",
            reservation_id="reservation-2",
            lease_id="lease-2",
            channel_key=b"l" * 32,
            artifact_digest=second.artifact_digest,
            executable_digest=second.implementation_digest,
            materialization_digest=second.materialization_digest,
            artifact=second,
        )


def test_image_descriptor_rejects_redirecting_debian_origin(tmp_path: Path) -> None:
    """The downloader only accepts the fixed direct-200 source URL."""

    descriptor = _private_file(
        tmp_path / "image.json",
        (
            b'{"schema":"io.tobkiri.packvm-vz-image-descriptor.v1",'
            b'"boot_mode":"efi","architecture":"arm64","format":"raw",'
            b'"source":{"url":"https://cloud.debian.org/redirect.raw",'
            b'"size_bytes":3221225472,'
            b'"sha256":"sha256:9440bc19285b9e0ccb217fd5ac818a253a3c0bfd46c9ac83241959c78f90ad71",'
            b'"sha512":"f21843e29eade9747b1b7bb7d9622c30613eb3d875fbb6a7f9bd76acaadfdbfe0ef68137da4eb7520e440a6cd3bbb248db41aa322f58d11e71fea667eb569a2c"},'
            b'"license":{"spdx_id":"LicenseRef-Debian-Distribution",'
            b'"url":"https://www.debian.org/legal/licenses/"}}'
        ),
        0o444,
    )

    with pytest.raises(ValueError, match="image descriptor"):
        _parse_image_descriptor(descriptor)


def test_authenticated_bundle_binding_rehashes_both_resource_manifests(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Each manifest load rejects a post-launch resource-manifest replacement."""

    provisioner, provisioning_path, _resources, binding = _bound_bundle_fixture(tmp_path)
    sentinel = object()
    monkeypatch.setattr(provisioner, "_parse_provisioning_manifest", lambda *_args: sentinel)
    monkeypatch.setattr(provisioner, "_verify_helper_identity", lambda _manifest: (True, None))

    assert provisioner._require_manifest() is sentinel
    provisioning_path.chmod(0o600)
    _private_file(provisioning_path, b'{"replaced":true}', 0o444)

    with pytest.raises(ValueError, match="bundle binding changed"):
        provisioner._require_manifest()

    assert binding.provisioning_sha256 != _file_digest(provisioning_path)


def test_authenticated_bundle_binding_is_the_expected_helper_team_source(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A mutable helper manifest cannot select a different Developer ID team."""

    provisioner, provisioning_path, resources, binding = _bound_bundle_fixture(tmp_path)
    monkeypatch.setattr(
        macos_vz_provisioner,
        "_macho_code_digest",
        lambda _path: _digest(b"helper-code"),
    )

    parsed = provisioner._parse_bundle_helper_manifest(resources, provisioning_path)
    assert parsed["helper_team_id"] == binding.helper_team_id

    mismatched_binding = SimpleNamespace(
        root=binding.root,
        provisioning_sha256=binding.provisioning_sha256,
        helper_manifest_sha256=binding.helper_manifest_sha256,
        helper_team_id="KLMNOPQRST",
    )
    mismatched = MacOSVZProvisioner(
        state_dir=(tmp_path / "mismatched-state").resolve(),
        bundle_binding=mismatched_binding,
        platform_system="darwin",
        machine="arm64",
    )
    with pytest.raises(ValueError, match="Team ID binding changed"):
        mismatched._parse_bundle_helper_manifest(resources, provisioning_path)


def test_authenticated_bundle_accepts_exact_ad_hoc_helper_domain(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """OSS release helpers carry no Team ID or certificate authority."""

    provisioner, provisioning_path, resources, binding = _bound_bundle_fixture(
        tmp_path, signing_mode="ad-hoc"
    )
    monkeypatch.setattr(
        macos_vz_provisioner,
        "_macho_code_digest",
        lambda _path: _digest(b"helper-code"),
    )

    parsed = provisioner._parse_bundle_helper_manifest(resources, provisioning_path)
    assert parsed["helper_team_id"] == ""
    assert parsed["helper_signing_identity"] == ""
    assert binding.helper_team_id == ""


def _bound_bundle_fixture(
    tmp_path: Path,
    *,
    signing_mode: str = "developer-id",
) -> tuple[MacOSVZProvisioner, Path, Path, SimpleNamespace]:
    """Build only the two Launcher-attested resource manifests for a unit test."""

    root = tmp_path / "Tobkiri Launcher.app"
    resources = root / "Contents" / "Resources"
    helper_path = root / "Contents" / "MacOS" / "tobkiri-packvm-vz-helper"
    resources.mkdir(parents=True)
    helper_path.parent.mkdir()
    _private_file(helper_path, b"helper", 0o700)
    provisioning_path = _private_file(
        resources / "packvm-vz-provisioning.v1.json",
        json.dumps(
            {
                "schema": VZ_ASSET_MANIFEST_SCHEMA,
                "target": "aarch64-apple-darwin",
                "boot_mode": "efi",
                "inputs": [],
            }
        ).encode("utf-8"),
        0o444,
    )
    team_id = "ABCDEFGHIJ" if signing_mode == "developer-id" else ""
    signing = (
        {
            "signing_mode": "developer-id",
            "team_id": team_id,
            "authority": f"Developer ID Application: Tobkiri ({team_id})",
        }
        if signing_mode == "developer-id"
        else {"signing_mode": "ad-hoc", "team_id": None, "authority": None}
    )
    helper_manifest = {
        "schema": VZ_BUNDLE_MANIFEST_SCHEMA,
        "helper": {
            "path": "Contents/MacOS/tobkiri-packvm-vz-helper",
            "code_sha256": _digest(b"helper-code"),
            "identifier": "dev.tobkiri.launcher.packvm-vz-helper",
            "entitlements": ["com.apple.security.virtualization"],
            "signing": signing,
        },
        "provisioning": {
            "path": "Contents/Resources/packvm-vz-provisioning.v1.json",
            "sha256": _file_digest(provisioning_path),
        },
    }
    helper_manifest_path = _private_file(
        resources / "packvm-vz-helper.manifest.v1.json",
        json.dumps(helper_manifest, sort_keys=True).encode("utf-8"),
        0o444,
    )
    binding = SimpleNamespace(
        root=root,
        provisioning_sha256=_file_digest(provisioning_path),
        helper_manifest_sha256=_file_digest(helper_manifest_path),
        helper_team_id=team_id,
    )
    return (
        MacOSVZProvisioner(
            state_dir=(tmp_path / "state").resolve(),
            bundle_binding=binding,
            platform_system="darwin",
            machine="arm64",
        ),
        provisioning_path,
        resources,
        binding,
    )


def test_transport_requires_explicit_fd_key_binding_before_exchange() -> None:
    """A domain helper cannot accept an outer request before enrollment."""

    process = _helper_process_for_test(
        b'{"request_id":"req-test","ok":true}\n'
    )
    request = {
        "request_id": "req-test",
        "operation": "launch",
        "domain_id": "domain.test",
        "launch_binding_digest": _digest(b"launch"),
    }
    with pytest.raises(ValueError, match="transport binding"):
        process.exchange(request)

    process.enroll_launch_secret(
        domain_id="domain.test",
        host_nonce="a" * 64,
        launch_binding_digest=_digest(b"launch"),
        secret=b"k" * 32,
    )
    assert process.exchange(request) == {"request_id": "req-test", "ok": True}


def test_transport_accepts_one_mebibyte_protocol_lines_not_state_limit() -> None:
    """Helper protocol frames may carry bounded bridge payloads above 128 KiB."""

    valid = json.dumps(
        {"request_id": "req-1", "payload": "x" * (200 * 1024)}
    ).encode() + b"\n"
    process = _helper_process_for_test(valid)
    response = process._send_and_wait("req-1", {"request_id": "req-1"})
    assert len(response["payload"]) == 200 * 1024

    oversized = b"x" * (2 * 1024 * 1024 + 1)
    with pytest.raises(ValueError, match="response exceeds"):
        _helper_process_for_test(oversized)._send_and_wait(
            "req-1", {"request_id": "req-1"}
        )


@pytest.mark.parametrize(
    ("system", "machine", "expected_reason"),
    [
        ("Darwin", "arm64", "packaged macOS VZ bundle binding is unavailable"),
        (
            "Linux",
            "x86_64",
            "direct PackVM VZ production requires macOS on Apple Silicon",
        ),
    ],
)
def test_lifecycle_ignores_ambient_limactl_and_reports_direct_vz_failure(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    system: str,
    machine: str,
    expected_reason: str,
) -> None:
    """A PATH-visible Lima install never changes production lifecycle selection."""

    limactl = _private_file(tmp_path / "limactl", b"#!/bin/sh\nexit 99\n", 0o700)
    monkeypatch.setenv("PATH", str(tmp_path))
    monkeypatch.setattr(macos_vz_provisioner.host_platform, "system", lambda: system)
    monkeypatch.setattr(macos_vz_provisioner.host_platform, "machine", lambda: machine)
    monkeypatch.setattr(
        macos_vz_provisioner,
        "_default_state_dir",
        lambda: tmp_path / "direct-vz-state",
    )
    monkeypatch.setattr(
        macos_vz_provisioner,
        "_packaged_packvm_bundle_binding",
        lambda: None,
    )

    if system == "Linux":
        from ecosystem.defaultspack.backend.sandbox.isolation import linux_qemu_provisioner
        linux_provisioner = linux_qemu_provisioner.LinuxQemuProvisioner(
            state_dir=tmp_path / "linux-qemu-state")
        monkeypatch.setattr(linux_qemu_provisioner, "default_linux_packvm_provisioner",
                            lambda: linux_provisioner)
        monkeypatch.setattr(linux_qemu_provisioner, "kvm_capability",
                            lambda: (False, "Linux KVM unavailable in test"))

    lifecycle = PackVMLifecycleV4(macos_vz_provisioner.default_packvm_provisioner())

    assert shutil.which("limactl") == str(limactl)
    plan = lifecycle.prepare()
    assert plan["limactl"] is None
    readiness = lifecycle.readiness_snapshot()
    assert readiness["ready"] is False
    if system == "Darwin":
        assert isinstance(lifecycle._provisioner, MacOSVZProvisioner)
        assert plan["launcher_reason"] == expected_reason
        assert readiness["platform"] == "macos-arm64"
        assert readiness["reason"] == "PackVM VZ has not completed authenticated provisioning"
    else:
        assert isinstance(lifecycle._provisioner, linux_qemu_provisioner.LinuxQemuProvisioner)
        assert readiness["platform"] == "linux-amd64"
        assert plan["launcher_reason"] == readiness["reason"] == "Linux KVM unavailable in test"
    assert _authenticated_packvm_backend(lifecycle) is None


def test_explicit_lima_injection_stays_out_of_production_composition(
    tmp_path: Path,
) -> None:
    """Lima remains injectable for tests but cannot become a production backend."""

    invocation_marker = tmp_path / "limactl-invoked"
    limactl = _private_file(
        tmp_path / "limactl",
        f"#!/bin/sh\ntouch {invocation_marker}\nexit 0\n".encode(),
        0o700,
    )
    lima = PackVMLimaProvisioner(
        command_path=str(limactl),
        state_dir=tmp_path / "lima-state",
        machine="arm64",
    )
    lifecycle = PackVMLifecycleV4(provisioner=lima)

    assert lifecycle._provisioner is lima
    assert _authenticated_packvm_backend(lifecycle) is None
    assert not invocation_marker.exists()


@pytest.fixture
def isolated_default_vz_state(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> Path:
    """Keep default-factory recovery away from an existing user's VM journal."""
    monkeypatch.setattr(macos_vz_provisioner.host_platform, "system", lambda: "Darwin")
    monkeypatch.setattr(macos_vz_provisioner.host_platform, "machine", lambda: "arm64")
    state_dir = tmp_path / "default-vz-state"
    state_dir.mkdir(mode=0o700)
    monkeypatch.setattr(macos_vz_provisioner, "_default_state_dir", lambda: state_dir)
    return state_dir


def test_development_default_accepts_only_the_launcher_selected_app_bundle(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, isolated_default_vz_state: Path,
) -> None:
    bundle = tmp_path / "Tobkiri Launcher Dev.app"
    manifest = bundle / "Contents/Resources/packvm-vz-provisioning.v1.json"
    manifest.parent.mkdir(parents=True)
    manifest.write_text("{}\n", encoding="utf-8")
    monkeypatch.setenv("RUMI_ENVIRONMENT", "development")
    monkeypatch.setenv("TOBKIRI_DEVELOPMENT_PACKVM_BUNDLE_ROOT", str(bundle))
    user_data_root = tmp_path / "launcher-user-data"
    monkeypatch.setenv("RUMI_USER_DATA", str(user_data_root))

    lifecycle = PackVMLifecycleV4(
        provisioner=macos_vz_provisioner.default_packvm_provisioner()
    )

    assert lifecycle._provisioner._bundle_root == bundle.resolve()
    assert lifecycle._provisioner._asset_manifest_path == manifest.resolve()
    development_state = user_data_root / "packvm-vz"
    assert lifecycle._provisioner.state_path.parent == development_state
    assert not (isolated_default_vz_state / "packvm-operations.lock").exists()


def test_development_default_without_bundle_uses_launcher_user_data(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, isolated_default_vz_state: Path,
) -> None:
    user_data_root = tmp_path / "checkout-user-data"
    monkeypatch.setenv("RUMI_ENVIRONMENT", "development")
    monkeypatch.setenv("RUMI_USER_DATA", str(user_data_root))
    monkeypatch.delenv("TOBKIRI_DEVELOPMENT_PACKVM_BUNDLE_ROOT", raising=False)

    lifecycle = PackVMLifecycleV4(macos_vz_provisioner.default_packvm_provisioner())

    assert lifecycle._provisioner._bundle_root is None
    assert lifecycle._provisioner.state_path.parent == user_data_root / "packvm-vz"
    assert not (isolated_default_vz_state / "packvm-operations.lock").exists()


@pytest.mark.parametrize("user_data", [None, "relative-user-data"])
def test_development_default_requires_isolated_absolute_launcher_user_data(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, user_data: str | None,
) -> None:
    monkeypatch.setenv("RUMI_ENVIRONMENT", "development")
    monkeypatch.setenv(
        "TOBKIRI_DEVELOPMENT_PACKVM_BUNDLE_ROOT", str(tmp_path / "Developer.app")
    )
    if user_data is None:
        monkeypatch.delenv("RUMI_USER_DATA", raising=False)
    else:
        monkeypatch.setenv("RUMI_USER_DATA", user_data)

    with pytest.raises(ValueError, match="absolute Launcher user-data root"):
        macos_vz_provisioner.default_packvm_provisioner()


def test_development_default_rejects_symlinked_user_data_before_journal_access(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    monkeypatch.setattr(macos_vz_provisioner.host_platform, "system", lambda: "Darwin")
    installed_state = tmp_path / "installed-state"
    installed_state.mkdir()
    symlinked_user_data = tmp_path / "developer-user-data"
    try:
        symlinked_user_data.symlink_to(installed_state, target_is_directory=True)
    except OSError:
        pytest.skip("directory symlinks are unavailable on this host")
    monkeypatch.setenv("RUMI_ENVIRONMENT", "development")
    monkeypatch.setenv("RUMI_USER_DATA", str(symlinked_user_data))
    monkeypatch.delenv("TOBKIRI_DEVELOPMENT_PACKVM_BUNDLE_ROOT", raising=False)

    with pytest.raises(ValueError, match="contain no symlinks"):
        PackVMLifecycleV4(macos_vz_provisioner.default_packvm_provisioner())

    assert not (installed_state / "packvm-vz" / "packvm-operations.lock").exists()


def test_production_ignores_development_packvm_bundle_override(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, isolated_default_vz_state: Path,
) -> None:
    monkeypatch.setenv("RUMI_ENVIRONMENT", "production")
    monkeypatch.setenv(
        "TOBKIRI_DEVELOPMENT_PACKVM_BUNDLE_ROOT",
        str(tmp_path / "Untrusted.app"),
    )
    monkeypatch.setenv("RUMI_USER_DATA", str(tmp_path / "launcher-user-data"))

    lifecycle = PackVMLifecycleV4(
        provisioner=macos_vz_provisioner.default_packvm_provisioner()
    )

    assert lifecycle._provisioner._bundle_root is None
    assert lifecycle._provisioner.state_path.parent == isolated_default_vz_state
    assert not (isolated_default_vz_state / "packvm-operations.lock").exists()
    with pytest.raises(ValueError, match="operation_id is unknown"):
        lifecycle.progress("missing-operation")
    assert (isolated_default_vz_state / "packvm-operations.lock").is_file()


def _helper_process_for_test(response: bytes) -> _MacOSVZHelperProcess:
    """Construct a process-free transport shell for framing tests.

    The gated stdout only produces the scripted response once a request has
    been written, so the background reader cannot consume it before the
    exchange registers its pending waiter.
    """

    gate = threading.Event()

    class _GatedStdin(io.BytesIO):
        def write(self, data: bytes) -> int:
            gate.set()
            return super().write(data)

    class _GatedStdout:
        def readline(self, _limit: int) -> bytes:
            gate.wait()
            return response

    instance = object.__new__(_MacOSVZHelperProcess)
    instance._process = SimpleNamespace(
        stdin=_GatedStdin(),
        stdout=_GatedStdout(),
        poll=lambda: None,
    )
    instance._key = bytearray(b"k" * 32)
    instance._lock = threading.RLock()
    instance._send_lock = threading.Lock()
    instance._closed = False
    instance._domain_id = None
    instance._launch_binding_digest = None
    instance._pending = {}
    instance._reader_failure = None
    instance._reader = threading.Thread(
        target=instance._reader_loop, daemon=True
    )
    instance._reader.start()
    return instance


def test_helper_send_failure_expires_channel() -> None:
    """A send-side I/O failure kills the channel for dead-helper reclaim.

    A live helper that cannot accept a complete request line can never
    answer it; the transport must report ``alive()`` false so the
    supervisor reclaims the domain instead of retrying a dead pipe.
    """

    transport = _helper_process_for_test(b"{}")
    dead_fd = os.open(os.devnull, os.O_RDONLY)
    os.close(dead_fd)

    class _ClosedFd:
        def fileno(self) -> int:
            return dead_fd

    transport._process.stdin = _ClosedFd()
    transport._domain_id = "domain-1"
    transport._launch_binding_digest = "binding-1"
    assert transport.alive()

    with pytest.raises(ValueError):
        transport.exchange(
            {
                "domain_id": "domain-1",
                "launch_binding_digest": "binding-1",
                "host_nonce": "nonce-1",
                "operation": "terminate",
            }
        )

    assert not transport.alive()


def test_helper_oversized_request_does_not_expire_channel() -> None:
    """A caller-side envelope bound violation leaves a healthy channel up."""

    transport = _helper_process_for_test(b"{}")
    transport._domain_id = "domain-1"
    transport._launch_binding_digest = "binding-1"
    assert transport.alive()

    with pytest.raises(ValueError, match="exceeds its bound"):
        transport.exchange(
            {
                "domain_id": "domain-1",
                "launch_binding_digest": "binding-1",
                "host_nonce": "nonce-1",
                "operation": "invoke",
                "payload": "x" * (macos_vz_provisioner._MAX_HELPER_PROTOCOL_BYTES + 1),
            }
        )

    assert transport.alive()


def test_helper_unserializable_request_does_not_expire_channel() -> None:
    """A caller-side serialization failure leaves a healthy channel up.

    A payload the canonicalizer cannot encode is a per-request error; the
    helper is still alive and the domain must not be reclaimed for it.
    """

    transport = _helper_process_for_test(b"{}")
    transport._domain_id = "domain-1"
    transport._launch_binding_digest = "binding-1"
    envelope: dict[str, object] = {
        "domain_id": "domain-1",
        "launch_binding_digest": "binding-1",
        "host_nonce": "nonce-1",
        "operation": "invoke",
    }
    envelope["payload"] = envelope

    with pytest.raises(ValueError, match="not serializable"):
        transport.exchange(envelope)

    assert transport.alive()

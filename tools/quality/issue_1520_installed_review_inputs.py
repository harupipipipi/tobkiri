"""Prepare one isolated replay from the exact successful macOS CI installer."""

from __future__ import annotations

import hashlib
from importlib import import_module
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import sys
from typing import Any
from zipfile import ZipFile


RUN = 46651741629
HEAD = "1886ab6291fd178b37b437e513816c80cbce0a1f"
API = "repos/harupipipipi/tobkiri/actions/artifacts"
COMPONENT = "235543a063c469816055eb3dadd013e8e8666a3718c792a2d24a05aa3ebffde0"
REGISTRY = "ee5c7fe2b208d45d4bbe08c5409ffc20a8b6264b9bfb2245c5307fe7aa7c8044"
DMG = "5978c624bf5b12be904e00236a4165ab3bb593765e809962d6bec9392a5e4b16"
REPO = Path(__file__).resolve().parents[2]


def fingerprint(path: Path) -> str:
    """Return the exact byte identity of a physical replay input."""
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def artifact(
    artifact_id: int, size: int, digest: str, target: Path,
) -> None:
    """Authenticate GitHub's recorded run and the downloaded ZIP bytes."""
    meta: Any = json.loads(subprocess.check_output(["gh", "api", f"{API}/{artifact_id}"]))
    if (
        meta["expired"]
        or meta["workflow_run"]["id"] != RUN
        or meta["workflow_run"]["head_sha"] != HEAD
        or meta["size_in_bytes"] != size
        or meta["digest"] != f"sha256:{digest}"
    ):
        raise ValueError("recorded artifact does not belong to the verified installer run")
    with target.open("xb") as stream:
        subprocess.run(["gh", "api", f"{API}/{artifact_id}/zip"], stdout=stream, check=True)
    if target.stat().st_size != size or fingerprint(target) != digest:
        raise ValueError("downloaded installer input differs from its recorded artifact")


def install(root: Path, dmg: Path) -> Path:
    """Verify a read-only mount and retain the exact CI/E2E bundle."""
    scripts = REPO / "tobkiri_launcher/scripts"
    sys.path.insert(0, str(scripts))
    verifier = import_module("verify_packaged_python_dmg")
    cold = import_module("verify_macos_launcher_cold_boot")
    application = root / "Tobkiri Launcher CI E2E.app"
    mount = verifier.MountedDmg(dmg, temporary_parent=root)
    try:
        mount.attach()
        source = mount.application_bundle()
        cold._validate_app_bundle(source)
        verifier._verify_no_packvm_assets(source)
        mount.verify_native_setup_component(source, 25_936_627, COMPONENT)
        mount.verify_native_registry_packs(source, REGISTRY)
        mount.verify_mounted()
        subprocess.run(["/usr/bin/ditto", str(source), str(application)], check=True)
        mount.verify_mounted()
    finally:
        try:
            mount.cleanup()
        finally:
            mount.close()
    subprocess.run(
        ["/usr/bin/codesign", "--verify", "--deep", "--strict", str(application)],
        check=True,
    )
    diagnostics = root / "cold-boot-diagnostics"
    diagnostics.mkdir(mode=0o700)
    subprocess.run(
        [
            sys.executable, "-B", str(scripts / "verify_macos_launcher_cold_boot.py"),
            "--app-bundle", str(application), "--app-data-dir", str(root / "ci-e2e-app-data"),
            "--diagnostics-dir", str(diagnostics), "--expect-setup", "--expect-packvm-disabled",
        ],
        check=True,
    )
    return application


def main() -> None:
    """Stage the genuine source, exact native module index and fresh user data."""
    root = Path(sys.argv[1])
    if root.parent.resolve(strict=True) != root.parent:
        raise ValueError("replay requires a physical temporary directory")
    root.mkdir(mode=0o700)
    zip_path = root / "installer.zip"
    dmg = root / "installer.dmg"
    artifact(
        15504735441, 303_851_372,
        "a84f4bac32f0b51ebab15c256861aace1c37080a237fcb4a1f2d7c2bcb16cf07",
        zip_path,
    )
    with ZipFile(zip_path) as archive:
        members = archive.infolist()
        if (
            len(members) != 1
            or PurePosixPath(members[0].filename).suffix != ".dmg"
            or members[0].file_size != 406_137_007
        ):
            raise ValueError("installer archive has unexpected contents")
        with archive.open(members[0]) as source, dmg.open("xb") as target:
            shutil.copyfileobj(source, target)
    if fingerprint(dmg) != DMG:
        raise ValueError("DMG differs from installed verification receipt")
    zip_path.unlink()
    installed = install(root, dmg)
    package = root / "component.zip"
    artifact(
        15491755181, 11_603_632,
        "2c6e9f80a0e71305fa33e57c8625482734fbcc7db52ff3faece3a61f21de1443",
        package,
    )
    components = root / "producer"
    with ZipFile(package) as archive:
        members = archive.infolist()
        if (
            len({member.filename for member in members}) != len(members)
            or sum(member.file_size for member in members) > 128 * 2**20
            or any(PurePosixPath(member.filename).is_absolute()
                   or ".." in PurePosixPath(member.filename).parts
                   or "\\" in member.filename for member in members)
        ):
            raise ValueError("unexpected native producer archive")
        archive.extractall(components)
    component = components / "harness-native/harness-native-app-frame/work/component.wasm"
    if fingerprint(component) != COMPONENT:
        raise ValueError("producer component differs from the installed component")
    env = Path(os.environ["GITHUB_ENV"])
    subprocess.run(
        [
            sys.executable, "-B", str(REPO / "tools/python313-producer/harness_native_ci_inputs.py"),
            "--app-backend", "--artifact", str(component), "--output", str(root / "inputs"),
            "--github-env", str(env),
        ],
        check=True,
    )
    with env.open("a", encoding="utf-8") as stream:
        stream.write(f"TOBKIRI_TEST_SIGNED_INSTALLED_REVIEW_APP={installed}\n")
        stream.write(f"TOBKIRI_TEST_SIGNED_INSTALLED_REVIEW_USER_DATA={root}/ci-e2e-app-data/user_data\n")


if __name__ == "__main__":
    main()

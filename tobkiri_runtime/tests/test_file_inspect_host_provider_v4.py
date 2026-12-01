"""Exact Host Provider coverage for the file inspection Pack."""

import hashlib
import json
import os
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from core_runtime.authority.v4 import AuthorityDenied
from core_runtime.native_provider_prepare_ipc import NativeMediaFileStat
from ecosystem.rumi_file_inspect_pack.runtime import inspect
from tobkiri_protocol.canonical import canonical_digest
from tobkiri_host import saved_workspace_context


def _binding(operation_id: str) -> SimpleNamespace:
    principal = f"principal:{operation_id}"
    return SimpleNamespace(
        operation=SimpleNamespace(
            contract_id=inspect.CONTRACT_ID,
            contract_version=inspect.CONTRACT_VERSION,
            operation_id=operation_id,
        ),
        principal_ref=SimpleNamespace(value=principal),
        artifact=SimpleNamespace(digest="sha256:" + "a" * 64),
        function=SimpleNamespace(
            function_id=(
                inspect.MEDIA_FUNCTION_ID
                if operation_id.endswith(".for-media")
                else inspect.FUNCTION_ID
            ),
            implementation_digest="sha256:" + "b" * 64,
        ),
    )


def _context(tmp_path: Path, bindings: tuple[SimpleNamespace, ...]) -> SimpleNamespace:
    return SimpleNamespace(
        profile_id="defaults",
        plan_digest="sha256:" + "c" * 64,
        security_epoch=4,
        activation={"activation_id": "activation-1"},
        state_root=tmp_path,
        provider_bindings=bindings,
        domain_ids={
            (
                binding.operation.contract_id,
                binding.operation.operation_id,
                binding.principal_ref.value,
            ): f"domain:{binding.operation.operation_id}"
            for binding in bindings
        },
    )


def _workspace_binding(root: Path) -> dict[str, object]:
    stat = root.stat()
    binding: dict[str, object] = {
        "workspace_id": "workspace-1",
        "access": "read_only",
        "mount_revision": 7,
        "canonical_root": str(root.resolve()),
        "root_st_dev": int(stat.st_dev),
        "root_st_ino": int(stat.st_ino),
    }
    binding["root_identity"] = hashlib.sha256(
        json.dumps(
            binding,
            sort_keys=True,
            separators=(",", ":"),
        ).encode()
    ).hexdigest()
    return binding


class _WorkspaceClient:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.calls: list[tuple[str, str, dict[str, object]]] = []

    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: dict[str, object],
    ) -> dict[str, object]:
        self.calls.append((contract_id, operation_id, dict(payload)))
        assert contract_id == inspect.WORKSPACE
        assert operation_id == inspect.WORKSPACE_OPERATION
        mount = {
            "id": "workspace-1",
            "root_path": str(self.root),
            "mount_revision": 7,
        }
        if payload["operation"] == "list":
            return {
                "profile_id": payload["profile_id"],
                "selected_workspace_id": "workspace-1",
                "mounts": [mount],
            }
        return mount


class _Invocation:
    def __init__(
        self,
        context: SimpleNamespace,
        binding: SimpleNamespace,
        payload: dict[str, object],
        client: _WorkspaceClient,
    ) -> None:
        self.client = client
        self.current_checks = 0
        self.envelope = SimpleNamespace(
            contract_id=inspect.CONTRACT_ID,
            contract_version=inspect.CONTRACT_VERSION,
            operation_id=binding.operation.operation_id,
            target_principal=binding.principal_ref,
            target_domain=SimpleNamespace(
                value=context.domain_ids[
                    (
                        inspect.CONTRACT_ID,
                        binding.operation.operation_id,
                        binding.principal_ref.value,
                    )
                ]
            ),
            payload=payload,
            context=SimpleNamespace(
                profile_id=context.profile_id,
                activation_id=context.activation["activation_id"],
                activation_digest=canonical_digest(dict(context.activation)),
                plan_digest=context.plan_digest,
                security_epoch=context.security_epoch,
            ),
        )

    def assert_current(self) -> None:
        self.current_checks += 1

    def contract_client(self, **kwargs: object) -> _WorkspaceClient:
        assert kwargs == {
            "allowed_contract_ids": frozenset({inspect.WORKSPACE}),
            "consumer_pack_id": inspect.PACK_ID,
            "include_credentials": False,
        }
        return self.client


def test_factory_captures_selected_operation_subset(tmp_path: Path) -> None:
    binding = _binding("rumi_file_inspect_pack.file-inspect")
    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        _context(tmp_path, (binding,))
    )

    assert len(captured.contributions) == 1
    contribution = captured.contributions[0]
    assert contribution.operation_id == binding.operation.operation_id
    assert contribution.principal_id == binding.principal_ref.value
    captured.close()


def test_factory_dispatches_through_canonical_workspace_contract(
    tmp_path: Path,
) -> None:
    (tmp_path / "proof.txt").write_bytes(b"verified\n")
    binding = _binding("rumi_file_inspect_pack.file-inspect.for-media")
    context = _context(tmp_path, (binding,))
    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        context
    )
    client = _WorkspaceClient(tmp_path)
    payload: dict[str, object] = {
        "name": "read",
        "profile_id": "defaults",
        "workspace_id": "workspace-1",
        "path": "proof.txt",
        "require_selected": True,
        "_workspace_binding": _workspace_binding(tmp_path),
    }
    invocation = _Invocation(context, binding, payload, client)

    result = captured.contributions[0].invoke(
        binding.operation.operation_id,
        payload,
        invocation,
    )

    assert result["content"] == "verified\n"
    assert [call[2]["operation"] for call in client.calls] == [
        "list",
        "list",
        "list",
    ]
    assert invocation.current_checks >= 6


@pytest.mark.parametrize("changed_read", [2, 3])
@pytest.mark.parametrize("change", ["selection", "mount"])
def test_selected_mount_is_rechecked_before_and_after_file_io(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, changed_read: int, change: str,
) -> None:
    client = _WorkspaceClient(tmp_path)
    invoke = client.invoke
    opened: list[int] = []
    did_read = []

    def snapshot(*args: Any) -> dict[str, object]:
        result = invoke(*args)
        if len(client.calls) == changed_read:
            if change == "selection":
                result["selected_workspace_id"] = "different"
            else:
                mounts = result["mounts"]
                assert isinstance(mounts, list)
                mounts[0]["mount_revision"] = 8
        return result

    open_root = inspect._open_workspace_root

    def remember_root(root: Path) -> int:
        descriptor = open_root(root)
        opened.append(descriptor)
        return descriptor

    def read(*_args: Any, **_kwargs: Any) -> dict[str, str]:
        did_read.append(True)
        return {"content": "temporary test data"}

    monkeypatch.setattr(client, "invoke", snapshot)
    monkeypatch.setattr(inspect, "_open_workspace_root", remember_root)
    service = inspect.FileInspectService(client)
    monkeypatch.setattr(service, "_read", read)
    payload = {**_service_payload(tmp_path, path="proof.txt"), "require_selected": True}
    with pytest.raises(PermissionError, match="workspace .*changed"):
        service.invoke("read", payload)
    assert bool(did_read) is (changed_read == 3)
    assert len(opened) == 1
    with pytest.raises(OSError):
        os.fstat(opened[0])


@pytest.mark.parametrize("name", ["read", "stat"])
def test_native_file_effect_uses_one_workspace_list_without_python_descriptor(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, name: str,
) -> None:
    client = _WorkspaceClient(tmp_path)
    payload = {**_service_payload(tmp_path, path="proof.txt"), "require_selected": True}
    effects = []

    def unexpected_open(*_args: object) -> None:
        pytest.fail("the selected native File operation opened a Python descriptor")

    def read(relative: str, maximum: int) -> tuple[bytes, int]:
        assert maximum == 4 * 1024 * 1024
        effects.append(relative)
        return b"one\r\ntwo\n", 15

    def stat(relative: str) -> NativeMediaFileStat:
        effects.append(relative)
        return NativeMediaFileStat(1, 15, -9007199254740993)

    monkeypatch.setattr(inspect, "_open_workspace_root", unexpected_open)
    monkeypatch.setattr(inspect, "_open_relative_fd", unexpected_open)
    service = inspect.FileInspectService(
        client, raw_reader=read if name == "read" else None,
        native_stat=stat if name == "stat" else None,
    )
    result = service.invoke(name, payload)
    assert result["path"] == "proof.txt" and result["size"] == 15
    if name == "read":
        assert result["content"] == "one\r\ntwo\n"
        assert result["total_lines"] == 2
    else:
        assert result["is_file"] is True and result["is_dir"] is False
        assert result["modified_ns"] == -9007199254740993
    assert effects == ["proof.txt"]
    assert [call[2]["operation"] for call in client.calls] == ["list"]


@pytest.mark.parametrize("mismatch", ["selection", "duplicate", "revision", "root"])
def test_native_file_refuses_mismatched_mount_from_workspace_list(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mismatch: str,
) -> None:
    workspace = tmp_path / "selected"
    workspace.mkdir()
    client = _WorkspaceClient(workspace)
    invoke = client.invoke

    def snapshot(*args: Any) -> dict[str, object]:
        result = invoke(*args)
        mounts = result["mounts"]
        assert isinstance(mounts, list)
        if mismatch == "selection":
            result["selected_workspace_id"] = "other"
        elif mismatch == "duplicate":
            mounts.append(dict(mounts[0]))
        elif mismatch == "revision":
            mounts[0]["mount_revision"] = 8
        else:
            mounts[0]["root_path"] = str(tmp_path)
        return result

    def unexpected_stat(_relative: str) -> NativeMediaFileStat:
        pytest.fail("the File effect received a mismatched Workspace list")

    monkeypatch.setattr(client, "invoke", snapshot)
    service = inspect.FileInspectService(client, native_stat=unexpected_stat)
    with pytest.raises(PermissionError):
        service.invoke("stat", {
            **_service_payload(workspace, path="proof.txt"), "require_selected": True,
        })
    assert len(client.calls) == 1


@pytest.mark.parametrize("outcome", ["success", "foreign", "failure"])
def test_standard_file_owner_uses_exact_native_list_scope(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, outcome: str,
) -> None:
    from tobkiri_host.native_file_list import bind_native_saved_file, capture_native_file_list

    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    factory = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id]
    contribution, = factory.capture(context).contributions
    client = _WorkspaceClient(tmp_path)
    payload = {
        "name": "list", "profile_id": "defaults", "workspace_id": "workspace-1",
        "require_selected": True, "_workspace_binding": _workspace_binding(tmp_path),
        "directory": " src//./module ", "recursive": True,
    }
    invocation = _Invocation(context, binding, payload, client)

    def forbid_descriptor(*_args: object) -> None:
        pytest.fail("an admitted native list opened a Python File descriptor")

    def list_files(directory: str, recursive: bool) -> dict[str, Any]:
        assert directory == "src/module" and recursive is True
        assert [call[2]["operation"] for call in client.calls] == ["list"]
        if outcome == "failure":
            raise PermissionError("native list cancelled")
        return {
            "workspace_id": "other" if outcome == "foreign" else "workspace-1",
            "items": [{
                "path": "src/module/snow.txt", "name": "snow.txt",
                "is_file": True, "is_dir": False, "size": 15,
            }],
        }

    monkeypatch.setattr(inspect, "_open_workspace_root", forbid_descriptor)
    args = (binding.operation.operation_id, payload, invocation)
    with bind_native_saved_file(invocation.envelope, list_files=list_files):
        assert capture_native_file_list(object()) is None
        captured_list = capture_native_file_list(invocation.envelope)
        assert captured_list is not None
        if outcome == "success":
            result = contribution.invoke(*args)
            assert [item["path"] for item in result["items"]] == ["src/module/snow.txt"]
        else:
            with pytest.raises(PermissionError, match="another Workspace|native list cancelled"):
                contribution.invoke(*args)
    with pytest.raises(AuthorityDenied, match="no longer usable"):
        captured_list(".", False)
    assert len(client.calls) == 1


def test_standard_file_owner_reads_once_with_original_line_projection(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from tobkiri_host.native_file_list import (
        bind_native_saved_file,
        capture_native_file_list,
        capture_native_file_read,
    )

    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    factory = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id]
    contribution, = factory.capture(context).contributions
    client = _WorkspaceClient(tmp_path)
    payload = {
        "name": "read", "profile_id": "defaults", "workspace_id": "workspace-1",
        "require_selected": True, "_workspace_binding": _workspace_binding(tmp_path),
        "path": " src//./雪.txt ", "start_line": 2, "end_line": 3,
    }
    invocation = _Invocation(context, binding, payload, client)
    data = "first\r\n雪\nlast".encode()

    def forbid_descriptor(*_args: object) -> None:
        pytest.fail("an admitted native read opened a Python File descriptor")

    def read_file(relative: str, limit: int) -> tuple[bytes, int]:
        assert relative == "src/雪.txt" and limit == 4 * 1024 * 1024
        assert [call[2]["operation"] for call in client.calls] == ["list"]
        return data, len(data) + 4

    monkeypatch.setattr(inspect, "_open_workspace_root", forbid_descriptor)
    with bind_native_saved_file(invocation.envelope, read_file=read_file):
        assert capture_native_file_list(invocation.envelope) is None
        assert capture_native_file_read(object()) is None
        captured = capture_native_file_read(invocation.envelope)
        assert captured is not None
        result = contribution.invoke(binding.operation.operation_id, payload, invocation)
        assert result == {
            "workspace_id": "workspace-1", "path": "src/雪.txt",
            "content": "雪\nlast", "size": len(data) + 4, "encoding": "utf-8",
            "start_line": 2, "end_line": 3, "total_lines": 3, "read_only": True,
        }
        with pytest.raises(AuthorityDenied, match="no longer usable"):
            captured("src/雪.txt", 4 * 1024 * 1024)
    assert len(client.calls) == 1


def test_standard_file_owner_searches_once_using_original_arguments(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from tobkiri_host.native_file_list import (
        bind_native_saved_file,
        capture_native_file_search,
    )

    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    factory = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id]
    contribution, = factory.capture(context).contributions
    client = _WorkspaceClient(tmp_path)
    payload = {
        "name": "search", "profile_id": "defaults", "workspace_id": "workspace-1",
        "require_selected": True, "_workspace_binding": _workspace_binding(tmp_path),
        "directory": " src//./雪 ", "pattern": "  [!a]é?.txt  ",
    }
    invocation = _Invocation(context, binding, payload, client)
    expected = {
        "workspace_id": "workspace-1", "pattern": "[!a]é?.txt",
        "matches": ["src/雪/bé1.txt"],
    }

    def forbid_descriptor(*_args: object) -> None:
        pytest.fail("an admitted native search opened a Python File descriptor")

    def search_files(directory: str, pattern: str) -> dict[str, Any]:
        assert directory == "src/雪" and pattern == expected["pattern"]
        assert [call[2]["operation"] for call in client.calls] == ["list"]
        return expected

    monkeypatch.setattr(inspect, "_open_workspace_root", forbid_descriptor)
    with bind_native_saved_file(invocation.envelope, search_files=search_files):
        assert capture_native_file_search(object()) is None
        captured = capture_native_file_search(invocation.envelope)
        assert captured is not None
        result = contribution.invoke(binding.operation.operation_id, payload, invocation)
        assert result == expected
        with pytest.raises(AuthorityDenied, match="no longer usable"):
            captured("src/雪", "[!a]é?.txt")
    assert len(client.calls) == 1


def test_factory_rejects_changed_capture_or_invocation_before_workspace_access(
    tmp_path: Path,
) -> None:
    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    bad_binding = _binding("rumi_file_inspect_pack.file-inspect")
    bad_binding.function.function_id = "attacker.file-inspect"
    with pytest.raises(PermissionError, match="incomplete"):
        inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
            _context(tmp_path, (bad_binding,))
        )

    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        context
    )
    client = _WorkspaceClient(tmp_path)
    payload: dict[str, object] = {
        "name": "list",
        "profile_id": "another-profile",
        "workspace_id": "workspace-1",
        "_workspace_binding": _workspace_binding(tmp_path),
    }
    invocation = _Invocation(context, binding, payload, client)
    with pytest.raises(PermissionError, match="profile changed"):
        captured.contributions[0].invoke(
            binding.operation.operation_id,
            payload,
            invocation,
        )
    assert client.calls == []


def _service_payload(root: Path, **values: object) -> dict[str, object]:
    return {
        "profile_id": "defaults",
        "workspace_id": "workspace-1",
        "require_selected": True,
        "_workspace_binding": _workspace_binding(root),
        **values,
    }


def _open_test_directory(path: Path) -> int:
    """Open a test directory with the provider's native no-follow primitive."""
    if os.name == "nt":
        return inspect._create_file_windows_no_follow(path)
    return os.open(path, os.O_RDONLY)


@pytest.mark.parametrize("name", ["stat", "list", "search"])
def test_path_operations_stay_bound_to_opened_root_during_swap_back_race(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    name: str,
) -> None:
    root = tmp_path / "workspace"
    parked = tmp_path / "parked"
    replacement = tmp_path / "replacement"
    root.mkdir()
    replacement.mkdir()
    (root / "proof.txt").write_text("authorized", encoding="utf-8")
    (replacement / "intruder.txt").write_text("unauthorized", encoding="utf-8")
    original_open = inspect._open_relative_fd
    race_attempted = False

    def swap_around_open(
        opened_root: Path,
        root_fd: int,
        relative: Path,
    ) -> int:
        nonlocal race_attempted
        if not race_attempted:
            race_attempted = True
            if os.name == "nt":
                with pytest.raises(PermissionError):
                    root.rename(parked)
                return original_open(opened_root, root_fd, relative)
            root.rename(parked)
            replacement.rename(root)
            try:
                return original_open(opened_root, root_fd, relative)
            finally:
                root.rename(replacement)
                parked.rename(root)
        return original_open(opened_root, root_fd, relative)

    monkeypatch.setattr(inspect, "_open_relative_fd", swap_around_open)
    payload_values: dict[str, object]
    if name == "stat":
        payload_values = {"path": "proof.txt"}
    elif name == "search":
        payload_values = {"directory": ".", "pattern": "*.txt"}
    else:
        payload_values = {"directory": ".", "recursive": True}

    result = inspect.FileInspectService(_WorkspaceClient(root)).invoke(
        name,
        _service_payload(root, **payload_values),
    )

    assert race_attempted
    if name == "stat":
        assert result["size"] == len("authorized")
    elif name == "search":
        assert result["matches"] == ["proof.txt"]
    else:
        assert [item["path"] for item in result["items"]] == ["proof.txt"]


def test_read_rejects_component_replaced_with_symlink_before_open(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    root = tmp_path / "workspace"
    root.mkdir()
    target = root / "proof.txt"
    target.write_text("authorized", encoding="utf-8")
    outside = tmp_path / "outside.txt"
    outside.write_text("unauthorized", encoding="utf-8")
    original_open = inspect._open_relative_fd
    swapped = False

    def swap_before_open(
        opened_root: Path,
        root_fd: int,
        relative: Path,
    ) -> int:
        nonlocal swapped
        if relative == Path("proof.txt") and not swapped:
            swapped = True
            target.unlink()
            target.symlink_to(outside)
        return original_open(opened_root, root_fd, relative)

    monkeypatch.setattr(inspect, "_open_relative_fd", swap_before_open)

    with pytest.raises(OSError):
        inspect.FileInspectService(_WorkspaceClient(root)).invoke(
            "read",
            _service_payload(root, path="proof.txt"),
        )
    assert swapped


def test_file_inspect_fails_closed_without_descriptor_relative_primitives(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(inspect, "_is_windows_host", lambda: False)
    monkeypatch.setattr(inspect.os, "supports_dir_fd", set())

    with pytest.raises(PermissionError, match="descriptor-relative"):
        inspect._require_descriptor_support()


def _mock_windows_relative_open(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    final_path: str,
    reparse: bool = False,
) -> tuple[int, list[tuple[str, bool | None]]]:
    root_fd = _open_test_directory(tmp_path)
    opened: list[tuple[str, bool | None]] = []
    root_final = r"\\?\Volume{test}\workspace"

    def nt_open(
        _parent_fd: int,
        name: str,
        *,
        directory: bool | None,
    ) -> int:
        opened.append((name, directory))
        target = tmp_path / name
        return (
            _open_test_directory(target)
            if target.is_dir()
            else os.open(target, os.O_RDONLY)
        )

    def handle_path(descriptor: int) -> str:
        metadata = os.fstat(descriptor)
        target = (tmp_path / "proof.txt").stat()
        return final_path if metadata.st_ino == target.st_ino else root_final

    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(inspect, "_nt_open_relative", nt_open)
    monkeypatch.setattr(inspect, "_windows_final_path", handle_path)
    monkeypatch.setattr(
        inspect,
        "_windows_handle_is_reparse",
        lambda descriptor: reparse
        and os.fstat(descriptor).st_ino == (tmp_path / "proof.txt").stat().st_ino,
    )
    return root_fd, opened


def test_windows_relative_open_uses_pinned_parent_and_normalized_final_path(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    (tmp_path / "proof.txt").write_text("verified", encoding="utf-8")
    expected = r"\\?\volume{test}\workspace\proof.txt"
    root_fd, opened = _mock_windows_relative_open(
        tmp_path,
        monkeypatch,
        final_path=expected,
    )
    try:
        descriptor = inspect._open_relative_fd(
            tmp_path,
            root_fd,
            Path("proof.txt"),
        )
        try:
            assert os.read(descriptor, 8) == b"verified"
        finally:
            os.close(descriptor)
    finally:
        os.close(root_fd)
    assert opened == [("proof.txt", None)]


@pytest.mark.parametrize(
    ("final_path", "reparse"),
    [
        (r"\\?\volume{other}\outside\proof.txt", False),
        (r"\\?\volume{test}\workspace\proof.txt", True),
    ],
)
def test_windows_relative_open_rejects_outside_or_reparse_handle(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    final_path: str,
    reparse: bool,
) -> None:
    (tmp_path / "proof.txt").write_text("untrusted", encoding="utf-8")
    root_fd, _ = _mock_windows_relative_open(
        tmp_path,
        monkeypatch,
        final_path=final_path,
        reparse=reparse,
    )
    try:
        with pytest.raises(PermissionError, match="reparse point or changed"):
            inspect._open_relative_fd(tmp_path, root_fd, Path("proof.txt"))
    finally:
        os.close(root_fd)


@pytest.mark.parametrize(
    "value",
    [
        "file.txt:secret",
        r"parent\child.txt",
        "CON",
        "aux.txt",
        "trailing.",
        "trailing ",
        " leading.txt",
    ],
)
def test_windows_paths_reject_ads_separators_and_device_names(
    monkeypatch: pytest.MonkeyPatch,
    value: str,
) -> None:
    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    with pytest.raises(PermissionError, match="unsafe Windows"):
        inspect._safe_relative(value)


def test_windows_directory_listing_uses_verified_handle_enumerator(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(
        inspect,
        "_windows_directory_names",
        lambda descriptor: [f"entry-{descriptor}"],
    )

    assert inspect._directory_names(42) == ["entry-42"]


def test_windows_root_open_rejects_identity_mismatch_and_closes_handle(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    root = tmp_path / "workspace"
    replacement = tmp_path / "replacement"
    root.mkdir()
    replacement.mkdir()
    opened: list[int] = []
    native_open_directory = inspect._create_file_windows_no_follow

    def open_replacement(_path: Path) -> int:
        descriptor = (
            native_open_directory(replacement)
            if os.name == "nt"
            else os.open(replacement, os.O_RDONLY)
        )
        opened.append(descriptor)
        return descriptor

    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(
        inspect,
        "_create_file_windows_no_follow",
        open_replacement,
    )
    monkeypatch.setattr(
        inspect,
        "_windows_handle_is_reparse",
        lambda _descriptor: False,
    )

    with pytest.raises(PermissionError, match="changed while opening"):
        inspect._open_windows_root(root)
    with pytest.raises(OSError):
        os.fstat(opened[0])


def test_windows_intermediate_reparse_is_rejected_before_final_open(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    folder = tmp_path / "folder"
    folder.mkdir()
    (folder / "proof.txt").write_text("untrusted", encoding="utf-8")
    root_fd = _open_test_directory(tmp_path)
    opened: list[str] = []
    root_final = r"\\?\volume{test}\workspace"

    def nt_open(
        _parent_fd: int,
        name: str,
        *,
        directory: bool | None,
    ) -> int:
        opened.append(name)
        target = folder if name == "folder" else folder / name
        return (
            _open_test_directory(target)
            if target.is_dir()
            else os.open(target, os.O_RDONLY)
        )

    def handle_path(descriptor: int) -> str:
        metadata = os.fstat(descriptor)
        if metadata.st_ino == folder.stat().st_ino:
            return root_final + r"\folder"
        return root_final

    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(inspect, "_nt_open_relative", nt_open)
    monkeypatch.setattr(inspect, "_windows_final_path", handle_path)
    monkeypatch.setattr(
        inspect,
        "_windows_handle_is_reparse",
        lambda descriptor: os.fstat(descriptor).st_ino == folder.stat().st_ino,
    )
    try:
        with pytest.raises(PermissionError, match="reparse point"):
            inspect._open_relative_fd(
                tmp_path,
                root_fd,
                Path("folder/proof.txt"),
            )
    finally:
        os.close(root_fd)
    assert opened == ["folder"]


def test_windows_missing_native_relative_open_fails_closed_and_closes_parent(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    root_fd = _open_test_directory(tmp_path)
    duplicated: list[int] = []
    original_dup = os.dup

    def tracked_dup(descriptor: int) -> int:
        duplicate = original_dup(descriptor)
        duplicated.append(duplicate)
        return duplicate

    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(inspect.os, "dup", tracked_dup)
    monkeypatch.setattr(
        inspect,
        "_windows_final_path",
        lambda _descriptor: r"\\?\volume{test}\workspace",
    )
    monkeypatch.setattr(
        inspect,
        "_nt_open_relative",
        lambda *_args, **_kwargs: (_ for _ in ()).throw(
            OSError("NtCreateFile unavailable")
        ),
    )
    try:
        with pytest.raises(OSError, match="NtCreateFile unavailable"):
            inspect._open_relative_fd(
                tmp_path,
                root_fd,
                Path("proof.txt"),
            )
    finally:
        os.close(root_fd)
    with pytest.raises(OSError):
        os.fstat(duplicated[0])


def test_windows_tracked_only_reauthorizes_every_git_candidate(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proof = tmp_path / "proof.txt"
    proof.write_text("verified", encoding="utf-8")
    root_fd = _open_test_directory(tmp_path)
    checked: list[Path] = []

    def verified_open(_root: Path, _root_fd: int, relative: Path) -> int:
        checked.append(relative)
        if relative != Path("proof.txt"):
            raise FileNotFoundError(relative)
        return os.open(proof, os.O_RDONLY)

    monkeypatch.setattr(inspect, "_is_windows_host", lambda: True)
    monkeypatch.setattr(
        inspect.subprocess,
        "run",
        lambda *_args, **_kwargs: SimpleNamespace(
            stdout=b"proof.txt\0replacement-only.txt\0"
        ),
    )
    monkeypatch.setattr(inspect, "_open_relative_fd", verified_open)
    try:
        result = inspect._git_tracked_paths(
            tmp_path,
            root_fd,
            Path("."),
            recursive=True,
        )
    finally:
        os.close(root_fd)

    assert result == [Path("proof.txt")]
    assert checked == [Path("proof.txt"), Path("replacement-only.txt")]


@pytest.mark.parametrize(
    "function_id", [inspect.FUNCTION_ID, inspect.MEDIA_FUNCTION_ID]
)
def test_each_factory_rejects_other_public_operation(tmp_path, function_id):
    """Each canonical Function accepts its own operation and denies the other."""
    factory = inspect.HOST_PROVIDER_FACTORY[function_id]
    own = _binding(factory.operation_id)
    factory.capture(_context(tmp_path, (own,))).close()
    other_operation = next(
        operation
        for operation in inspect.OPERATIONS
        if operation != factory.operation_id
    )
    other = _binding(other_operation)
    other.function.function_id = function_id
    with pytest.raises(PermissionError, match="incomplete"):
        factory.capture(_context(tmp_path, (other,)))


def test_effect_guard_failure_before_file_read_prevents_io(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A failed saved-owner check must stop before the file read begins."""
    root = tmp_path / "workspace"
    root.mkdir()
    (root / "proof.txt").write_text("verified", encoding="utf-8")
    reads: list[str] = []
    effect_checks = 0

    def reject_effect() -> None:
        nonlocal effect_checks
        effect_checks += 1
        raise PermissionError("saved owner changed")

    service = inspect.FileInspectService(
        _WorkspaceClient(root),
        effect_guard=reject_effect,
    )

    def record_read(*_args: object, **_kwargs: object) -> dict[str, str]:
        reads.append("read")
        return {"content": "verified"}

    monkeypatch.setattr(service, "_read", record_read)

    with pytest.raises(PermissionError, match="saved owner changed"):
        service.invoke("read", _service_payload(root, path="proof.txt"))

    assert effect_checks == 1
    assert reads == []


def test_effect_guard_failure_after_file_read_withholds_result(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A failed post-read owner check must prevent returning read contents."""
    root = tmp_path / "workspace"
    root.mkdir()
    (root / "proof.txt").write_text("verified", encoding="utf-8")
    reads: list[str] = []
    effect_checks = 0

    def reject_after_read() -> None:
        nonlocal effect_checks
        effect_checks += 1
        if effect_checks == 2:
            raise PermissionError("saved owner changed after read")

    service = inspect.FileInspectService(
        _WorkspaceClient(root),
        effect_guard=reject_after_read,
    )

    def record_read(*_args: object, **_kwargs: object) -> dict[str, str]:
        reads.append("read")
        return {"content": "verified"}

    monkeypatch.setattr(service, "_read", record_read)

    with pytest.raises(PermissionError, match="after read"):
        service.invoke("read", _service_payload(root, path="proof.txt"))

    assert effect_checks == 2
    assert reads == ["read"]


def test_effect_guard_brackets_io_while_ambient_guard_stays_active(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Full owner checks bracket I/O; cheaper ancestry guards still run."""
    root = tmp_path / "workspace"
    root.mkdir()
    (root / "proof.txt").write_text("verified", encoding="utf-8")
    ordinary_checks = 0
    events: list[str] = []

    def ordinary_guard() -> None:
        nonlocal ordinary_checks
        ordinary_checks += 1

    def effect_guard() -> None:
        events.append("effect")

    service = inspect.FileInspectService(
        _WorkspaceClient(root),
        guard=ordinary_guard,
        effect_guard=effect_guard,
    )

    def observe_read(
        _payload: dict[str, object],
        *,
        workspace: tuple[Path, int],
    ) -> dict[str, str]:
        pinned_root, root_fd = workspace
        assert pinned_root == root.resolve()
        assert os.fstat(root_fd).st_ino == root.stat().st_ino
        events.append("io")
        return {"content": "verified"}

    monkeypatch.setattr(service, "_read", observe_read)
    result = service.invoke("read", _service_payload(root, path="proof.txt"))

    assert result["content"] == "verified"
    assert events == ["effect", "io", "effect"]
    assert ordinary_checks > 2


def test_factory_uses_saved_binding_only_for_effect_boundary(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The Host provider wires saved owner checks around the actual operation."""
    root = tmp_path / "workspace"
    root.mkdir()
    (root / "proof.txt").write_text("verified", encoding="utf-8")
    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        context
    )
    client = _WorkspaceClient(root)
    payload = _service_payload(root, name="read", path="proof.txt")
    invocation = _Invocation(context, binding, payload, client)
    events: list[str] = []

    class _SavedOwnerBinding:
        resolution = SimpleNamespace(
            profile_id="defaults",
            workspace_id="workspace-1",
        )

        def assert_current(self) -> None:
            events.append("owner")

    owner_binding = _SavedOwnerBinding()
    monkeypatch.setattr(
        saved_workspace_context,
        "saved_workspace_binding",
        lambda candidate: owner_binding if candidate is invocation else None,
    )

    def observe_read(
        _service: object,
        _payload: dict[str, object],
        *,
        workspace: tuple[Path, int],
    ) -> dict[str, str]:
        pinned_root, root_fd = workspace
        assert pinned_root == root.resolve()
        assert os.fstat(root_fd).st_ino == root.stat().st_ino
        events.append("io")
        return {"content": "verified"}

    monkeypatch.setattr(inspect.FileInspectService, "_read", observe_read)
    result = captured.contributions[0].invoke(
        binding.operation.operation_id,
        payload,
        invocation,
    )

    assert result["content"] == "verified"
    assert events == ["owner", "io", "owner"]
    assert invocation.current_checks >= 6
    captured.close()


@pytest.mark.parametrize(
    ("binding_profile", "binding_workspace"),
    [
        ("another-profile", "workspace-1"),
        ("defaults", "another-workspace"),
    ],
)
def test_factory_rejects_payload_outside_saved_binding_before_workspace_access(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    binding_profile: str,
    binding_workspace: str,
) -> None:
    """Saved file inspection cannot redirect profile or workspace identity."""
    root = tmp_path / "workspace"
    root.mkdir()
    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        context
    )
    client = _WorkspaceClient(root)
    payload = _service_payload(root, name="list")
    invocation = _Invocation(context, binding, payload, client)
    owner_binding = SimpleNamespace(
        resolution=SimpleNamespace(
            profile_id=binding_profile,
            workspace_id=binding_workspace,
        ),
        assert_current=lambda: None,
    )
    monkeypatch.setattr(
        saved_workspace_context,
        "saved_workspace_binding",
        lambda _candidate: owner_binding,
    )

    with pytest.raises(PermissionError, match="saved file inspection workspace"):
        captured.contributions[0].invoke(
            binding.operation.operation_id,
            payload,
            invocation,
        )

    assert client.calls == []
    captured.close()


@pytest.mark.parametrize("failure", ["malformed", "ambiguous"])
def test_factory_propagates_saved_binding_resolution_errors_before_workspace_access(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    failure: str,
) -> None:
    """Invalid or ambiguous saved ancestry never falls back to generic reads."""
    binding = _binding("rumi_file_inspect_pack.file-inspect")
    context = _context(tmp_path, (binding,))
    captured = inspect.HOST_PROVIDER_FACTORY[binding.function.function_id].capture(
        context
    )
    client = _WorkspaceClient(tmp_path)
    payload = _service_payload(tmp_path, name="list")
    invocation = _Invocation(context, binding, payload, client)

    def reject_saved_ancestry(_candidate: object) -> None:
        raise PermissionError(f"saved binding {failure}")

    monkeypatch.setattr(
        saved_workspace_context,
        "saved_workspace_binding",
        reject_saved_ancestry,
    )

    with pytest.raises(PermissionError, match=f"saved binding {failure}"):
        captured.contributions[0].invoke(
            binding.operation.operation_id,
            payload,
            invocation,
        )

    assert client.calls == []
    captured.close()

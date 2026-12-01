"""Real loopback coverage for the selected Media Inspect Pack contribution."""

from __future__ import annotations

import hashlib
import http.client
import json
import os
import sys
import time
import uuid
from collections.abc import Callable
from contextvars import copy_context
from dataclasses import replace
from pathlib import Path
from typing import Any, Mapping
from urllib.parse import quote

import pytest

from core_runtime.authority.v4 import AuthorityDenied, AuthorityStore
from core_runtime.bootstrap.production_v4 import (
    _pack_root_identities,
    capture_production_dispatch,
)
from core_runtime.bootstrap.profile_capture import (
    capture_default_profile,
    prepare_default_profile_confirmation,
)
from ecosystem.defaultspack.defaultspack.frontend_contract_loader import (
    load_frontend_contract_bindings,
)
from ecosystem.defaultspack.defaultspack.http_contract_composition import (
    defaultspack_capability_snapshot,
)
from ecosystem.defaultspack.defaultspack.http_surface_presentation import (
    DefaultspackHTTPPresentation,
)
from ecosystem.defaultspack.defaultspack.runtime_composition import (
    defaultspack_activation_snapshot_loader,
)
from core_runtime.pack_api_server import PackAPIServer
from core_runtime.pack_control_v4 import (
    PACK_CONTROL_CONTRACT,
    capture_pack_catalog_reader,
    capture_pack_control_session,
)
from core_runtime.panel_auth import PanelAuthManager
from ecosystem.defaultspack.domain.runtime_v4 import (
    BundledCatalog,
    ProfileResolutionDenied,
    dynamic_profile_edges,
)
from ecosystem.rumi_file_inspect_pack.runtime.inspect import FileInspectService
from ecosystem.rumi_media_inspect_service_pack.runtime.inspect import (
    MediaInspectService,
)
from ecosystem.rumi_workspace_mount_pack.runtime.mounts import (
    WorkspaceMountStore,
    capture_selected_workspace_binding,
)
from tobkiri_host.backends import (
    REQUIRED_PRODUCTION_GATES,
    BackendRegistry,
    BackendStatus,
)
from tobkiri_host.contracts import ResolvedOperationBinding
from tobkiri_host.effects import ProviderOutcome
from tobkiri_host.errors import AuthorizationError, ProviderExecutionError
from tobkiri_host.models import (
    ExecutionKind,
    InvocationFrame,
    OpaqueAuthorityRef,
    RequestContext,
    RuntimeEvidence,
)
from tobkiri_protocol.canonical import canonical_digest
from tests.conformance_support.host_contract import host_contract_for_session


def _bundle_root() -> Path:
    from tests.conformance_support.packaged_profile import packaged_profile_bundle_root

    return packaged_profile_bundle_root()


RUNTIME_ROOT = Path(__file__).resolve().parents[1]
MAP_PATH = (
    RUNTIME_ROOT / "ecosystem" / "defaultspack" / "defaultspack" / "frontend_contract_map.v4.json"
)
MEDIA_PACK = "rumi_media_inspect_service_pack"
MEDIA_CONTRACT = "tobkiri.service.media.inspect.v1"
MEDIA_OPERATION = "rumi_media_inspect_service_pack.media-inspect"
FILE_CONTRACT = "tobkiri.service.file.inspect.v1"
FILE_OPERATION = "rumi_file_inspect_pack.file-inspect.for-media"
MEDIA_FILE_FUNCTION = "rumi_file_inspect_pack.file-inspect.media"
GENERAL_FILE_OPERATION = "rumi_file_inspect_pack.file-inspect"


def _capture_control_session(**kwargs):
    """Compose the Defaultspack runtime surface explicitly for direct tests."""

    from ecosystem.defaultspack.domain.runtime_surface_v4 import (
        create_runtime_surface_services,
    )

    return capture_pack_control_session(
        runtime_surface_factory=create_runtime_surface_services,
        **kwargs,
    )


def _capture_defaultspack_dispatch(active: object, **kwargs: object):
    """Compose production dispatch with Defaultspack-owned dependencies."""

    from ecosystem.defaultspack.domain.runtime_surface_v4 import (
        create_runtime_surface_services,
    )

    return capture_production_dispatch(
        active,
        activation_snapshot_loader=defaultspack_activation_snapshot_loader,
        runtime_surface_factory=create_runtime_surface_services,
        **kwargs,
    )


CONVERSATION_CALLER = "defaultspack.conversation"
FILES_READ_CALLER = "rumi_default_tools_pack.files-read"
MEDIA_CALLER = "rumi_media_inspect_service_pack.media-inspect.service"
WORKSPACE_CONTRACT = "tobkiri.resource.workspace.v1"
WORKSPACE_FUNCTION = "rumi_workspace_mount_pack.workspace-mount.resource"


def _contract(method: str, path: str) -> str:
    return "/api/contracts/defaultspack/" + quote(f"{method.upper()} {path}", safe="")


class _WorkspaceClient:
    def __init__(self, store: WorkspaceMountStore) -> None:
        self.store = store

    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: Mapping[str, Any],
    ) -> Mapping[str, Any]:
        assert contract_id == WORKSPACE_CONTRACT
        assert operation_id == "rumi_workspace_mount_pack.workspace-resource"
        if payload["operation"] == "get":
            mount = self.store.get(str(payload["workspace_id"]))
            if mount is None:
                raise KeyError("workspace mount is unknown")
            return mount
        if payload["operation"] == "list":
            return self.store.snapshot()
        raise AssertionError(operation_id)


def _workspace_binding(store: WorkspaceMountStore) -> dict[str, Any]:
    mount = store.get("defaults")
    assert mount is not None
    root = Path(str(mount["root_path"])).resolve(strict=True)
    root_stat = root.stat()
    binding: dict[str, Any] = {
        "workspace_id": "defaults",
        "access": "read_only",
        "mount_revision": str(
            mount.get("revision") or mount.get("updated_at_ms") or mount.get("updated_at") or ""
        ),
        "canonical_root": str(root),
        "root_st_dev": int(root_stat.st_dev),
        "root_st_ino": int(root_stat.st_ino),
    }
    binding["root_identity"] = hashlib.sha256(
        json.dumps(
            binding,
            ensure_ascii=False,
            sort_keys=True,
            separators=(",", ":"),
        ).encode("utf-8")
    ).hexdigest()
    return binding


class _BrokerMediaClient:
    def __init__(
        self,
        backend: "_MediaBackend",
        session_id: str,
        binding: Mapping[str, Any],
    ) -> None:
        self.backend = backend
        self.session_id = session_id
        self.binding = dict(binding)

    def invoke(
        self,
        contract_id: str,
        operation_id: str,
        payload: Mapping[str, Any],
    ) -> Mapping[str, Any]:
        if contract_id != FILE_CONTRACT:
            raise AssertionError(contract_id)
        return self.backend.session.invoke(
            FILE_CONTRACT,
            FILE_OPERATION,
            {
                **dict(payload),
                "_workspace_binding": self.binding,
                "_session_id": self.session_id,
            },
        )


class _MediaBackend:
    """Production-gated PackVM harness executing the real read-only services."""

    def __init__(
        self,
        store: WorkspaceMountStore,
        binding: Mapping[str, Any],
    ) -> None:
        self.status = BackendStatus(
            backend_id="tobkiri.python-pack-v4",
            execution_kind=ExecutionKind.PACK_VM,
            platform="any",
            backend_digest=canonical_digest({"backend": "media-test-v4"}),
            production_enabled=True,
            conformance_only=False,
            satisfied_gates=REQUIRED_PRODUCTION_GATES,
        )
        self.store = store
        self.binding = dict(binding)
        self.session: Any = None
        self.target_domains: dict[str, str] = {}
        self.artifact_resolver: Any = None
        self.target_domain_resolver: Any = None
        self.calls: list[tuple[str, str]] = []

    def bind_saved_capability_bridge(self, bridge: Any, preflight: Any) -> None:
        """Capture the production interface without emulating saved execution."""

        self.saved_bridge = bridge
        self.saved_preflight = preflight

    def bind_artifact_resolver(self, resolver: Any) -> None:
        """Accept the activation-bound artifact resolver used by Production."""

        self.artifact_resolver = resolver

    def bind_target_domain_resolver(self, resolver: Any) -> None:
        """Accept the Authority-owned target-domain resolver."""

        self.target_domain_resolver = resolver

    def materialize(self, binding: Any, reservation_id: str) -> RuntimeEvidence:
        del reservation_id
        return RuntimeEvidence(
            domain_ref=OpaqueAuthorityRef(self.target_domains[binding.principal_ref.value]),
            executable_digest=binding.function.implementation_digest,
            backend_digest=self.status.backend_digest,
            authenticated_channel=True,
            nonce_fresh=True,
        )

    def invoke(self, request: Any) -> ProviderOutcome:
        self.calls.append((request.contract_id, request.operation_id))
        if request.contract_id == MEDIA_CONTRACT:
            workspace_binding = request.payload.get("_workspace_binding")
            if not isinstance(workspace_binding, Mapping):
                raise PermissionError("Host workspace binding is missing")
            client = _BrokerMediaClient(
                self,
                request.context.caller_session_id,
                workspace_binding,
            )
            result = MediaInspectService(client).invoke(
                str(request.payload.get("name") or ""),
                request.payload,
            )
            return ProviderOutcome(result)
        if request.contract_id == FILE_CONTRACT:
            payload = dict(request.payload)
            operation = str(payload.pop("name", ""))
            result = FileInspectService(_WorkspaceClient(self.store)).invoke(
                operation,
                payload,
            )
            return ProviderOutcome(result)
        raise AssertionError((request.contract_id, request.operation_id))

    def cancel(self, request_id: str) -> None:
        del request_id

    def terminate(self, domain_id: str) -> None:
        del domain_id


class _PackRouteValidationBackend:
    """Test-only backend for one Pack's captured route availability."""

    def __init__(self, pack_id: str, *, ready: bool) -> None:
        self._pack_id = pack_id
        self.status = BackendStatus(
            backend_id="tobkiri.python-pack-v4",
            execution_kind=ExecutionKind.PACK_VM,
            platform="any",
            backend_digest=canonical_digest(
                {"backend": "route-validation-v4", "pack_id": pack_id, "ready": ready}
            ),
            production_enabled=ready,
            conformance_only=not ready,
            satisfied_gates=REQUIRED_PRODUCTION_GATES if ready else frozenset(),
            unavailable_reason=(
                None
                if ready
                else "authenticated PackVM supervisor is not registered for the selected backend"
            ),
        )

    def supports(self, binding: Any) -> bool:
        return binding.artifact.pack_id == self._pack_id

    def bind_saved_capability_bridge(self, bridge: Any, preflight: Any) -> None:
        """Accept capture wiring; this backend rejects every invocation below."""

        self.saved_bridge = bridge
        self.saved_preflight = preflight

    def bind_artifact_resolver(self, resolver: Any) -> None:
        del resolver

    def materialize(self, binding: Any, reservation_id: str) -> RuntimeEvidence:
        del binding, reservation_id
        raise AssertionError("route validation backend must not materialize")

    def invoke(self, request: Any) -> ProviderOutcome:
        del request
        raise AssertionError("route validation backend must not invoke")

    def cancel(self, request_id: str) -> None:
        del request_id

    def terminate(self, domain_id: str) -> None:
        del domain_id


ReadReply = tuple[bytes, int]
StatReply = tuple[int, int, int]
ReadPeer = tuple[dict[str, ReadReply | Callable[[], ReadReply]], list[str]]
StatPeer = tuple[dict[str, StatReply | Callable[[], StatReply]], list[str]]


@pytest.fixture
def media_raw_peer() -> ReadPeer:
    """Offer controlled binary replies from the test Launcher peer."""
    return {}, []


@pytest.fixture
def media_stat_peer() -> StatPeer:
    """Offer exact descriptor metadata from the test Launcher peer."""
    return {}, []


def _capture_test_media_port(
    monkeypatch: pytest.MonkeyPatch, selected_workspace: Mapping[str, Any],
    raw_peer: ReadPeer | None = None,
    stat_peer: StatPeer | None = None,
) -> None:
    """Supply the native IPC peer while keeping the signed Broker and Host real."""
    from core_runtime import native_provider_prepare_ipc as ipc

    def legacy_projection(phase: str, payload: Mapping[str, Any]) -> dict[str, Any]:
        if phase == "prepare-inspection":
            class ChildRequest(RuntimeError):
                pass

            class CaptureFile:
                def invoke(self, contract, operation, request):
                    assert (contract, operation) == (FILE_CONTRACT, FILE_OPERATION)
                    raise ChildRequest(request)

            try:
                return {"result": MediaInspectService(CaptureFile()).invoke(
                    payload["name"], payload,
                )}
            except ChildRequest as captured:
                return {"request": captured.args[0]}

        class CapturedFile:
            def invoke(self, contract, operation, request):
                assert (contract, operation) == (FILE_CONTRACT, FILE_OPERATION)
                return payload["file"]

        request = payload["request"]
        return MediaInspectService(CapturedFile()).invoke(request["name"], request)

    typed = os.environ.get("TOBKIRI_TEST_MEDIA_INSPECT_WASM")
    if typed:
        from wasmtime import Config, Engine, Store
        from wasmtime.component import Component, Linker

        configuration = Config()
        configuration.target = "pulley64"
        configuration.consume_fuel = True
        engine = Engine(configuration)
        guest = Component(engine, Path(typed).read_bytes())
        assert set(guest.type.imports(engine)) == {"tobkiri:core/types@1.2.0"}
        data = guest.get_export_index("local:media-inspect/data@1.0.0")
        assert data is not None

    def invoke(borrow: ipc.NativeMediaInspectRequest) -> str:
        borrow.assert_current()
        assert borrow.workspace == selected_workspace
        payload = json.loads(borrow.input)
        public = payload if borrow.phase == "prepare-inspection" else payload["request"]
        assert set(public) <= {"name", "path", "workspace_id", "profile_id", "encoding"}
        expected = legacy_projection(borrow.phase, payload)
        rendered = json.dumps(expected, ensure_ascii=False, allow_nan=False,
                              separators=(",", ":"), sort_keys=True)
        if typed:
            store = Store(engine)
            store.set_limits(memory_size=64 * 1024 * 1024, memories=1)
            store.set_fuel(2_000_000_000)
            instance = Linker(engine).instantiate(store, guest)
            index = guest.get_export_index(borrow.phase, data)
            assert index is not None
            function = instance.get_func(store, index)
            assert function is not None
            result = function(store, borrow.input.decode())
            function.post_return(store)
            assert isinstance(result, str) and result == rendered
            rendered = result
        borrow.assert_current()
        return rendered

    monkeypatch.setattr(
        ipc, "capture_launcher_media_inspect", lambda: ("sha256:" + "3" * 64, invoke),
    )
    if raw_peer is not None:
        outcomes, calls = raw_peer

        def read_raw(borrow: ipc.NativeMediaFileReadRequest) -> ReadReply:
            borrow.assert_current()
            assert borrow.workspace == selected_workspace
            assert borrow.context.profile_id == "defaults"
            calls.append(borrow.relative_path)
            outcome = outcomes[borrow.relative_path]
            return outcome() if callable(outcome) else outcome

        monkeypatch.setattr(
            ipc, "capture_launcher_media_file_read", lambda: ("sha256:" + "3" * 64, read_raw),
        )
    if stat_peer is not None:
        stat_outcomes, stat_calls = stat_peer

        def stat_file(borrow: ipc.NativeMediaFileStatRequest) -> ipc.NativeMediaFileStat:
            borrow.assert_current()
            assert borrow.workspace == selected_workspace
            assert borrow.context.profile_id == "defaults"
            stat_calls.append(borrow.relative_path)
            outcome = stat_outcomes[borrow.relative_path]
            return ipc.NativeMediaFileStat(*(outcome() if callable(outcome) else outcome))

        monkeypatch.setattr(
            ipc, "capture_launcher_media_file_stat", lambda: ("sha256:" + "3" * 64, stat_file),
        )


@pytest.fixture
def native_file_observations(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[list[dict[str, Any]], list[Path]]:
    """Observe physical snapshots and reject Python File opens in signed hooks."""
    from core_runtime.bootstrap import production_v4

    snapshots: list[dict[str, Any]] = []
    python_opens: list[Path] = []
    observed_modules: set[str] = set()
    load_factory = production_v4.load_host_provider_factory

    def observe_factory(pack_root: Path, binding: ResolvedOperationBinding) -> Any:
        factory = load_factory(pack_root, binding)
        if factory is None or factory.function_id not in (
            WORKSPACE_FUNCTION, MEDIA_FILE_FUNCTION,
        ):
            return factory
        module_name = type(factory).__module__
        if module_name in observed_modules:
            return factory
        observed_modules.add(module_name)
        module = sys.modules[module_name]
        if factory.function_id == WORKSPACE_FUNCTION:
            store_type = module.WorkspaceMountStore
            snapshot = store_type.snapshot

            def observe_snapshot(store: WorkspaceMountStore) -> dict[str, Any]:
                result = snapshot(store)
                snapshots.append(result)
                return result

            monkeypatch.setattr(store_type, "snapshot", observe_snapshot)
        else:
            def reject_python_open(root: Path) -> int:
                python_opens.append(root)
                raise AssertionError("native Media File must not open a Python descriptor")

            monkeypatch.setattr(module, "_open_workspace_root", reject_python_open)
        return factory

    monkeypatch.setattr(production_v4, "load_host_provider_factory", observe_factory)
    return snapshots, python_opens


@pytest.fixture
def media_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, request: pytest.FixtureRequest,
    media_raw_peer: ReadPeer, media_stat_peer: StatPeer,
):
    mode = getattr(request, "param", None)
    native = mode in {"native", "native-file"}
    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    (workspace / "sample.png").write_bytes(b"\x89PNG\r\n")
    if native:
        (workspace / "values.json").write_text(
            json.dumps({"big": 9007199254740993, "ratio": -0.125, "text": "A" * (600 * 1024)}),
            encoding="utf-8",
        )
    outside = tmp_path / "outside.png"
    outside.write_bytes(b"outside")
    try:
        (workspace / "outside-link.png").symlink_to(outside)
    except OSError:
        pytest.skip("symlinks are unavailable")

    store = WorkspaceMountStore("defaults", user_data_root=user_data)
    mounted = store.mount("defaults", str(workspace), expected_revision=0)
    store.select("defaults", expected_revision=int(mounted["revision"]))
    active = capture_default_profile(confirmation=prepare_default_profile_confirmation())
    control = _capture_control_session()
    control.invoke(
        PACK_CONTROL_CONTRACT,
        "pack.install",
        {"pack_id": MEDIA_PACK, "_session_id": "setup"},
    )
    candidate = control.invoke(
        PACK_CONTROL_CONTRACT,
        "approval.candidate",
        {"pack_id": MEDIA_PACK, "_session_id": "setup"},
    )
    control.invoke(
        PACK_CONTROL_CONTRACT,
        "approval.approve",
        {
            "pack_id": MEDIA_PACK,
            "candidate_id": candidate["candidate_id"],
            "_session_id": "setup",
        },
    )
    control.invoke(
        PACK_CONTROL_CONTRACT,
        "pack.enable",
        {"pack_id": MEDIA_PACK, "_session_id": "setup"},
    )
    active = capture_default_profile()

    authority_path = user_data / "authority" / "v4.sqlite3"
    if mode == "native-file":
        request.getfixturevalue("native_file_observations")
    if native:
        _capture_test_media_port(
            monkeypatch,
            capture_selected_workspace_binding("defaults", user_data_root=user_data),
            media_raw_peer if mode == "native-file" else None,
            media_stat_peer if mode == "native-file" else None,
        )
    else:
        authority_setup = AuthorityStore(authority_path)
        binding = _workspace_binding(store)
        backend = _MediaBackend(store, binding)
        authority_session = _capture_defaultspack_dispatch(
            active,
            bundle_root=_bundle_root(),
            ecosystem_root=RUNTIME_ROOT / "ecosystem",
            authority_store=authority_setup,
            backends=BackendRegistry((backend,)),
        )
        authority_session.close()

    authority = AuthorityStore(authority_path)
    session = _capture_defaultspack_dispatch(
        active,
        bundle_root=_bundle_root(),
        ecosystem_root=RUNTIME_ROOT / "ecosystem",
        authority_store=authority,
        backends=BackendRegistry(
            (
                _PackRouteValidationBackend("defaultspack", ready=True),
                _PackRouteValidationBackend(MEDIA_PACK, ready=False),
            )
        ),
    )
    if native:
        publish = session.native_provider_runtime_publish
        assert publish is not None
        publish("fixture-native-media-launcher", lambda: None)

    catalog = BundledCatalog.load(_bundle_root())
    bindings = load_frontend_contract_bindings(
        MAP_PATH,
        catalog.packs["runtime.tauri.application.default"],
    )
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="media-test-secret"),
        dispatch_session=session,
        contract_bindings=bindings,
        capability_snapshot_factory=defaultspack_capability_snapshot,
        application_presentation=DefaultspackHTTPPresentation(),
        host_contract=host_contract_for_session(session),
        workspace_binding_resolver=lambda profile_id: capture_selected_workspace_binding(
            profile_id,
            user_data_root=user_data,
        ),
    )
    server.start()
    try:
        yield server, session, control, authority, user_data
    finally:
        server.stop()
        session.close()


def _request(
    server: PackAPIServer,
    method: str,
    path: str,
    *,
    body: object | None = None,
    headers: Mapping[str, str] | None = None,
    timeout: int = 15,
) -> tuple[int, dict[str, Any], list[tuple[str, str]]]:
    connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=timeout)
    encoded = None if body is None else json.dumps(body).encode("utf-8")
    request_headers = dict(headers or {})
    if encoded is not None:
        request_headers.setdefault("Content-Type", "application/json")
    connection.request(method, path, body=encoded, headers=request_headers)
    response = connection.getresponse()
    payload = json.loads(response.read().decode("utf-8"))
    response_headers = response.getheaders()
    connection.close()
    return response.status, payload, response_headers


def _authenticated(server: PackAPIServer) -> dict[str, str]:
    origin = f"http://127.0.0.1:{server.port}"
    status, bootstrap, _ = _request(
        server,
        "POST",
        "/api/panel/auth/bootstrap",
        body={},
        headers={"X-Rumi-Desktop-Bootstrap": "media-test-secret"},
    )
    assert status == 200, bootstrap
    status, exchange, response_headers = _request(
        server,
        "POST",
        "/api/panel/auth/exchange",
        body={"code": bootstrap["data"]["code"]},
        headers={"Origin": origin},
    )
    assert status == 200, exchange
    cookie = next(value for key, value in response_headers if key.lower() == "set-cookie").split(
        ";", 1
    )[0]
    return {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": str(exchange["data"]["csrf_token"]),
    }


def _dynamic_request(
    server: PackAPIServer,
    headers: Mapping[str, str],
    host: Mapping[str, Any],
    target: Mapping[str, Any],
    payload: Mapping[str, Any],
    *,
    request_id: str | None = None,
) -> tuple[int, dict[str, Any]]:
    request_id = request_id or str(uuid.uuid4())
    body = {
        "request_id": str(uuid.uuid4()),
        "expires_at": time.time() + 30,
        "profile_id": host["profile_id"],
        "profile_revision": host["profile_revision"],
        "activation_id": host["activation_id"],
        "plan_hash": host["plan_hash"],
        "catalog_hash": host["catalog_hash"],
        "contribution_id": target["contribution_id"],
        "owner_pack_id": target["owner_pack_id"],
        "contract_id": target["action_contract"],
        "payload": dict(payload),
    }
    status, result, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/ui/capability/invoke"),
        body=body,
        headers={**headers, "X-Tobkiri-Request-ID": request_id},
        timeout=45,
    )
    return status, result


def test_media_wasm_cannot_rewrite_the_file_operation() -> None:
    from tobkiri_host.native_media_inspect import run_media_inspect

    workspace = {"workspace_id": "selected"}
    payload = {
        "name": "image.inspect",
        "path": "sample.png",
        "workspace_id": "selected",
        "profile_id": "defaults",
        "_workspace_binding": workspace,
        "require_selected": True,
    }

    def prepare(phase, document):
        assert phase == "prepare-inspection"
        assert "_workspace_binding" not in json.loads(document)
        return json.dumps({"request": {
            "name": "read", "path": "other.txt", "workspace_id": "selected",
            "profile_id": "defaults",
        }})

    def read_file(*_arguments):
        pytest.fail("a changed File operation reached the Host")

    with pytest.raises(AuthorityDenied, match="changed its captured File request"):
        run_media_inspect(payload, workspace, "defaults", prepare, read_file, lambda: None)


def test_native_media_file_read_is_exact_one_shot_and_scope_bound() -> None:
    from tobkiri_host.native_media_inspect import (
        bind_native_media_file_effect,
        capture_native_media_file_read,
        capture_native_media_file_stat,
    )

    envelope = object()
    with bind_native_media_file_effect(envelope, read=lambda _path, _limit: (b"raw", 4)):
        assert capture_native_media_file_read(object()) is None
        read = capture_native_media_file_read(envelope)
        assert read is not None
        wrong_effect = capture_native_media_file_stat(envelope)
        assert wrong_effect is not None
        with pytest.raises(AuthorityDenied, match="does not match"):
            wrong_effect("sample.txt")
        copied = copy_context()
        assert read("sample.txt", 4) == (b"raw", 4)
        with pytest.raises(AuthorityDenied, match="no longer usable"):
            read("sample.txt", 4)
    assert capture_native_media_file_read(envelope) is None
    captured = copied.run(capture_native_media_file_read, envelope)
    assert captured is not None
    with pytest.raises(AuthorityDenied, match="no longer usable"):
        captured("sample.txt", 4)


@pytest.mark.parametrize("media_server", ["native"], indirect=True)
def test_native_media_inspects_only_the_captured_workspace_once(
    media_server, monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:
    """Use the ordinary optional Pack and real File Inspect Host without its VM."""
    server, session, _control, _authority, user_data = media_server
    assert session.assert_operation_ready(MEDIA_CONTRACT, MEDIA_OPERATION) is ExecutionKind.WASM
    headers = _authenticated(server)
    status, catalog, _ = _request(
        server, "GET", _contract("GET", "/api/ui/catalog"),
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, catalog
    host = catalog["data"]["dynamic_host"]
    target, = [
        item for item in host["contributions"] if item.get("action_contract") == MEDIA_CONTRACT
    ]
    reads = []
    workspace_calls = []
    invoke = session.broker.invoke

    def observe_file(
        frame: InvocationFrame, context: RequestContext, **options: Any,
    ) -> Mapping[str, Any]:
        if (frame.contract_id, frame.operation_id) == (FILE_CONTRACT, FILE_OPERATION):
            assert frame.payload["require_selected"] is True
            assert frame.payload["_workspace_binding"] == capture_selected_workspace_binding(
                "defaults", user_data_root=user_data,
            )
            reads.append((frame.payload["name"], frame.payload["path"]))
        if frame.contract_id == WORKSPACE_CONTRACT:
            workspace_calls.append(frame.payload["operation"])
        return invoke(frame, context, **options)

    monkeypatch.setattr(session.broker, "invoke", observe_file)

    status, result = _dynamic_request(
        server, headers, host, target, {"name": "document.parse", "path": "missing.pdf"},
    )
    assert status == 200 and result["data"]["status"] == "unavailable", result
    assert reads == []
    assert workspace_calls == []

    def inspect(name: str, path: str) -> Mapping[str, Any]:
        captured = capture_selected_workspace_binding("defaults", user_data_root=user_data)
        return session.invoke(
            MEDIA_CONTRACT, MEDIA_OPERATION,
            {
                "name": name, "path": path, "profile_id": "defaults",
                "workspace_id": captured["workspace_id"], "require_selected": True,
                "_workspace_binding": captured, "_session_id": "media-file-integration",
            },
            timeout_ms=120_000,
        )

    result = inspect("document.parse", "values.json")
    assert result["content"] == {
        "big": 9007199254740993, "ratio": -0.125, "text": "A" * (600 * 1024),
    }
    assert reads == [("read", "values.json")]
    assert workspace_calls == ["list"]

    with pytest.raises(ProviderExecutionError):
        inspect("image.inspect", "outside-link.png")
    assert reads[-1:] == [("stat", "outside-link.png")]

    captured = capture_selected_workspace_binding("defaults", user_data_root=user_data)
    store = WorkspaceMountStore("defaults", user_data_root=user_data)
    other = tmp_path / "other-workspace"
    other.mkdir()
    mounted = store.mount("other", str(other), expected_revision=store.snapshot()["revision"])
    store.select("other", expected_revision=mounted["revision"])
    with pytest.raises(ProviderExecutionError):
        session.invoke(
            MEDIA_CONTRACT, MEDIA_OPERATION,
            {
                "name": "image.inspect", "path": "sample.png",
                "profile_id": "defaults", "workspace_id": "defaults",
                "_workspace_binding": captured, "require_selected": True,
                "_session_id": "stale-media-workspace",
            },
        )
    assert reads == [("read", "values.json"), ("stat", "outside-link.png")]
    assert workspace_calls == ["list", "list"]


@pytest.mark.parametrize("media_server", ["native-file"], indirect=True)
def test_native_media_http_replays_exact_json_and_stat(
    media_server, monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
    media_raw_peer: ReadPeer,
    media_stat_peer: StatPeer,
    native_file_observations: tuple[list[dict[str, Any]], list[Path]],
) -> None:
    """Use the signed native File read, then replay numbers and stat unchanged."""
    server, session, _control, _authority, _user_data = media_server
    workspace = tmp_path / "workspace"
    content = {"big": 9007199254740993, "ratio": -0.125, "negative": -(10**25)}
    (workspace / "precise.json").write_text("null", encoding="utf-16")
    outcomes, raw_calls = media_raw_peer
    encoded = json.dumps(content).encode("utf-16")
    outcomes["precise.json"] = (encoded, len(encoded) + 2)
    stat_outcomes, stat_calls = media_stat_peer
    size, modified_ns = (1 << 54) + 7, -(10**20) + 9
    stat_outcomes["sample.png"] = (1, size, modified_ns)
    headers = _authenticated(server)
    status, catalog, _ = _request(
        server, "GET", _contract("GET", "/api/ui/catalog"),
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, catalog
    host = catalog["data"]["dynamic_host"]
    target, = [
        item for item in host["contributions"] if item.get("action_contract") == MEDIA_CONTRACT
    ]
    snapshots, python_opens = native_file_observations
    snapshots.clear()
    file_calls = []
    workspace_outputs = []
    invoke = session.broker.invoke

    def observe_file(
        frame: InvocationFrame, context: RequestContext, **options: Any,
    ) -> Mapping[str, Any]:
        if (frame.contract_id, frame.operation_id) == (FILE_CONTRACT, FILE_OPERATION):
            file_calls.append(frame.payload["name"])
        result = invoke(frame, context, **options)
        if frame.contract_id == WORKSPACE_CONTRACT:
            assert frame.payload["operation"] == "list"
            workspace_outputs.append(result)
        return result

    monkeypatch.setattr(session.broker, "invoke", observe_file)
    cases = (
        ("document.parse", "precise.json", "content", content),
        ("image.inspect", "sample.png", "modified_ns", modified_ns),
    )
    for count, (name, path, field, expected) in enumerate(cases, start=1):
        request_id = str(uuid.uuid4())
        payload = {"name": name, "path": path}
        if field == "content":
            payload["encoding"] = "utf-16"
        status, initial = _dynamic_request(
            server, headers, host, target, payload, request_id=request_id,
        )
        assert status == 200, initial
        assert initial["data"][field] == expected
        if field == "content":
            assert initial["data"]["size"] == len(encoded) + 2
        else:
            assert initial["data"]["size"] == size
        status, replay = _dynamic_request(
            server, headers, host, target, payload, request_id=request_id,
        )
        assert (status, replay) == (200, initial)
        assert len(snapshots) == count
        assert workspace_outputs == snapshots
    assert file_calls == ["read", "stat"]
    assert raw_calls == ["precise.json"]
    assert stat_calls == ["sample.png"]
    assert all(snapshot["selected_workspace_id"] == "defaults" for snapshot in snapshots)
    # The File owner must fail decoding the selected raw result even if the old
    # path would reopen a valid document at the same name.
    (workspace / "invalid.json").write_text("null", encoding="utf-8")
    outcomes["invalid.json"] = (b"\xff", 1)
    status, invalid = _dynamic_request(
        server, headers, host, target, {"name": "document.parse", "path": "invalid.json"},
    )
    assert status >= 400 and invalid["success"] is False, invalid
    assert file_calls == ["read", "stat", "read"]
    assert raw_calls == ["precise.json", "invalid.json"]
    assert len(snapshots) == 3
    assert python_opens == []


@pytest.mark.parametrize("media_server", ["native-file"], indirect=True)
@pytest.mark.parametrize("change", ["replace-root", "change-selection"])
def test_native_media_withholds_file_result_when_workspace_changes_during_effect(
    media_server, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, change: str,
    media_raw_peer: ReadPeer,
    media_stat_peer: StatPeer,
    native_file_observations: tuple[list[dict[str, Any]], list[Path]],
) -> None:
    """Exercise the signed File and Workspace invocation with a late mount change."""
    server, session, _control, _authority, user_data = media_server
    workspace = tmp_path / "workspace"
    headers = _authenticated(server)
    status, catalog, _ = _request(
        server, "GET", _contract("GET", "/api/ui/catalog"),
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, catalog
    host = catalog["data"]["dynamic_host"]
    target, = [
        item for item in host["contributions"] if item.get("action_contract") == MEDIA_CONTRACT
    ]
    snapshots, python_opens = native_file_observations
    snapshots.clear()
    workspace_calls = []
    file_outputs = []
    changes = []
    invoke = session.broker.invoke

    def observe_file(
        frame: InvocationFrame, context: RequestContext, **options: Any,
    ) -> Mapping[str, Any]:
        if frame.contract_id == WORKSPACE_CONTRACT:
            workspace_calls.append(frame.payload["operation"])
        result = invoke(frame, context, **options)
        if (frame.contract_id, frame.operation_id) == (FILE_CONTRACT, FILE_OPERATION):
            file_outputs.append(result)
        return result

    monkeypatch.setattr(session.broker, "invoke", observe_file)
    if change == "replace-root":
        (workspace / "race.json").write_text('{"old": true}', encoding="utf-8")
        original_inode = workspace.stat().st_ino
        outcomes, calls = media_raw_peer
        name, path = "document.parse", "race.json"

        def replace_root() -> ReadReply:
            workspace.rename(tmp_path / "previous-workspace")
            workspace.mkdir()
            (workspace / path).write_text('{"replacement": true}', encoding="utf-8")
            assert workspace.stat().st_ino != original_inode
            changes.append(change)
            data = b'{"native": true}'
            return data, len(data)

        outcomes[path] = replace_root
    else:
        replacement = tmp_path / "other-workspace"
        replacement.mkdir()
        store = WorkspaceMountStore("defaults", user_data_root=user_data)
        mounted = store.mount(
            "other", str(replacement), expected_revision=store.snapshot()["revision"],
        )
        stat_outcomes, calls = media_stat_peer
        name, path = "image.inspect", "sample.png"

        def change_selection() -> StatReply:
            selected = store.select("other", expected_revision=mounted["revision"])
            assert selected["selected_workspace_id"] == "other"
            changes.append(change)
            return 1, 6, 42

        stat_outcomes[path] = change_selection

    status, result = _dynamic_request(server, headers, host, target, {"name": name, "path": path})
    assert status >= 400 and result["success"] is False, result
    assert calls == [path]
    assert changes == [change]
    assert workspace_calls == ["list"]
    assert len(snapshots) == 1
    assert snapshots[0]["selected_workspace_id"] == "defaults"
    assert file_outputs == []
    assert python_opens == []


def test_media_catalog_reports_missing_authenticated_supervisor(media_server) -> None:
    """The selected Pack stays non-invokable without a real PackVM supervisor."""

    server, _session, _control, _authority, _user_data = media_server
    row = next(
        item
        for item in capture_pack_catalog_reader().read()["packs"]
        if item["pack_id"] == MEDIA_PACK
    )
    assert row["enabled"] is True
    assert row["approved"] is True
    assert row["operations_api_version"] == "io.tobkiri.pack-operations.v1"
    assert "declared_operations" not in row
    assert "invokable_operations" not in row
    assert {item["name"] for item in row["capabilities"]} == {
        "file.inspect",
        "media.inspect",
    }
    media_operations = [
        item
        for item in row["operations"]
        if item["contract_id"] == MEDIA_CONTRACT and item["invokable"] is True
    ]
    assert len(media_operations) == 1, row
    operation = media_operations[0]
    assert operation["operation_id"] == MEDIA_OPERATION
    assert operation["capabilities"] == operation["required_capabilities"]
    assert isinstance(operation["input_schema"], dict)

    headers = _authenticated(server)
    status, catalog, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/catalog"),
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, catalog
    host = catalog["data"]["dynamic_host"]
    assert all(item["owner_pack_id"] != MEDIA_PACK for item in host["contributions"])
    diagnostic = next(item for item in host["diagnostics"] if item["owner_pack_id"] == MEDIA_PACK)
    assert diagnostic["code"] == "production_backend_unavailable"
    assert diagnostic["severity"] == "error"
    assert diagnostic["contribution_id"] == f"pack.{MEDIA_PACK}.{MEDIA_OPERATION}"
    assert diagnostic["operation_id"] == MEDIA_OPERATION
    assert "authenticated PackVM supervisor" in diagnostic["message"]


def test_deleted_approval_removes_descriptor_and_fences_capture(media_server) -> None:
    """Approval deletion immediately removes projection and denies the old session."""

    server, session, control, _authority, user_data = media_server
    headers = _authenticated(server)
    status, catalog, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/catalog"),
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200
    host = catalog["data"]["dynamic_host"]
    assert all(item["owner_pack_id"] != MEDIA_PACK for item in host["contributions"])
    approval = user_data / "pack_control" / "approvals" / "defaults" / f"{MEDIA_PACK}.json"
    approval.unlink()
    row = control.invoke(
        PACK_CONTROL_CONTRACT,
        "pack.status",
        {"pack_id": MEDIA_PACK, "_session_id": "lifecycle"},
    )
    assert row["approved"] is False
    assert row["enabled"] is False
    with pytest.raises(Exception, match="approval"):
        session.assert_current()


def test_corrupt_approval_fences_captured_dependency_authority(media_server) -> None:
    """Corrupt approval bytes revoke the Media edge and its File dependency edge."""

    _server, session, control, _authority, user_data = media_server
    approval = user_data / "pack_control" / "approvals" / "defaults" / f"{MEDIA_PACK}.json"
    approval.write_text("{", encoding="utf-8")
    row = control.invoke(
        PACK_CONTROL_CONTRACT,
        "pack.status",
        {"pack_id": MEDIA_PACK, "_session_id": "lifecycle"},
    )
    assert row["approved"] is False
    assert row["enabled"] is False
    with pytest.raises(Exception, match="approval"):
        session.assert_current()


def test_file_operations_have_exact_distinct_callers(media_server) -> None:
    """Keep each signed File Inspect caller on its own operation."""

    _server, session, _control, authority, _user_data = media_server
    matching_grants = {
        operation_id: tuple(
            grant
            for grant in authority.list_grants()
            if grant.target.operation_id == operation_id
        )
        for operation_id in (GENERAL_FILE_OPERATION, FILE_OPERATION)
    }
    callers_by_operation = {
        operation_id: {grant.caller.function_id for grant in grants}
        for operation_id, grants in matching_grants.items()
    }

    assert callers_by_operation == {
        GENERAL_FILE_OPERATION: {CONVERSATION_CALLER, FILES_READ_CALLER},
        FILE_OPERATION: {MEDIA_CALLER},
    }
    for operation_id, grants in matching_grants.items():
        assert len(grants) == len(callers_by_operation[operation_id])

    domains = [
        domain for domain in authority.list_domains()
        if domain.activation_id == session.activation_id and domain.state.value == "active"
    ]
    base_context = session.context_for(
        MEDIA_CONTRACT,
        MEDIA_OPERATION,
        "crossed-file-edge",
    )
    payload = {
        "name": "stat",
        "path": "sample.png",
        "profile_id": "defaults",
        "workspace_id": "defaults",
        "_workspace_binding": {},
    }
    crossed_edges = [
        (grant, target)
        for operation, target in (
            (GENERAL_FILE_OPERATION, FILE_OPERATION),
            (FILE_OPERATION, GENERAL_FILE_OPERATION),
        )
        for grant in matching_grants[operation]
    ]
    for caller_grant, target_operation in crossed_edges:
        caller = caller_grant.caller
        caller_domain = next(
            domain
            for domain in domains
            if caller.principal_id in domain.principal_ids
        )
        target_binding = session.broker._catalog.resolve(
            FILE_CONTRACT,
            target_operation,
            ">=1,<2",
        )
        target_domain = next(
            domain
            for domain in domains
            if target_binding.principal_ref.value in domain.principal_ids
        )
        with authority._connection() as connection:
            caller_sessions = connection.execute(
                "SELECT session_id FROM execution_sessions"
                " WHERE domain_id = ? AND principal_id = ? AND active = 1",
                (caller_domain.domain_id, caller.principal_id),
            ).fetchall()
        assert len(caller_sessions) == 1, caller.function_id
        caller_session_id = str(caller_sessions[0][0])
        session_domain, session_principal_id = authority.resolve_authenticated_session(
            caller_session_id
        )
        assert session_domain == caller_domain
        assert session_principal_id == caller.principal_id
        crossed_context = replace(
            base_context,
            request_id=f"request.{uuid.uuid4().hex}",
            trace_id=f"trace.{uuid.uuid4().hex}",
            caller_principal=OpaqueAuthorityRef(caller.principal_id),
            caller_session_id=caller_session_id,
            caller_domain_id=caller_domain.domain_id,
            caller_boot_epoch=caller_domain.boot_epoch,
            target_domain_id=target_domain.domain_id,
            target_boot_epoch=target_domain.boot_epoch,
            target_backend_digest=base_context.target_backend_digest,
            handle_namespace=f"crossed.{target_operation}",
        )
        frame = InvocationFrame(
            contract_id=FILE_CONTRACT,
            version_range=">=1,<2",
            operation_id=target_operation,
            payload=payload,
        )
        with pytest.raises(AuthorizationError, match="static authorization failed"):
            session.broker.invoke(
                frame,
                crossed_context,
                effect_scope=session.effect_scope_for(
                    FILE_CONTRACT,
                    caller_grant.target.operation_id,
                    payload,
                    crossed_context,
                ),
            )


def test_pack_root_identity_rejects_root_symlink_and_detects_swap(tmp_path: Path) -> None:
    """Root binding ignores unrelated content but rejects root replacement links."""

    pack_root = tmp_path / "pack"
    pack_root.mkdir()
    (pack_root / "runtime.py").write_text("pass\n", encoding="utf-8")
    captured = _pack_root_identities({MEDIA_PACK: pack_root})

    moved_root = tmp_path / "pack-old"
    pack_root.rename(moved_root)
    pack_root.mkdir()
    (pack_root / "runtime.py").write_text("pass\n", encoding="utf-8")
    assert _pack_root_identities({MEDIA_PACK: pack_root}) != captured

    bin_directory = pack_root / "webapp" / "node_modules" / ".bin"
    bin_directory.mkdir(parents=True)
    (bin_directory / "tool").symlink_to(moved_root / "runtime.py")
    replacement_identity = _pack_root_identities({MEDIA_PACK: pack_root})

    linked_root = tmp_path / "pack-link"
    linked_root.symlink_to(pack_root, target_is_directory=True)
    with pytest.raises(AuthorityDenied, match="root is unavailable"):
        _pack_root_identities({MEDIA_PACK: linked_root})
    assert replacement_identity == _pack_root_identities({MEDIA_PACK: pack_root})


def test_media_dynamic_projection_stops_at_direct_signed_dependency() -> None:
    """Transitive implementation closure must not acquire inferred callers."""

    catalog = BundledCatalog.load(_bundle_root())
    (workspace_edge,) = (
        edge for edge in catalog.profiles["defaults"]["requested_edges"]
        if edge["caller_function_id"] == "rumi_file_inspect_pack.file-inspect.media"
    )
    assert workspace_edge["target_provider_id"] == (
        "rumi_workspace_mount_pack.workspace-mount.resource"
    )
    assert workspace_edge["requested_scope_template"]["dimensions"] == {
        "contract": ["tobkiri.resource.workspace.v1"],
        "operation": ["rumi_workspace_mount_pack.workspace-resource"],
    }

    edges = dynamic_profile_edges(catalog, "defaults", (MEDIA_PACK,))

    assert {
        (
            str(edge["caller_function_id"]),
            str(edge["target_provider_id"]),
            str(edge["contract_id"]),
            str(edge["operation_id"]),
        )
        for edge in edges
    } == {
        (
            "shell.tauri.default",
            "rumi_media_inspect_service_pack.media-inspect.service",
            MEDIA_CONTRACT,
            MEDIA_OPERATION,
        ),
        (
            "rumi_media_inspect_service_pack.media-inspect.service",
            "rumi_file_inspect_pack.file-inspect.media",
            FILE_CONTRACT,
            FILE_OPERATION,
        ),
    }


@pytest.mark.parametrize(
    ("dependency_id", "message"),
    (
        ("missing.file.pack", "not in the exact inventory"),
        (
            "rumi_host_authority_bridge_pack",
            "does not provide a signed required Contract",
        ),
    ),
)
def test_media_dependency_graph_rejects_missing_or_forged_pack(
    dependency_id: str,
    message: str,
) -> None:
    """A Pack ID alone cannot forge the signed Media-to-File dependency edge."""

    bundled = BundledCatalog.load(_bundle_root())
    media_manifest = json.loads(
        (RUNTIME_ROOT / "ecosystem" / MEDIA_PACK / "pack.v4.json").read_text(encoding="utf-8")
    )
    media_manifest["requirements"]["pack_dependencies"] = {dependency_id: ">=1.0.0,<2.0.0"}
    catalog = BundledCatalog(
        root=bundled.root,
        packs={**bundled.packs, MEDIA_PACK: media_manifest},
        bases=bundled.bases,
        shells=bundled.shells,
        profiles=bundled.profiles,
    )
    with pytest.raises(ProfileResolutionDenied, match=message):
        dynamic_profile_edges(catalog, "defaults", (MEDIA_PACK,))

"""Real-server proof for the production frontend-to-Broker contract path."""

from __future__ import annotations

import hashlib
import http.client
import json
import logging
import os
import subprocess
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import contextmanager
from dataclasses import replace
from pathlib import Path
from typing import Any, Callable, Iterator, Mapping
from urllib.parse import quote

import pytest

from core_runtime.authority.v4 import AuthorityStore
from core_runtime.bootstrap import profile_capture
from core_runtime.bootstrap.production_v4 import capture_production_dispatch
from core_runtime.bootstrap.profile_capture import (
    capture_default_profile,
    prepare_default_profile_confirmation,
)
from core_runtime.global_contracts.http_contract_dispatch import (
    HTTPContractBinding as FrontendContractBinding,
    HTTPContractTarget as FrontendContractTarget,
)
from core_runtime.native_generation_budget import NativeGenerationBudgetTemplate
from ecosystem.defaultspack.defaultspack.frontend_contract_loader import (
    load_frontend_contract_bindings,
)
from ecosystem.defaultspack.defaultspack.http_contract_composition import (
    defaultspack_capability_binding,
    defaultspack_capability_snapshot,
    defaultspack_capability_snapshot_mapping,
)
from ecosystem.defaultspack.defaultspack.http_surface_presentation import (
    DefaultspackHTTPPresentation,
)
from ecosystem.defaultspack.defaultspack.runtime_composition import (
    defaultspack_activation_snapshot_loader,
    defaultspack_runtime_capture_inputs,
)
from ecosystem.defaultspack.domain.runtime_surface_v4 import (
    create_runtime_surface_services,
)
from core_runtime.pack_api_server import PackAPIServer
from core_runtime.panel_auth import PanelAuthManager
from core_runtime.ui_model_state_native_v4 import NativeUiModelStateRequest
from core_runtime.ui_preferences_native_v4 import (
    NativeUiPreferencesFailure,
    NativeUiPreferencesPublicationUnconfirmed,
    NativeUiPreferencesRequest,
    NativeUiPreferencesTransport,
    NativeUiPreferencesUnsupported,
    current_ui_preferences_http_scope,
    publication_possible as ui_preferences_publication_possible,
)
from ecosystem.defaultspack.domain.runtime_v4 import (
    ActivationStore,
    ArtifactVerificationTimeout,
    BundledCatalog,
)
from ecosystem.rumi_shell_policy_pack.runtime import policy as shell_policy
from tests.conformance_support.command_protocol_activation import (
    COMMAND_PROTOCOL_HTTP_CASES,
    file_snapshot,
)
from tobkiri_host.backends import (
    REQUIRED_PRODUCTION_GATES,
    BackendRegistry,
    BackendStatus,
)
from tobkiri_host.broker import RequestEnvelope
from tobkiri_host.effects import ProviderOutcome
from tobkiri_host.errors import (
    AmbiguousEffectError,
    AuthorizationError,
    BackendUnavailableError,
)
from tobkiri_host.models import (
    ExecutionKind,
    InvocationFrame,
    OpaqueAuthorityRef,
    RuntimeEvidence,
)
from tobkiri_protocol.canonical import canonical_digest
from tests.conformance_support.host_contract import host_contract


pytestmark = pytest.mark.contract


RUNTIME_ROOT = Path(__file__).resolve().parents[1]
FRONTEND_MUTATION_TIMEOUT_SECONDS = 10
EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS = 30
SAVED_TURN_HTTP_TIMEOUT_SECONDS = 60
BUNDLE_ROOT = RUNTIME_ROOT / "ecosystem" / "defaultspack" / "v4"
MAP_PATH = (
    RUNTIME_ROOT / "ecosystem" / "defaultspack" / "defaultspack" / "frontend_contract_map.v4.json"
)


class _ShellPolicyPackVmBackend:
    """Test supervisor for the one production-admitted shell policy PackVM ABI.

    The test owns the supervisor transport only.  It still asks production
    capture to bind the sealed artifact and target-domain resolvers, then
    calls the staged shell-policy entrypoint with the exact catalog operation.
    That makes a nested terminal prepare prove the actual PackVM policy edge
    without adding a product fallback for non-macOS test runs.
    """

    _PACK_ID = "rumi_shell_policy_pack"
    _FUNCTION_ID = "rumi_shell_policy_pack.shell-policy.inspect"
    _CONTRACT_ID = "tobkiri.service.shell.inspect.v1"
    _OPERATION_ID = "rumi_shell_policy_pack.shell-inspect"
    _execute_abi = staticmethod(shell_policy.tobkiri_packvm_invoke)

    def __init__(self) -> None:
        self.status = BackendStatus(
            backend_id="tobkiri.python-pack-v4",
            execution_kind=ExecutionKind.PACK_VM,
            platform="any",
            backend_digest=canonical_digest({"backend": "test-shell-policy-packvm", "abi": 1}),
            production_enabled=True,
            conformance_only=False,
            satisfied_gates=REQUIRED_PRODUCTION_GATES,
        )
        self._artifact_resolver = None
        self._target_domain_resolver = None
        self._target_domain_id: str | None = None
        self._saved_callback = None
        self._saved_preflight = None

    def bind_saved_capability_bridge(self, callback, preflight) -> None:
        """Accept capture wiring without widening this adapter's supported ABI."""
        assert self._saved_callback is None and self._saved_preflight is None
        assert callable(callback) and callable(preflight)
        self._saved_callback = callback
        self._saved_preflight = preflight

    def supports(self, binding: object) -> bool:
        """Admit only the exact shell-policy Function pinned by the Plan."""

        artifact = getattr(binding, "artifact", None)
        function = getattr(binding, "function", None)
        operation = getattr(binding, "operation", None)
        return bool(
            getattr(artifact, "pack_id", None) == self._PACK_ID
            and getattr(function, "function_id", None) == self._FUNCTION_ID
            and getattr(operation, "contract_id", None) == self._CONTRACT_ID
            and getattr(operation, "operation_id", None) == self._OPERATION_ID
        )

    def bind_artifact_resolver(self, resolver: object) -> None:
        """Accept the production-captured resolver exactly once."""

        assert self._artifact_resolver is None
        assert callable(resolver)
        self._artifact_resolver = resolver

    def bind_target_domain_resolver(self, resolver: object) -> None:
        """Accept the production authority domain resolver exactly once."""

        assert self._target_domain_resolver is None
        assert callable(resolver)
        self._target_domain_resolver = resolver

    def materialize(self, binding: object, reservation_id: str) -> RuntimeEvidence:
        """Materialize the verified policy artifact in its exact Host domain."""

        if not reservation_id or not self.supports(binding):
            raise BackendUnavailableError("test PackVM binding is unavailable")
        if self._artifact_resolver is None or self._target_domain_resolver is None:
            raise BackendUnavailableError("test PackVM capture is unavailable")
        artifact = self._artifact_resolver(binding)
        implementation_digest = getattr(
            getattr(binding, "function", None), "implementation_digest", None
        )
        if (
            getattr(artifact, "artifact_digest", None)
            != getattr(getattr(binding, "artifact", None), "digest", None)
            or getattr(artifact, "implementation_digest", None) != implementation_digest
        ):
            raise BackendUnavailableError("test PackVM artifact changed")
        domain_id = self._target_domain_resolver(binding)
        if not isinstance(domain_id, str) or not domain_id:
            raise BackendUnavailableError("test PackVM domain is unavailable")
        self._target_domain_id = domain_id
        return RuntimeEvidence(
            domain_ref=OpaqueAuthorityRef(domain_id),
            executable_digest=str(implementation_digest),
            backend_digest=self.status.backend_digest,
            authenticated_channel=True,
            nonce_fresh=True,
        )

    def invoke(self, request: object) -> ProviderOutcome:
        """Execute just the real sealed shell-policy ABI over this test transport."""

        if (
            not isinstance(request, RequestEnvelope)
            or request.target_domain.value != self._target_domain_id
            or request.contract_id != self._CONTRACT_ID
            or request.operation_id != self._OPERATION_ID
        ):
            raise BackendUnavailableError("test PackVM envelope is invalid")
        return ProviderOutcome(
            self._execute_abi(
                request.operation_id,
                dict(request.payload),
            )
        )

    def cancel(self, request_id: str) -> None:
        """Accept the Broker's authenticated cancellation identity."""

        if not request_id:
            raise BackendUnavailableError("test PackVM cancellation is invalid")

    def terminate(self, domain_id: str) -> None:
        """Fence only the domain that production capture issued to this backend."""

        if domain_id != self._target_domain_id:
            raise BackendUnavailableError("test PackVM domain is invalid")


class _PresentationPackVmBackend(_ShellPolicyPackVmBackend):
    """Test transport for the exact application-owned presentation ABI."""

    from ecosystem.defaultspack.runtime.application_presentation import (
        tobkiri_packvm_invoke as _presentation_abi,
    )

    _PACK_ID = "defaultspack"
    _FUNCTION_ID = "defaultspack.application-presentation"
    _CONTRACT_ID = "tobkiri.resource.application.presentation.v1"
    _OPERATION_ID = "defaultspack.presentation.read"
    _execute_abi = staticmethod(_presentation_abi)


class _PresentationWasmTestTransport(_PresentationPackVmBackend):
    """Render with Wasm behind the test-provided PackVM transport."""

    def __init__(self, component_path: Path) -> None:
        super().__init__()
        self._component_bytes = component_path.read_bytes()
        self._component_digest = "sha256:" + hashlib.sha256(
            self._component_bytes
        ).hexdigest()

    def _execute_abi(self, operation_id: str, payload: dict) -> dict:
        from tobkiri_host.wasm_component import PureComponent

        rendered = PureComponent(self._component_bytes, self._component_digest).invoke(
            operation_id, payload, memory_bytes=64 * 1024 * 1024,
        )
        assert rendered == super()._execute_abi(operation_id, payload)
        return rendered


class _SavedPackVmBackend(_ShellPolicyPackVmBackend):
    """Explicit guest adapter; Host callbacks and conversation owner stay real."""

    _PACK_ID = "tobkiri_conversation_orchestration_pack"
    _FUNCTION_ID = "tobkiri_conversation_orchestration_pack.saved"
    _CONTRACT_ID = "conversation.saved-turn.v1"
    _OPERATION_ID = "saved_complete"

    def invoke(self, request: object) -> ProviderOutcome:
        """Use the real saved chain, including owner-projected optional context."""
        return _SavedToolPackVmBackend.invoke(self, request)


class _SavedToolPackVmBackend(_SavedPackVmBackend):
    """Use the real saved ledgers; replace only the sandbox process transport."""

    def invoke(self, request: object) -> ProviderOutcome:
        from ecosystem.tobkiri_conversation_orchestration_pack.runtime import saved_conversation
        from tobkiri_host.continuation_chain import ChainIdentity, ContinuationChains
        from tobkiri_host.saved_guest_dispatch import SavedGuestTurns, INVOKE_RESULT
        from tobkiri_host.saved_host_exchange import SavedHostExchange
        from tobkiri_protocol.saved_conversation import MAX_SAVED_TURN_LIFETIME_SECONDS

        assert isinstance(request, RequestEnvelope)
        assert request.target_domain.value == self._target_domain_id
        assert (request.contract_id, request.operation_id) == (
            self._CONTRACT_ID,
            self._OPERATION_ID,
        )
        from tobkiri_host.operation_cancellation import (
            _active_nested_cancellation_proof,
        )

        proof = _active_nested_cancellation_proof.get()
        assert proof is not None and proof.matches_invocation(
            request, proof._owner_principal, proof._owner_session
        )
        self._saved_preflight(request, proof)
        payload = {"request": dict(request.payload["request"])}
        request_id, domain = request.context.request_id, request.target_domain.value
        binding = canonical_digest(
            {
                "request_id": request_id,
                "domain": domain,
                "principal": request.target_principal.value,
            }
        )
        transport = {
            "request_id": request_id,
            "target_domain": domain,
            "guest_artifact_identity": request.target_principal.value,
            "request_digest": request.request_digest,
            "deadline_monotonic": str(request.deadline_monotonic),
            "payload": payload,
        }
        host = SavedHostExchange(
            ChainIdentity(
                domain,
                request_id,
                binding,
                min(
                    request.deadline_monotonic,
                    time.monotonic() + MAX_SAVED_TURN_LIFETIME_SECONDS,
                ),
            ),
            request_digest=transport["request_digest"],
            artifact_identity=transport["guest_artifact_identity"],
            deadline_text=transport["deadline_monotonic"],
            chains=ContinuationChains(
                max_hops=20,
                max_lifetime=MAX_SAVED_TURN_LIFETIME_SECONDS,
            ),
            request=payload["request"],
        )
        guest = SavedGuestTurns()

        def execute(_transport, arguments, _deadline, guard):
            guard()
            outcome = saved_conversation.tobkiri_packvm_invoke("saved_complete", arguments)
            if outcome.get("kind") == "tobkiri.packvm.continuation.intent.v2":
                return outcome
            return {"kind": INVOKE_RESULT, "outcome": outcome}

        pending = guest.begin(transport, binding, execute)
        for _ in range(host.maximum_hops):
            if pending.get("state") != "pending":
                break
            frame = host.accept(pending["host_bridge_request"])
            result = self._saved_callback(request, host.callback_frame(frame), proof)
            pending = guest.resume(domain, request_id, host.result(result), execute)
        assert pending.get("state") != "pending"
        host.finish(pending["outcome"])
        return ProviderOutcome(pending["outcome"])


def _resume_until_terminal(
    post: Callable[[str, dict], tuple[int, dict]], path: str, body: dict,
) -> dict:
    """Observe one approved effect without preparing or executing another one."""
    deadline = time.monotonic() + EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
    while True:
        status, result = post(path, body)
        assert status == 200, result
        state = result["data"]["state"]
        if state not in {"claimed", "dispatched"}:
            return result
        assert time.monotonic() < deadline, result
        # Resume crosses the effect boundary once. Status observes its receipt;
        # a dispatched resume is deliberately fenced against a second effect.
        body = {**body, "phase": "status"}
        time.sleep(0.02)


def _contract(method: str, target: str) -> str:
    return "/api/contracts/defaultspack/" + quote(f"{method.upper()} {target}", safe="")


def _request(
    server: PackAPIServer,
    method: str,
    path: str,
    *,
    body: object | None = None,
    headers: Mapping[str, str] | None = None,
    timeout_seconds: float = EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
) -> tuple[int, dict[str, object], list[tuple[str, str]]]:
    # Bound real-server integration calls without imposing a product deadline
    # on synchronous integrity validation and runtime recapture.
    connection = http.client.HTTPConnection(
        "127.0.0.1",
        server.port,
        timeout=timeout_seconds,
    )
    encoded = None if body is None else json.dumps(body).encode("utf-8")
    request_headers = dict(headers or {})
    if encoded is not None:
        request_headers.setdefault("Content-Type", "application/json")
    try:
        connection.request(method, path, body=encoded, headers=request_headers)
        response = connection.getresponse()
        payload = json.loads(response.read().decode("utf-8"))
        response_headers = response.getheaders()
        return response.status, payload, response_headers
    finally:
        connection.close()


def _bootstrap_code_after_refresh(server: PackAPIServer) -> str:
    # Recovery now answers before recapture completes. Preserve the former
    # two-request maximum total budget, without increasing socket timeouts.
    deadline = time.monotonic() + 2 * EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
    rejected = 0
    while time.monotonic() < deadline:
        status, bootstrap, _headers = _request(
            server,
            "POST",
            "/api/panel/auth/bootstrap",
            body={},
            headers={"X-Rumi-Desktop-Bootstrap": "desktop-bootstrap"},
            timeout_seconds=min(
                EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
                max(0.1, deadline - time.monotonic()),
            ),
        )
        if status == 200:
            return str(bootstrap["data"]["code"])
        if status == 401 and bootstrap["error"] == "Unauthorized":
            rejected += 1
            assert rejected < 2, bootstrap
        else:
            assert status == 503 and bootstrap["error"] == "Panel recovery in progress", bootstrap
        time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
    raise AssertionError("Panel bootstrap remained unauthorized after Host refresh")


def _authenticate(server: PackAPIServer) -> tuple[str, str, str]:
    origin = f"http://127.0.0.1:{server.port}"
    code = _bootstrap_code_after_refresh(server)
    status, exchange, headers = _request(
        server,
        "POST",
        "/api/panel/auth/exchange",
        body={"code": code},
        headers={"Origin": origin},
    )
    assert status == 200
    cookie = next(value for key, value in headers if key.lower() == "set-cookie")
    return cookie.split(";", 1)[0], str(exchange["data"]["csrf_token"]), origin


def _publish_native_runtime_fixture(monkeypatch: pytest.MonkeyPatch) -> None:
    """Publish a runtime instance for the test's explicitly injected IPC callbacks."""
    from core_runtime import native_provider_prepare_ipc as ipc

    monkeypatch.setenv("TOBKIRI_NATIVE_PROVIDER_PREPARE_SOCKET", "/fixture/launcher.sock")
    monkeypatch.setattr(ipc, "_capture_launcher", lambda: None)


def _captured_production_server(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    packvm_backends: BackendRegistry | None = None,
    packvm_disabled: bool = False,
    existing_activation: bool = False,
    credential_store_factory=None,
    native_provider_prepare_planner=None,
    generation_budget_template: NativeGenerationBudgetTemplate | None = None,
    authority_approval_window_open: (
        Callable[[str], Mapping[str, object]] | None
    ) = None,
    capture_native_ui_preferences: NativeUiPreferencesTransport | None = None,
    capture_native_ui_model_state: (
        Callable[[NativeUiModelStateRequest], Mapping[str, Any]] | None
    ) = None,
) -> Iterator[tuple[PackAPIServer, object, AuthorityStore]]:
    """Start a production capture with optional guest and native transport ports."""

    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    monkeypatch.setenv("RUMI_USER_DATA", str(user_data))
    active = (
        profile_capture.capture_active_profile()
        if existing_activation
        else capture_default_profile(
            confirmation=prepare_default_profile_confirmation(),
        )
    )
    contract_path = user_data / "host_contract.json"
    contract_path.write_text(
        json.dumps(
            host_contract(
                profile_id=str(active.resolved.profile["profile_id"]),
                profile_revision=str(active.resolved.plan["profile_revision"]),
                activation_id=str(active.activation["activation_id"]),
                plan_digest=str(active.resolved.plan["plan_digest"]),
                values={"panel_bootstrap_secret": "desktop-bootstrap"},
            )
        ),
        encoding="utf-8",
    )
    contract_path.chmod(0o600)
    monkeypatch.setenv("TOBKIRI_HOST_CONTRACT_PATH", str(contract_path))
    authority = AuthorityStore(user_data / "authority" / "v4.sqlite3")
    from tests.conformance_support.packaged_profile import packaged_profile_bundle_root

    bundle_root = packaged_profile_bundle_root()

    def runtime_capture_inputs(current: object | None = None):
        """Bind refreshes to this test's explicit packaged Profile bundle."""

        inputs = replace(
            defaultspack_runtime_capture_inputs(current, packvm_disabled=packvm_disabled),
            bundle_root=bundle_root,
            ecosystem_root=RUNTIME_ROOT / "ecosystem",
        )
        if authority_approval_window_open is not None:
            inputs = replace(
                inputs, authority_approval_window_open=authority_approval_window_open
            )
        return inputs

    catalog = BundledCatalog.load(bundle_root)
    bindings = load_frontend_contract_bindings(
        MAP_PATH,
        catalog.packs["runtime.tauri.application.default"],
    )
    composition = defaultspack_runtime_capture_inputs(active, packvm_disabled=packvm_disabled)
    if authority_approval_window_open is not None:
        composition = replace(
            composition, authority_approval_window_open=authority_approval_window_open
        )
    panel_auth = PanelAuthManager(bootstrap_secret="desktop-bootstrap")
    session = capture_production_dispatch(
        active,
        bundle_root=bundle_root,
        ecosystem_root=RUNTIME_ROOT / "ecosystem",
        authority_store=authority,
        backends=packvm_backends,
        credential_store_factory=credential_store_factory,
        native_provider_prepare_planner=native_provider_prepare_planner,
        generation_budget_template=generation_budget_template,
        http_contract_bindings=bindings,
        activation_snapshot_loader=defaultspack_activation_snapshot_loader,
        runtime_surface_factory=create_runtime_surface_services,
        capability_binding_snapshot_factory=defaultspack_capability_snapshot_mapping,
        capability_binding_selector=defaultspack_capability_binding,
        acceptance_receipts=composition.acceptance_receipts,
        chat_continuation_approve=composition.chat_continuation_approve,
        chat_continuation_resume=composition.chat_continuation_resume,
        authority_approval_window_open=composition.authority_approval_window_open,
        panel_auth_manager=panel_auth,
        model_search=composition.model_search,
        capture_native_ui_preferences=capture_native_ui_preferences,
        capture_native_ui_model_state=capture_native_ui_model_state,
    )
    server = PackAPIServer(
        port=0,
        panel_auth_manager=panel_auth,
        dispatch_session=session,
        contract_bindings=bindings,
        runtime_capture_factory=runtime_capture_inputs,
        capability_snapshot_factory=defaultspack_capability_snapshot,
        application_presentation=DefaultspackHTTPPresentation(),
        packvm_disabled=packvm_disabled,
    )

    def publish_current_host_contract() -> None:
        """Model the Launcher writer at an explicit runtime refresh boundary."""

        current = profile_capture.capture_active_profile()
        contract_path.write_text(
            json.dumps(
                host_contract(
                    profile_id=str(current.resolved.profile["profile_id"]),
                    profile_revision=str(current.resolved.plan["profile_revision"]),
                    activation_id=str(current.activation["activation_id"]),
                    plan_digest=str(current.resolved.plan["plan_digest"]),
                    values={"panel_bootstrap_secret": "desktop-bootstrap"},
                )
            ),
            encoding="utf-8",
        )
        contract_path.chmod(0o600)

    original_refresh = server._refresh_runtime_capture

    def refresh(session: object | None = None) -> None:
        publish_current_host_contract()
        original_refresh(
            session,  # type: ignore[arg-type]
            lifecycle_generation=server._lifecycle_generation,
        )

    monkeypatch.setattr(server, "_refresh_runtime_capture", refresh)
    server.start()
    try:
        yield server, session, authority
    finally:
        server.stop()
        session.broker.close()
        authority.close()


@pytest.fixture
def production_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, request: pytest.FixtureRequest,
):
    """Capture the unmodified production HTTP server fixture."""

    from tobkiri_host.credential_store import host_credential_store_factory

    yield from _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_disabled=getattr(request, "param", False),
        credential_store_factory=host_credential_store_factory,
    )


@pytest.fixture
def host_credential_production_server(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
):
    """Capture production HTTP with its normal temporary Host credential store."""
    from tobkiri_host.credential_store import host_credential_store_factory

    yield from _captured_production_server(
        tmp_path,
        monkeypatch,
        credential_store_factory=host_credential_store_factory,
    )


@pytest.fixture(params=("python", "wasm", "native"))
def command_vertical_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, request: pytest.FixtureRequest,
):
    """Keep the signed policy edge while replaying either implementation."""

    backend = None if request.param == "native" else _ShellPolicyPackVmBackend()
    wasm_calls: list[str] = []
    native_callers: dict[str, str] = {}
    if request.param == "wasm":
        from tobkiri_host.wasm_component import PureComponent

        path = os.environ.get("TOBKIRI_TEST_SHELL_POLICY_WASM")
        if not path:
            pytest.skip("set TOBKIRI_TEST_SHELL_POLICY_WASM to the built guest")
        binary = Path(path).read_bytes()
        digest = "sha256:" + hashlib.sha256(binary).hexdigest()

        def execute_wasm(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
            actual = PureComponent(binary, digest).invoke(
                operation, payload, memory_bytes=64 * 1024 * 1024,
            )
            assert actual == shell_policy.tobkiri_packvm_invoke(operation, payload)
            wasm_calls.append(operation)
            return actual

        monkeypatch.setattr(backend, "_execute_abi", execute_wasm)
    elif request.param == "native":
        from core_runtime import native_provider_prepare_ipc as ipc

        typed_guest = os.environ.get("TOBKIRI_TEST_SHELL_POLICY_REGISTRY_WASM")
        execute = None
        if typed_guest:
            execute = _typed_shell_policy_fixture(Path(typed_guest))

        def classify(request: ipc.NativeShellPolicyRequest) -> dict[str, Any]:
            request.assert_current()
            context = request.context
            caller = context.caller_principal.value
            assert caller and context.target_domain_id
            assert native_callers.setdefault(caller, context.target_domain_id) == (
                context.target_domain_id
            )
            payload = dict(request.input)
            expected = shell_policy.tobkiri_packvm_invoke(
                _ShellPolicyPackVmBackend._OPERATION_ID, payload,
            )
            result = execute(payload) if execute is not None else expected
            assert result == expected
            request.assert_current()
            return result

        _publish_native_runtime_fixture(monkeypatch)
        monkeypatch.setattr(
            ipc, "capture_launcher_shell_policy", lambda: ("sha256:" + "b" * 64, classify),
        )
    yield from _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((backend,)) if backend is not None else None,
        packvm_disabled=request.param == "native",
    )
    if request.param == "wasm":
        assert len(wasm_calls) >= 2
    elif request.param == "native":
        assert len(native_callers) == len(set(native_callers.values())) == 2


def _typed_shell_policy_fixture(
    path: Path,
) -> Callable[[dict[str, Any]], dict[str, Any]]:
    """Run the staged classifier for the simulated Launcher transport."""
    from wasmtime import Config, Engine, Store
    from wasmtime.component import Component, Linker
    from tobkiri_protocol.canonical import canonical_json

    cfg = Config()
    cfg.target = "pulley64"
    cfg.consume_fuel = True
    engine = Engine(cfg)
    guest = Component(engine, path.read_bytes())
    assert set(guest.type.imports(engine)) == {"tobkiri:core/types@1.2.0"}
    index = guest.get_export_index("local:shell-policy/data@1.0.0")
    assert index is not None
    classify = guest.get_export_index("classify", index)
    assert classify is not None

    def run(payload: dict[str, Any]) -> dict[str, Any]:
        store = Store(engine)
        store.set_limits(memory_size=32 * 1024 * 1024, memories=1, table_elements=10_000)
        store.set_fuel(500_000_000)
        instance = Linker(engine).instantiate(store, guest)
        function = instance.get_func(store, classify)
        assert function is not None
        output = function(store, canonical_json(payload).decode())
        function.post_return(store)
        assert isinstance(output, str)
        result = json.loads(output)
        assert isinstance(result, dict)
        assert output.encode() == canonical_json(result)
        return result

    return run


@pytest.fixture
def settings_vertical_server(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    request: pytest.FixtureRequest,
) -> Iterator[tuple[PackAPIServer, object, AuthorityStore]]:
    """Keep production Broker checks with a test-provided presentation transport."""
    from tobkiri_host.credential_store import host_credential_store_factory

    if getattr(request, "param", "packvm") == "wasm":
        component = os.environ.get("TOBKIRI_TEST_APPLICATION_PRESENTATION_WASM")
        if not component:
            pytest.skip("set TOBKIRI_TEST_APPLICATION_PRESENTATION_WASM to the built guest")
        backend = _PresentationWasmTestTransport(Path(component))
    else:
        backend = _PresentationPackVmBackend()
    yield from _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((backend,)),
        credential_store_factory=host_credential_store_factory,
    )


def test_chat_approval_continuation_uses_captured_host_provider_once(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Real HTTP/Broker/provider; narrow legacy callbacks are deterministic doubles."""

    from ecosystem.defaultspack.domain.safety import chat_continuation

    server, _session, _authority = production_server
    resumed: list[tuple[Mapping[str, object], str, str]] = []

    def approve(request_id, conversation_id, _operator, turn_id):
        return {
            "request_id": request_id,
            "approved": True,
            "status": "approved",
            "token": "host-only-token",
            "expires_at": int(time.time()) + 60,
            "binding": {
                "request_id": request_id,
                "conversation_id": conversation_id,
                "turn_id": turn_id,
                "operation": "computer.click",
                "args_hash": "b" * 64,
                "tool_name": "computer_use",
                "tool_call_id": "call-1",
                "profile_id": "defaults",
            },
        }

    def resume(binding, token, conversation_id, _run_function):
        resumed.append((binding, token, conversation_id))
        return {
            "resumed": True,
            "terminal_event": "tool_call_completed",
            "tool": "computer_use",
        }

    monkeypatch.setattr(chat_continuation, "approve_continuation", approve)
    monkeypatch.setattr(chat_continuation, "resume_continuation", resume)
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(path, body):
        return _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )

    status, approved, _ = post(
        "/api/chat/approval/approve",
        {
            "request_id": "apr-1",
            "conversation_id": "conversation-1",
            "turn_id": "turn-1",
            "ui_operator": {"signed": True},
        },
    )
    assert status == 200, approved
    decision = approved["data"]
    assert decision["resume_id"].startswith("host_resume_")
    assert "token" not in decision
    assert decision["turn_id"] == "turn-1"
    assert decision["operation_id"] == "turn-1"
    assert decision["terminal"] is None

    status, completed, _ = post(
        "/api/chat/approval/resume",
        {
            "request_id": "apr-1",
            "conversation_id": "conversation-1",
            "turn_id": "turn-1",
            "resume_id": decision["resume_id"],
        },
    )
    assert status == 200, completed
    assert completed["data"]["resumed"] is True
    assert completed["data"]["turn_id"] == "turn-1"
    assert completed["data"]["terminal"]["status"] == "completed"
    assert resumed[0][1:] == ("host-only-token", "conversation-1")

    reused_status, _, _ = post(
        "/api/chat/approval/resume",
        {
            "request_id": "apr-1",
            "conversation_id": "conversation-1",
            "turn_id": "turn-1",
            "resume_id": decision["resume_id"],
        },
    )
    assert reused_status in {403, 409, 503}

    foreign_status, _, _ = post(
        "/api/chat/approval/resume",
        {
            "request_id": "apr-1",
            "conversation_id": "conversation-1",
            "turn_id": "foreign-turn",
            "resume_id": decision["resume_id"],
        },
    )
    assert foreign_status in {403, 409, 503}

    forged_status, _, _ = post(
        "/api/chat/approval/approve",
        {
            "request_id": "apr-2",
            "conversation_id": "conversation-1",
            "turn_id": "turn-1",
            "ui_operator": {"signed": True},
            "approval_token": "forged",
        },
    )
    assert forged_status == 400

    missing_turn_status, _, _ = post(
        "/api/chat/approval/approve",
        {
            "request_id": "apr-2",
            "conversation_id": "conversation-1",
            "ui_operator": {"signed": True},
        },
    )
    assert missing_turn_status == 400


def test_authority_approval_window_map_route_and_profile_edge_are_exact() -> None:
    """The Launcher window request is bound to one signed provider identity."""

    frontend = json.loads(MAP_PATH.read_text(encoding="utf-8"))
    routes = {(item["method"], item["path"]): item for item in frontend["routes"]}
    assert routes[("POST", "/api/authority/approval-window")] == {
        "method": "POST",
        "path": "/api/authority/approval-window",
        "presentation": "broker_result",
        "targets": [
            {
                "contribution_id": "defaults.authority.approval-window",
                "contract_id": "tobkiri.action.authority.approval-window.v1",
                "operation_id": "authority_approval.open",
                "provider_id": (
                    "rumi_host_authority_bridge_pack"
                    ".host-authority.approval-window"
                ),
                "function_id": (
                    "rumi_host_authority_bridge_pack"
                    ".host-authority.approval-window"
                ),
                "allowed_payload_keys": ["request_id"],
            }
        ],
    }

    intent = json.loads(
        (
            RUNTIME_ROOT / "ecosystem/defaultspack/v4/defaults.profile.intent.v1.json"
        ).read_text(encoding="utf-8")
    )
    matches = [
        edge
        for edge in intent["requested_edges"]
        if edge["caller_function_id"] == "shell.tauri.default"
        and edge["target_provider_id"]
        == "rumi_host_authority_bridge_pack.host-authority.approval-window"
        and edge["contract_id"] == "tobkiri.action.authority.approval-window.v1"
        and edge["operation_id"] == "authority_approval.open"
    ]
    assert len(matches) == 1
    assert matches[0]["authority_mode"] == "profile_grant"


def test_authority_approval_window_opens_through_captured_host_provider(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Real HTTP/Broker/provider; the viewer broker client is a double."""

    from ecosystem.defaultspack.domain.host_bridge.viewer_broker_client import (
        ViewerBrokerClient,
    )

    server, _session, _authority = production_server
    opened: list[str] = []

    monkeypatch.setattr(ViewerBrokerClient, "available", lambda _self: True)

    def fake_open(self: ViewerBrokerClient, request_id: str) -> dict[str, object]:
        opened.append(str(request_id))
        return {"ok": True, "request_id": request_id}

    monkeypatch.setattr(
        ViewerBrokerClient, "open_authority_approval_window", fake_open
    )

    unauthenticated, _payload, _headers = _request(
        server,
        "POST",
        _contract("POST", "/api/authority/approval-window"),
        body={"request_id": "req-1"},
    )
    assert unauthenticated == 401
    assert opened == []

    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(body):
        return _request(
            server,
            "POST",
            _contract("POST", "/api/authority/approval-window"),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )

    status, result, _ = post({"request_id": "req-1"})
    assert status == 200, result
    assert result["data"] == {"opened": True, "request_id": "req-1"}
    assert opened == ["req-1"]

    invalid_status, _, _ = post({"request_id": "bad id!"})
    assert invalid_status in {400, 403, 503}
    assert opened == ["req-1"]

    forged_status, _, _ = post(
        {"request_id": "req-2", "approval_token": "forged"}
    )
    assert forged_status == 400
    assert opened == ["req-1"]

    unknown_field_status, _, _ = post({"request_id": "req-2", "ui_operator": {}})
    assert unknown_field_status == 400
    assert opened == ["req-1"]


def test_authority_approval_window_fails_closed_without_broker(
    production_server,
) -> None:
    """Without a viewer broker connection the route degrades, never opens."""

    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    status, result, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/authority/approval-window"),
        body={"request_id": "req-1"},
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status in {403, 503}
    assert result["success"] is False


def test_authority_approval_window_session_presents_the_verified_owner(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The Launcher approval window joins the request's presentation owner.

    The packaged shell app and the Launcher approval window are separate
    webview surfaces with separate cookie stores, so the window's one-time
    ``?code=`` exchange mints a fresh panel session whose journal differs
    from the session that prepared the request.  While the verified
    presentation owner invokes ``authority_approval.open``, the Host records
    a request-scoped presenter grant; only the exchange carrying that exact
    ``request_id`` inherits the owner journal and can pass
    ``_validate_interactive_presentation_context``.  Foreign sessions,
    ungranted exchanges, and forged request ids stay denied.
    """

    from core_runtime.authority.ui_operator import sign_ui_operator
    from ecosystem.defaultspack.domain.host_bridge.viewer_broker_client import (
        ViewerBrokerClient,
    )

    server, _session, _authority = production_server
    opened: list[str] = []
    monkeypatch.setattr(ViewerBrokerClient, "available", lambda _self: True)

    def fake_open(self: ViewerBrokerClient, request_id: str) -> dict[str, object]:
        opened.append(str(request_id))
        return {"ok": True, "request_id": request_id}

    monkeypatch.setattr(
        ViewerBrokerClient, "open_authority_approval_window", fake_open
    )

    cookie, csrf, origin = _authenticate(server)
    shell_headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(
        path: str,
        body: Mapping[str, object],
        *,
        headers: Mapping[str, str] = shell_headers,
    ) -> tuple[int, dict[str, object]]:
        status, payload, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, payload

    def prepare_effect(connection_name: str) -> dict[str, object]:
        status, prepared = post(
            "/api/ai/provider-key",
            {
                "phase": "prepare",
                "effect_kind": "provider_configure",
                "correlation_id": str(uuid.uuid4()),
                "request": {
                    "connection_name": connection_name,
                    "protocol": "openai-compatible",
                    "endpoint": "https://provider.example/v1",
                    "key_value": "approval-window-secret",
                },
            },
        )
        assert status == 200, prepared
        return prepared["data"]

    def presenter_session(request_id: str) -> tuple[str, str]:
        """Mint the dedicated approval window's one-time-code session.

        Mirrors the Launcher flow: the bootstrap code is requested for the
        exact request so it binds that request's pending presenter grant,
        then the mounted window exchange presents the same request id.
        """

        status, bootstrap, _ = _request(
            server,
            "POST",
            "/api/panel/auth/bootstrap",
            body={"request_id": request_id},
            headers={"X-Rumi-Desktop-Bootstrap": "desktop-bootstrap"},
        )
        assert status == 200, bootstrap
        status, exchange, exchange_headers = _request(
            server,
            "POST",
            "/api/panel/auth/exchange",
            body={
                "code": bootstrap["data"]["code"],
                "request_id": request_id,
            },
            headers={"Origin": origin},
        )
        assert status == 200, exchange
        window_cookie = next(
            value
            for key, value in exchange_headers
            if key.lower() == "set-cookie"
        ).split(";", 1)[0]
        return window_cookie, str(exchange["data"]["csrf_token"])

    effect = prepare_effect("approval-window-owner")
    approval_id = str(effect["approval_request_id"])
    assert effect["state"] == "approval_pending"

    status, opened_result = post(
        "/api/authority/approval-window",
        {"request_id": approval_id},
    )
    assert status == 200, opened_result
    assert opened == [approval_id]

    window_cookie, window_csrf = presenter_session(approval_id)
    window_headers = {
        "Cookie": window_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": window_csrf,
    }
    binding = server.handler_class._current_panel_auth_binding()
    owner_session = server._panel_auth_manager.verify_session(
        cookie.split("=", 1)[1], binding
    )
    window_session = server._panel_auth_manager.verify_session(
        window_cookie.split("=", 1)[1], binding
    )
    assert owner_session is not None and window_session is not None
    assert window_session["session_id"] == owner_session["session_id"]

    status, approval = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_id},
        headers=window_headers,
    )
    assert status == 200, approval
    data = approval["data"]
    assert data["request_id"] == approval_id
    assert data["state"] == "pending"
    assert "approval-window-secret" not in json.dumps(approval)

    status, forged = post(
        "/api/interactive-approval/v1/get",
        {"request_id": "interactive-effect-" + "0" * 32},
        headers=window_headers,
    )
    assert status in {401, 403}, forged

    status, approved = post(
        "/api/interactive-approval/v1/approve",
        {
            "request_id": approval_id,
            "confirmation_text": "EXECUTE",
            "ui_operator": sign_ui_operator(
                approval_id,
                nonce="approval-window-approval",
                decision="approve",
                request_snapshot_digest=data["request_snapshot_digest"],
                typed_confirmation_digest=data["typed_confirmation_digest"],
            ),
        },
        headers=window_headers,
    )
    assert status == 200, approved

    status, resumed = post(
        "/api/ai/provider-key",
        {"phase": "resume", "effect_id": effect["effect_id"]},
    )
    assert status == 200, resumed
    assert resumed["data"]["state"] == "succeeded"

    # A second pending request stays unreachable for a window session whose
    # exchange was never granted by the verified owner, and for sessions that
    # merely know the request id.
    second = prepare_effect("approval-window-foreign")
    second_approval_id = str(second["approval_request_id"])
    foreign_cookie, foreign_csrf, _ = _authenticate(server)
    foreign_headers = {
        "Cookie": foreign_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": foreign_csrf,
    }
    status, foreign_opened = post(
        "/api/authority/approval-window",
        {"request_id": second_approval_id},
        headers=foreign_headers,
    )
    assert status == 200, foreign_opened
    assert opened[-1] == second_approval_id

    ungranted_cookie, ungranted_csrf = presenter_session(second_approval_id)
    ungranted_headers = {
        "Cookie": ungranted_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": ungranted_csrf,
    }
    ungranted_session = server._panel_auth_manager.verify_session(
        ungranted_cookie.split("=", 1)[1], binding
    )
    assert ungranted_session is not None
    assert ungranted_session["session_id"] != owner_session["session_id"]
    status, denied = post(
        "/api/interactive-approval/v1/get",
        {"request_id": second_approval_id},
        headers=ungranted_headers,
    )
    assert status in {401, 403}, denied
    status, denied = post(
        "/api/interactive-approval/v1/get",
        {"request_id": second_approval_id},
        headers=foreign_headers,
    )
    assert status in {401, 403}, denied

    # Once the owner opens the window for the second request its presenter
    # session may still only deny-or-approve that exact request once.
    status, opened_result = post(
        "/api/authority/approval-window",
        {"request_id": second_approval_id},
    )
    assert status == 200, opened_result
    second_cookie, second_csrf = presenter_session(second_approval_id)
    second_headers = {
        "Cookie": second_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": second_csrf,
    }
    status, second_view = post(
        "/api/interactive-approval/v1/get",
        {"request_id": second_approval_id},
        headers=second_headers,
    )
    assert status == 200, second_view
    second_data = second_view["data"]
    status, denied_decision = post(
        "/api/interactive-approval/v1/deny",
        {
            "request_id": second_approval_id,
            "ui_operator": sign_ui_operator(
                second_approval_id,
                nonce="approval-window-denial",
                decision="deny",
                request_snapshot_digest=second_data["request_snapshot_digest"],
                typed_confirmation_digest=None,
            ),
        },
        headers=second_headers,
    )
    assert status == 200, denied_decision
    assert denied_decision["data"]["state"] == "denied"
    status, replayed = post(
        "/api/interactive-approval/v1/approve",
        {
            "request_id": second_approval_id,
            "confirmation_text": "EXECUTE",
            "ui_operator": sign_ui_operator(
                second_approval_id,
                nonce="approval-window-replay",
                decision="approve",
                request_snapshot_digest=second_data["request_snapshot_digest"],
                typed_confirmation_digest=second_data[
                    "typed_confirmation_digest"
                ],
            ),
        },
        headers=second_headers,
    )
    assert status in {401, 403, 409}, replayed


def test_authority_approval_window_grant_is_single_use_and_request_scoped(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The presenter grant is bound to one dedicated code and one request.

    Regression coverage for the insufficiently-bound approval presenter
    grant.  The window session must not reach a sibling approval owned by
    the same journal (A opened, B stays denied), an ordinary bootstrap code
    must never graft the owner journal by naming the request id, the grant
    must be consumed by the bound exchange, and the minted session must be
    refused for every non-approval operation.
    """

    from ecosystem.defaultspack.domain.host_bridge.viewer_broker_client import (
        ViewerBrokerClient,
    )

    server, _session, _authority = production_server
    opened: list[str] = []
    monkeypatch.setattr(ViewerBrokerClient, "available", lambda _self: True)

    def fake_open(self: ViewerBrokerClient, request_id: str) -> dict[str, object]:
        opened.append(str(request_id))
        return {"ok": True, "request_id": request_id}

    monkeypatch.setattr(
        ViewerBrokerClient, "open_authority_approval_window", fake_open
    )

    cookie, csrf, origin = _authenticate(server)
    shell_headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(
        path: str,
        body: Mapping[str, object],
        *,
        headers: Mapping[str, str] = shell_headers,
    ) -> tuple[int, dict[str, object]]:
        status, payload, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, payload

    def get(
        path: str,
        *,
        headers: Mapping[str, str] = shell_headers,
    ) -> tuple[int, dict[str, object]]:
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", path),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, payload

    def prepare_effect(connection_name: str) -> dict[str, object]:
        status, prepared = post(
            "/api/ai/provider-key",
            {
                "phase": "prepare",
                "effect_kind": "provider_configure",
                "correlation_id": str(uuid.uuid4()),
                "request": {
                    "connection_name": connection_name,
                    "protocol": "openai-compatible",
                    "endpoint": "https://provider.example/v1",
                    "key_value": "approval-window-secret",
                },
            },
        )
        assert status == 200, prepared
        return prepared["data"]

    def bootstrap_code(request_id: str | None) -> str:
        body = {} if request_id is None else {"request_id": request_id}
        status, bootstrap, _ = _request(
            server,
            "POST",
            "/api/panel/auth/bootstrap",
            body=body,
            headers={"X-Rumi-Desktop-Bootstrap": "desktop-bootstrap"},
        )
        assert status == 200, bootstrap
        return str(bootstrap["data"]["code"])

    def exchange_session(
        code: str,
        request_id: str | None,
        previous_cookie: str = "",
    ) -> tuple[str, str]:
        body = {"code": code}
        if request_id is not None:
            body["request_id"] = request_id
        request_headers = {"Origin": origin}
        if previous_cookie:
            request_headers["Cookie"] = previous_cookie
        status, exchange, exchange_headers = _request(
            server,
            "POST",
            "/api/panel/auth/exchange",
            body=body,
            headers=request_headers,
        )
        assert status == 200, exchange
        session_cookie = next(
            value
            for key, value in exchange_headers
            if key.lower() == "set-cookie"
        ).split(";", 1)[0]
        return session_cookie, str(exchange["data"]["csrf_token"])

    first = prepare_effect("presenter-scope-a")
    second = prepare_effect("presenter-scope-b")
    approval_a = str(first["approval_request_id"])
    approval_b = str(second["approval_request_id"])
    assert approval_a != approval_b

    # The verified owner opens only A's window; B's window is never opened.
    status, opened_result = post(
        "/api/authority/approval-window",
        {"request_id": approval_a},
    )
    assert status == 200, opened_result
    assert opened == [approval_a]

    window_cookie, window_csrf = exchange_session(
        bootstrap_code(approval_a), approval_a
    )
    window_headers = {
        "Cookie": window_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": window_csrf,
    }
    binding = server.handler_class._current_panel_auth_binding()
    owner_session = server._panel_auth_manager.verify_session(
        cookie.split("=", 1)[1], binding
    )
    window_session = server._panel_auth_manager.verify_session(
        window_cookie.split("=", 1)[1], binding
    )
    assert owner_session is not None and window_session is not None
    assert window_session["session_id"] == owner_session["session_id"]
    assert window_session["request_scope"] == approval_a
    assert owner_session["request_scope"] == ""

    status, view_a = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_a},
        headers=window_headers,
    )
    assert status == 200, view_a
    assert view_a["data"]["request_id"] == approval_a

    # Weakness 1: the same window session must not reach sibling request B
    # even though B shares the grafted owner journal.
    status, denied_b = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_b},
        headers=window_headers,
    )
    assert status == 403, denied_b

    # The Launcher reuses its approval webview. Opening B therefore navigates
    # with A's still-valid scoped cookie; the code-bearing mount must exchange
    # B's dedicated code instead of stripping it as if authentication were
    # already complete.
    status, opened_b = post(
        "/api/authority/approval-window",
        {"request_id": approval_b},
    )
    assert status == 200, opened_b
    assert opened == [approval_a, approval_b]
    code_b = bootstrap_code(approval_b)
    retarget = http.client.HTTPConnection(
        "127.0.0.1", server.port, timeout=10
    )
    retarget.request(
        "GET",
        f"/panel/?request_id={approval_b}&code={code_b}",
        headers={"Cookie": window_cookie},
    )
    retarget_response = retarget.getresponse()
    retarget_document = retarget_response.read().decode("utf-8")
    retarget.close()
    assert retarget_response.status == 200
    assert "/api/panel/auth/exchange" in retarget_document
    assert code_b not in retarget_document
    retarget_cookie, retarget_csrf = exchange_session(
        code_b, approval_b, window_cookie
    )
    retarget_headers = {
        "Cookie": retarget_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": retarget_csrf,
    }
    status, view_b = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_b},
        headers=retarget_headers,
    )
    assert status == 200, view_b
    assert view_b["data"]["request_id"] == approval_b
    status, denied_a = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_a},
        headers=retarget_headers,
    )
    assert status == 403, denied_a

    # The scope fences every normal-session operation as well: the approval
    # list projection, the window-open operation, and unrelated routes.
    status, denied_list = get(
        "/api/interactive-approval/v1/list",
        headers=window_headers,
    )
    assert status == 403, denied_list
    status, denied_open = post(
        "/api/authority/approval-window",
        {"request_id": approval_a},
        headers=window_headers,
    )
    assert denied_open["success"] is False
    assert status in {401, 403}, denied_open
    status, denied_normal, _ = _request(
        server,
        "GET",
        "/api/v4/profiles",
        headers={"Cookie": window_cookie, "Origin": origin},
    )
    assert status == 401, denied_normal
    # The scoped session still loads static shell mounts — they serve only
    # fixed assets and exercise no authority, so the approval window keeps
    # rendering its own surface.  This fixture binds the default mounts, so
    # /panel stands in for the production /approval mount.
    mount_connection = http.client.HTTPConnection(
        "127.0.0.1", server.port, timeout=10
    )
    mount_connection.request(
        "GET",
        "/panel/",
        headers={"Cookie": window_cookie, "Origin": origin},
    )
    mount_response = mount_connection.getresponse()
    mount_status = mount_response.status
    mount_response.read()
    mount_connection.close()
    assert mount_status == 200

    # Weakness 2: an ordinary bootstrap code that merely names the granted
    # request id at exchange must not graft the owner journal.
    foreign_cookie, foreign_csrf = exchange_session(
        bootstrap_code(None), approval_a
    )
    foreign_headers = {
        "Cookie": foreign_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": foreign_csrf,
    }
    foreign_session = server._panel_auth_manager.verify_session(
        foreign_cookie.split("=", 1)[1], binding
    )
    assert foreign_session is not None
    assert foreign_session["session_id"] != owner_session["session_id"]
    assert foreign_session["request_scope"] == ""
    status, denied_foreign = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_a},
        headers=foreign_headers,
    )
    assert status in {401, 403}, denied_foreign

    # Weakness 3: the grant is consumed by the bound exchange, so a second
    # presenter-named bootstrap only mints an ordinary code and session.
    replay_cookie, replay_csrf = exchange_session(
        bootstrap_code(approval_a), approval_a
    )
    replay_headers = {
        "Cookie": replay_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": replay_csrf,
    }
    replayed = server._panel_auth_manager.verify_session(
        replay_cookie.split("=", 1)[1], binding
    )
    assert replayed is not None
    assert replayed["session_id"] != owner_session["session_id"]
    status, denied_replay = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_a},
        headers=replay_headers,
    )
    assert status in {401, 403}, denied_replay

    # An expired grant fails closed at both bind and exchange time.
    third = prepare_effect("presenter-scope-expired")
    approval_c = str(third["approval_request_id"])
    status, opened_c = post(
        "/api/authority/approval-window",
        {"request_id": approval_c},
    )
    assert status == 200, opened_c
    grant = server._panel_auth_manager._presenter_grants[approval_c]
    grant["expires_at"] = 0
    expired_cookie, expired_csrf = exchange_session(
        bootstrap_code(approval_c), approval_c
    )
    expired_headers = {
        "Cookie": expired_cookie,
        "Origin": origin,
        "X-Rumi-CSRF": expired_csrf,
    }
    status, denied_expired = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_c},
        headers=expired_headers,
    )
    assert status in {401, 403}, denied_expired

    # The real window session keeps working on its own request throughout.
    status, still_ok = post(
        "/api/interactive-approval/v1/get",
        {"request_id": approval_a},
        headers=window_headers,
    )
    assert status == 200, still_ok


def test_desktop_restore_capture_binds_real_approval_window_delegate(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The kernel-restart restore path must capture the live approval window.

    ``desktop_app._restore_active_profile_contracts`` is the dispatch capture
    used after a process restart.  It must bind the same Defaultspack-owned
    delegates ``defaultspack_runtime_capture_inputs`` supplies to the fresh
    capture path; a stub binding raises the bounded "approval window is
    unavailable" denial for every ``authority_approval.open`` invocation.
    """

    from core_runtime.packvm_lifecycle_v4 import PackVMLifecycleV4
    from ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner import (
        MacOSVZProvisioner,
    )
    from ecosystem.defaultspack.defaultspack import desktop_app
    from ecosystem.defaultspack.domain.host_bridge.viewer_broker_client import (
        ViewerBrokerClient,
    )
    from tests.conformance_support.packaged_profile import (
        packaged_profile_bundle_root,
    )
    from tobkiri_host.credential_store import host_credential_store_factory

    user_data = tmp_path / "user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(user_data))
    monkeypatch.setenv("RUMI_USER_DATA", str(user_data))
    bundle_root = packaged_profile_bundle_root()
    monkeypatch.setattr(
        profile_capture, "_bundle_root", lambda _base_dir=None: bundle_root
    )
    active = capture_default_profile(
        confirmation=prepare_default_profile_confirmation()
    )
    contract_path = user_data / "host_contract.json"
    contract_path.write_text(
        json.dumps(
            host_contract(
                profile_id=str(active.resolved.profile["profile_id"]),
                profile_revision=str(active.resolved.plan["profile_revision"]),
                activation_id=str(active.activation["activation_id"]),
                plan_digest=str(active.resolved.plan["plan_digest"]),
                values={"panel_bootstrap_secret": "desktop-bootstrap"},
            )
        ),
        encoding="utf-8",
    )
    contract_path.chmod(0o600)
    monkeypatch.setenv("TOBKIRI_HOST_CONTRACT_PATH", str(contract_path))

    opened: list[str] = []
    monkeypatch.setattr(ViewerBrokerClient, "available", lambda _self: True)

    def fake_open(self: ViewerBrokerClient, request_id: str) -> dict[str, object]:
        opened.append(str(request_id))
        return {"ok": True, "request_id": request_id}

    monkeypatch.setattr(
        ViewerBrokerClient, "open_authority_approval_window", fake_open
    )

    lifecycle = PackVMLifecycleV4(
        MacOSVZProvisioner(state_dir=tmp_path / "packvm-vz")
    )
    session, bindings = desktop_app._restore_active_profile_contracts(
        lifecycle,
        credential_store_factory=host_credential_store_factory,
        packvm_backend_factory=lambda: None,
    )
    server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="desktop-bootstrap"),
        dispatch_session=session,
        contract_bindings=bindings,
        capability_snapshot_factory=defaultspack_capability_snapshot,
        application_presentation=DefaultspackHTTPPresentation(),
        packvm_lifecycle=lifecycle,
    )
    server.start()
    try:
        cookie, csrf, origin = _authenticate(server)
        status, result, _ = _request(
            server,
            "POST",
            _contract("POST", "/api/authority/approval-window"),
            body={"request_id": "req-1"},
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200, result
        assert result["data"] == {"opened": True, "request_id": "req-1"}
        assert opened == ["req-1"]
    finally:
        server.stop()
        session.close()


def test_chat_approval_matrix_allows_only_the_exact_browser_operation_once(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Pending high-risk tools stay inert while one exact browser call resumes once."""

    from ecosystem.defaultspack.domain.function_runtime import dispatcher
    from ecosystem.defaultspack.domain.safety import approval, chat_continuation

    server, _session, _authority = production_server
    approval.reset_approval_state_for_tests()
    monkeypatch.setattr(
        chat_continuation,
        "verify_coding_ui_operator",
        lambda *_args, **_kwargs: None,
    )
    executions: list[tuple[str, dict[str, object], str]] = []

    def execute(
        function_id: str,
        payload: dict[str, object],
        context: dict[str, object],
    ) -> dict[str, object]:
        token = str(payload.get("approval_token") or "")
        stored = next(
            item
            for item in approval.list_approval_requests(include_expired=True)
            if item["details"].get("function_id") == function_id
            and item["status"] == "approved"
        )
        verification = approval.verify_execution_token(
            token,
            str(stored["operation"]),
            str(stored["args_hash"]),
            consume=True,
        )
        assert verification.valid is True
        executions.append(
            (
                function_id,
                {
                    key: value
                    for key, value in payload.items()
                    if key != "approval_token"
                },
                str(context["conversation_id"]),
            )
        )
        return {"status": "ok", "data": {"executed": True}}

    monkeypatch.setattr(dispatcher, "run_defaultspack_function", execute)
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(path: str, body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
        status, response, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, response

    cases = (
        ("file.write", "coding_file_write", {"path": "note.txt", "content": "safe"}),
        (
            "terminal.exec",
            "coding_terminal_exec",
            {"command": ["true"], "cwd": "."},
        ),
        ("git.commit", "coding_git_commit", {"message": "not executed"}),
        (
            "computer.click",
            "computer_use",
            {"action": "click", "x": 4, "y": 8},
        ),
        (
            "browser.navigate",
            "browser_computer",
            {"action": "navigate", "url": "https://example.invalid/approved"},
        ),
    )
    requests: dict[str, dict[str, object]] = {}
    for operation, function_id, arguments in cases:
        request = approval.create_approval_request(
            operation,
            "high",
            arguments,
            expires_in=120,
            details={
                "arguments": arguments,
                "conversation_id": "approval-matrix",
                "function_id": function_id,
                "profile_id": "defaults",
                "scope": "once",
                "target": str(
                    arguments.get("path") or arguments.get("url") or function_id
                ),
                "tool_call_id": f"call-{function_id}",
                "tool_name": function_id,
            },
        )
        requests[operation] = request
        assert request["operation"] == operation
        assert request["details"]["scope"] == "once"
        assert request["details"]["target"]
        assert int(request["expires_at"]) > int(time.time())

    # A client cannot execute any pending operation by inventing a resume id.
    for operation, _function_id, _arguments in cases:
        status, rejected = post(
            "/api/chat/approval/resume",
            {
                "request_id": requests[operation]["request_id"],
                "resume_id": f"host_resume_unapproved_{operation}",
                "conversation_id": "approval-matrix",
                "turn_id": "",
            },
        )
        assert status != 200, rejected
    assert executions == []

    allowed = requests["browser.navigate"]
    status, approved = post(
        "/api/chat/approval/approve",
        {
            "request_id": allowed["request_id"],
            "conversation_id": "approval-matrix",
            "turn_id": "",
            "ui_operator": {"signed": True},
        },
    )
    assert status == 200, approved
    resume_id = str(approved["data"]["resume_id"])
    assert "token" not in approved["data"]
    assert approved["data"]["turn_id"] == ""
    status, completed = post(
        "/api/chat/approval/resume",
        {
            "request_id": allowed["request_id"],
            "resume_id": resume_id,
            "conversation_id": "approval-matrix",
            "turn_id": "",
        },
    )
    assert status == 200, completed
    assert completed["data"]["resumed"] is True
    assert completed["data"]["turn_id"] == ""
    assert completed["data"]["terminal"]["status"] == "completed"
    assert executions == [
        (
            "browser_computer",
            {"action": "navigate", "url": "https://example.invalid/approved"},
            "approval-matrix",
        )
    ]

    # A client cannot claim a canonical turn the approval was never bound to.
    status, foreign_turn = post(
        "/api/chat/approval/approve",
        {
            "request_id": requests["git.commit"]["request_id"],
            "conversation_id": "approval-matrix",
            "turn_id": "foreign-turn",
            "ui_operator": {"signed": True},
        },
    )
    assert foreign_turn["data"]["turn_id"] == "foreign-turn"
    assert status == 200
    status, foreign_resume = post(
        "/api/chat/approval/resume",
        {
            "request_id": requests["git.commit"]["request_id"],
            "resume_id": foreign_turn["data"]["resume_id"],
            "conversation_id": "approval-matrix",
            "turn_id": "different-turn",
        },
    )
    assert status != 200, foreign_resume
    assert len(executions) == 1

    # The one-shot is consumed, and every unrelated operation remains pending.
    status, replay = post(
        "/api/chat/approval/resume",
        {
            "request_id": allowed["request_id"],
            "resume_id": resume_id,
            "conversation_id": "approval-matrix",
            "turn_id": "",
        },
    )
    assert status != 200, replay
    assert len(executions) == 1
    assert approval.get_approval_request(str(allowed["request_id"]))["status"] == "consumed"
    for operation, _function_id, _arguments in cases:
        if operation == "browser.navigate":
            continue
        expected = "approved" if operation == "git.commit" else "pending"
        assert approval.get_approval_request(
            str(requests[operation]["request_id"])
        )["status"] == expected

    approval.reset_approval_state_for_tests()


def test_conversation_list_http_borrows_only_the_live_shell_owner_read(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime import native_provider_prepare_ipc as ipc
    from ecosystem.defaultspack.defaultspack import http_surface_presentation
    from ecosystem.defaultspack.defaultspack.conversation_list_presentation import (
        CONVERSATION_LIST_TARGET,
        present_conversation_list,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from tobkiri_host.admission import (
        DurableResourceLedger, ResourceAmount, ResourceReservation,
    )
    from tobkiri_host.errors import ResourceExhaustedError

    mode = "native"
    borrows: list[ipc.NativeConversationListRequest] = []
    envelopes: list[RequestEnvelope] = []
    original_reads: list[Path] = []
    python_presentations: list[Mapping[str, object]] = []
    store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
    original_read_text = Path.read_text
    original_reserve = DurableResourceLedger.reserve

    def observe_python_presentation(result: Mapping[str, object]) -> dict[str, object]:
        python_presentations.append(result)
        return present_conversation_list(result)

    def observe_original_read(path: Path, *args: object, **kwargs: object) -> str:
        if path == store.path:
            original_reads.append(path)
        return original_read_text(path, *args, **kwargs)

    def reserve(
        ledger: DurableResourceLedger, profile_id: str, amount: ResourceAmount,
        *, detached: bool = False,
    ) -> ResourceReservation:
        if (
            mode == "unfunded"
            and amount.memory_bytes >= ipc.CONVERSATION_GET_MINIMUM_MEMORY
        ):
            raise ResourceExhaustedError("fixture Profile capacity")
        return original_reserve(ledger, profile_id, amount, detached=detached)

    def read(request: ipc.NativeConversationListRequest) -> Mapping[str, object]:
        request.assert_current()
        assert type(request) is ipc.NativeConversationListRequest
        envelope = envelopes[-1]
        assert request.context is envelope.context
        assert dict(envelope.payload) == {
            "profile_id": store.profile_id, "operation": "list",
        }
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert envelope.resource_reservation_id is not None
        borrows.append(request)
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "legacy-read-required":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        if mode == "denied":
            raise ipc.NativeConversationGetFailure("denied")
        if mode == "projected":
            assert request.receive_presentation is not None
            request.receive_presentation(snapshot, expected)
        if mode == "projection-owner-changed":
            assert request.receive_presentation is not None
            request.receive_presentation({**snapshot, "revision": 0}, expected)
        return snapshot

    _publish_native_runtime_fixture(monkeypatch)
    read.supports_list = True
    monkeypatch.setattr(ipc, "capture_launcher_conversation_get_reader", lambda: read)
    monkeypatch.setattr(DurableResourceLedger, "reserve", reserve)
    monkeypatch.setattr(
        http_surface_presentation, "present_conversation_list", observe_python_presentation,
    )

    _, contract_id, operation_id, *_ = CONVERSATION_LIST_TARGET
    route = _contract("GET", "/api/chat/conversations")
    servers = _captured_production_server(tmp_path, monkeypatch)
    server, session, _authority = next(servers)
    try:
        original_dispatch = session.broker._dispatch

        def observe_broker(backend, envelope, *args, **kwargs):
            listing = (envelope.contract_id, envelope.operation_id) == (
                contract_id, operation_id,
            )
            if listing:
                envelopes.append(envelope)
            outcome = original_dispatch(backend, envelope, *args, **kwargs)
            if listing and mode == "projected":
                assert outcome == snapshot
            return outcome

        monkeypatch.setattr(session.broker, "_dispatch", observe_broker)
        store.create({"id": "second", "model_reference": "demo"}, expected_revision=0)
        store.create({"id": "first", "metadata": {"custom": 0.25}}, expected_revision=1)
        before = store.path.read_bytes()
        snapshot = store.snapshot()
        expected = present_conversation_list(snapshot)
        monkeypatch.setattr(Path, "read_text", observe_original_read)

        status, _, _ = _request(server, "GET", route)
        assert status == 401
        assert not envelopes and not borrows and not original_reads

        cookie, _csrf, _origin = _authenticate(server)
        for mode in (
            "projected", "projection-owner-changed", "native", "inapplicable",
            "legacy-read-required", "unfunded", "denied",
        ):
            status, payload, _ = _request(
                server, "GET", route,
                headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            if mode in {"denied", "projection-owner-changed"}:
                assert status >= 400 and payload["success"] is False
            else:
                assert status == 200 and payload["data"] == expected, (mode, payload)
            if mode == "projected":
                assert len(borrows) == 1 and not original_reads and not python_presentations
            if mode == "native":
                assert len(borrows) == 3 and not original_reads
                assert len(python_presentations) == 1

        assert len(borrows) == 6
        assert len(python_presentations) == 4
        assert original_reads == [store.path] * 3

        # A live Shell principal can still read the original owner through
        # Broker. Outside its captured HTTP request that read stays in Python.
        context = replace(borrows[0].context, request_id=f"request.{uuid.uuid4().hex}")
        frame = InvocationFrame(
            contract_id=contract_id, version_range=None, operation_id=operation_id,
            payload=envelopes[0].payload,
        )
        scope = session.effect_scope_for(
            contract_id, operation_id, frame.payload, context,
        )
        assert session.broker.invoke(frame, context, effect_scope=scope) == snapshot
        assert len(borrows) == 6 and original_reads == [store.path] * 4
        assert store.path.read_bytes() == before
    finally:
        servers.close()


def test_conversation_get_http_uses_only_the_current_owner_projection(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime import native_provider_prepare_ipc as ipc
    from ecosystem.defaultspack.defaultspack import http_surface_presentation
    from ecosystem.defaultspack.defaultspack.conversation_record_presentation import (
        present_conversation_record,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore

    store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
    presentations = []
    borrows = []
    mode = "projected"

    def observe_python(
        result: Mapping[str, object], *, profile_id: str | None = None,
    ) -> dict[str, object]:
        presentations.append(result)
        return present_conversation_record(result, profile_id=profile_id)

    def read(request: ipc.NativeConversationGetRequest) -> Mapping[str, object]:
        request.assert_current()
        borrows.append(request)
        assert request.caller == "shell" and request.linked_parent is None
        assert request.conversation_id == "stored"
        assert request.context.profile_id == "defaults"
        assert request.receive_presentation is not None
        if mode == "projected":
            request.receive_presentation(owner, display)
        if mode == "different-owner":
            request.receive_presentation(
                {"conversation": {**owner["conversation"], "is_starred": 0}}, display,
            )
        return owner

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_conversation_get_reader", lambda: read)
    monkeypatch.setattr(http_surface_presentation, "present_conversation_record", observe_python)
    route = _contract("GET", "/api/chat/conversation") + "?conversation_id=stored"
    servers = _captured_production_server(tmp_path, monkeypatch)
    server, _session, _authority = next(servers)
    try:
        store.create({"id": "stored", "model_reference": "demo"}, expected_revision=0)
        record = store.get("stored")
        assert record is not None and record["is_starred"] is False
        owner = {"conversation": record}
        display = present_conversation_record(owner, profile_id=store.profile_id)
        before = store.path.read_bytes()

        status, _, _ = _request(server, "GET", route)
        assert status == 401 and borrows == []

        cookie, _csrf, _origin = _authenticate(server)
        for mode in ("projected", "different-owner", "legacy-presentation"):
            status, reply, _ = _request(
                server, "GET", route,
                headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            if mode == "different-owner":
                assert status >= 400 and reply["success"] is False
            else:
                assert status == 200 and reply["data"] == display
            assert len(presentations) == int(mode == "legacy-presentation")
        assert len(borrows) == 3
        assert store.path.read_bytes() == before
    finally:
        servers.close()


@pytest.mark.parametrize(
    "completion",
    [
        "normal",
        "auto",
        "incremental",
        "calculator",
        "calculator_invalid",
        "native_calculator",
        "native_calculator_invalid",
        "system_prompt",
        "provider_error",
        "reply_lost",
        "stop_after_commit",
        "native_conversation_get",
        "native_receipt_reply_lost",
        "native_receipt_stop_after_commit",
        "native_receipt_compatibility",
        "native_receipt_unfunded",
    ],
)
def test_saved_send_http_preserves_authority_and_durable_idempotency(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    completion: str,
) -> None:
    """Real HTTP/Broker/owners; guest execution, AI and readiness are adapters."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap.saved_bridge import DEFINITION, READINESS
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import TARGETS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.saved import (
        COMPLETION_CONTRACT, COMPLETION_OPERATION,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.runtime import V4DispatchSession
    from tobkiri_protocol.saved_context import PROMPT_TARGET
    from tobkiri_protocol.turn_progress_v1 import AI_STREAM, ACTION, ACTION_OPERATION

    original = V4DispatchSession.invoke
    native_calculator_enabled = completion in {"native_calculator", "native_calculator_invalid"}
    calculator_invalid = completion in {"calculator_invalid", "native_calculator_invalid"}
    calculator_expression = "2**101 + 1/0" if calculator_invalid else "6*7"
    if native_calculator_enabled or calculator_invalid:
        completion = "calculator"
    receipt_scenario = completion.removeprefix("native_receipt_")
    native_receipts_enabled = receipt_scenario != completion
    if native_receipts_enabled:
        completion = (
            "stop_after_commit" if receipt_scenario == "stop_after_commit"
            else "reply_lost"
        )
    native_get_enabled = (
        completion == "native_conversation_get" or native_receipts_enabled
    )
    ai_calls = []
    stop_receipts = []
    stop_receipt_ready = threading.Event()
    lose_owner_reply = completion in {"reply_lost", "stop_after_commit"}
    selected_tools = []
    tool_results = []
    tool_requests = []
    prompt_reads = []
    incremental_quotes = []
    progress_begins = []
    saved_envelopes = []
    execution_trace = []
    native_commands = {}
    native_decisions = []
    calculator_effects = []
    native_calculator_calls: list[ipc.NativeSavedCalculatorEvaluationRequest] = []
    native_calculator_validations: list[ipc.NativeSavedCalculatorValidationRequest] = []
    native_window = None
    native_reads: list[ipc.NativeConversationGetRequest] = []
    native_envelopes: list[RequestEnvelope] = []
    native_receipts: list[ipc.NativeSavedReceiptRequest] = []
    receipt_envelopes: list[RequestEnvelope] = []
    confirmation_envelopes: list[RequestEnvelope] = []
    turn_parents: list[RequestEnvelope] = []
    legacy_receipts: list[str] = []
    native_read_mode = "native"
    receipt_mode = "native"

    if native_get_enabled:
        from core_runtime.provider_prepare_native_v4 import (
            NativeProviderRegistryRequiresLegacyRead,
        )
        from tobkiri_host.admission import (
            DurableResourceLedger, ResourceAmount, ResourceReservation,
        )
        from tobkiri_host.errors import ResourceExhaustedError

        reserve = DurableResourceLedger.reserve

        def reserve_read(
            ledger: DurableResourceLedger, profile_id: str, amount: ResourceAmount,
            *, detached: bool = False,
        ) -> ResourceReservation:
            if (
                native_read_mode == "unfunded"
                and amount.memory_bytes >= ipc.CONVERSATION_GET_MINIMUM_MEMORY
            ):
                raise ResourceExhaustedError("test Profile capacity")
            if (
                receipt_mode == "unfunded"
                and amount.memory_bytes >= ipc.SAVED_RECEIPT_MINIMUM_MEMORY
            ):
                raise ResourceExhaustedError("test saved receipt capacity")
            return reserve(ledger, profile_id, amount, detached=detached)

        def native_read(
            request: ipc.NativeConversationGetRequest,
        ) -> Mapping[str, object]:
            request.assert_current()
            envelope = next(
                envelope for envelope in native_envelopes
                if envelope.context.request_id == request.context.request_id
            )
            native_reads.append(request)
            assert request.context == envelope.context
            assert request.deadline_monotonic == envelope.deadline_monotonic
            assert envelope.resource_reservation_id is not None
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.conversation_id == "conversation-1"
            if native_read_mode == "inapplicable":
                raise ipc.NativeProviderPrepareUnavailable()
            if native_read_mode == "legacy-read-required":
                raise NativeProviderRegistryRequiresLegacyRead()
            if native_read_mode in {"not-found", "invalid", "denied"}:
                raise ipc.NativeConversationGetFailure(native_read_mode)
            if native_read_mode == "transport-error":
                raise RuntimeError("fixture connection ended without an owner reply")
            document = json.loads(store.path.read_bytes())
            return {"conversation": document["conversations"][request.conversation_id]}

        monkeypatch.setattr(DurableResourceLedger, "reserve", reserve_read)
        _publish_native_runtime_fixture(monkeypatch)
        monkeypatch.setattr(
            ipc, "capture_launcher_provider_prepare_planner", lambda: None,
        )
        monkeypatch.setattr(ipc, "capture_launcher_model_save_writer", lambda: None)
        monkeypatch.setattr(ipc, "capture_launcher_model_settings_reader", lambda: None)
        monkeypatch.setattr(ipc, "capture_launcher_model_resolve_reader", lambda: None)
        monkeypatch.setattr(
            ipc, "capture_launcher_conversation_get_reader", lambda: native_read,
        )
        monkeypatch.setattr(ipc, "capture_launcher_saved_receipt_reader", lambda: None)
        monkeypatch.setattr(ipc, "capture_launcher_saved_turn_settlement_writer", lambda: None)

        if native_receipts_enabled:
            from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4

            backend_invoke = ExactHostProviderBackendV4.invoke
            read_text = Path.read_text
            active_receipt = threading.local()

            def observe_backend_receipt(
                backend: ExactHostProviderBackendV4, envelope: object,
            ) -> ProviderOutcome:
                if (
                    not isinstance(envelope, RequestEnvelope)
                    or (envelope.contract_id, envelope.operation_id) != TARGETS[0]
                    or envelope.payload.get("operation") != "saved_receipt"
                ):
                    return backend_invoke(backend, envelope)
                active_receipt.turn_id = envelope.payload["turn_id"]
                try:
                    return backend_invoke(backend, envelope)
                finally:
                    del active_receipt.turn_id

            def observe_legacy_receipt(path: Path, *args: object, **kwargs: object) -> str:
                turn_id = getattr(active_receipt, "turn_id", None)
                if turn_id is not None and path.name == "conversations.json":
                    legacy_receipts.append(turn_id)
                return read_text(path, *args, **kwargs)

            def native_receipt(
                request: ipc.NativeSavedReceiptRequest,
            ) -> Mapping[str, object]:
                request.assert_current()
                child = next(
                    envelope for envelope in receipt_envelopes
                    if envelope.context.request_id == request.context.request_id
                )
                parent = turn_parents[-1]
                kind = "saved" if request.caller == "saved-turn" else "reconcile"
                assert parent.contract_id == f"tobkiri.action.turn.{kind}.v1"
                assert parent.operation_id == f"rumi_turn_runtime_pack.turn-{kind}"
                assert parent.target_principal == request.context.caller_principal
                assert request.context == child.context
                instance = server._native_provider_prepare_instance
                assert request.runtime_instance == instance
                assert request.turn_id == child.payload["turn_id"] == "turn-1"
                assert request.deadline_monotonic == child.deadline_monotonic
                assert request.deadline_monotonic <= parent.deadline_monotonic
                assert child.lease.token != parent.lease.token
                assert child.resource_reservation_id is not None
                assert child.resource_reservation_id != parent.resource_reservation_id
                for envelope in (child, parent):
                    _, state, _, _ = _authority.inspect_dispatch_authority(
                        envelope.lease.token.decode("ascii"),
                    )
                    assert state is LeaseState.DISPATCHED
                native_receipts.append(request)
                if receipt_mode == "compatibility":
                    raise NativeProviderRegistryRequiresLegacyRead()
                if receipt_mode in {"invalid", "denied"}:
                    raise ipc.NativeSavedReceiptFailure(receipt_mode)
                if receipt_mode == "transport":
                    raise RuntimeError("test owner reply was unavailable")
                if receipt_mode == "stale":
                    with server._lifecycle_lock:
                        server._native_provider_prepare_instance = "0" * 32
                    raise NativeProviderRegistryRequiresLegacyRead()
                if receipt_mode == "corrupt":
                    return {"receipt": {"result_reference": {}}}
                document = json.loads(store.path.read_bytes())
                if receipt_mode == "race":
                    status, stopped, _ = _request(
                        server, "POST", _contract("POST", "/api/chat/turn/stop"),
                        body={"turn_id": request.turn_id},
                        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                    )
                    assert status == 200 and stopped["data"] == {
                        "status": "cancellation_requested", "turn_id": request.turn_id,
                        "stopped": False,
                    }, stopped
                return {"receipt": document["saved_receipts"].get(request.turn_id)}

            monkeypatch.setattr(
                ExactHostProviderBackendV4, "invoke", observe_backend_receipt,
            )
            monkeypatch.setattr(Path, "read_text", observe_legacy_receipt)
            monkeypatch.setattr(
                ipc, "capture_launcher_saved_receipt_reader", lambda: native_receipt,
            )

    if completion == "calculator":
        from core_runtime.authority.ui_operator import sign_ui_operator
        from core_runtime.authority.v4 import interactive_confirmation_digest
        from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4
        from tobkiri_host.authority_approval_window import (
            AuthorityApprovalWindowController,
        )
        from tobkiri_host.ports import (
            AuthorityApprovalWindowOpenCommand,
            InteractiveApprovalDecisionCommand,
        )
        from tobkiri_host.saved_tool_consent import SavedToolConsentExecution

        if native_calculator_enabled:
            from tobkiri_host import saved_tool_consent

            _publish_native_runtime_fixture(monkeypatch)

            def reject_legacy_calculation(_expression: str) -> None:
                pytest.fail("the installed Calculator preflight used Python")

            monkeypatch.setattr(saved_tool_consent, "calculate", reject_legacy_calculation)

            def validate_saved_calculator(
                request: ipc.NativeSavedCalculatorValidationRequest,
            ) -> None:
                assert not native_commands and not native_decisions and not calculator_effects
                assert request.runtime_instance == server._native_provider_prepare_instance
                request.assert_current()
                assert request.input == {"expression": calculator_expression}
                native_calculator_validations.append(request)
                if calculator_invalid:
                    raise ValueError("Calculator exponent is too large")

            def evaluate_saved_calculator(
                request: ipc.NativeSavedCalculatorEvaluationRequest,
            ) -> dict[str, object]:
                assert len(native_decisions) == 1
                assert request.runtime_instance == server._native_provider_prepare_instance
                request.assert_current()
                assert request.input == {
                    "tool_id": "calculator",
                    "tool_call_id": "calc-1",
                    "arguments": {"expression": "6*7"},
                }
                native_calculator_calls.append(request)
                return {"result": "Calculated: 6*7 = 42", "is_error": False, "widget": None}

            monkeypatch.setattr(
                ipc, "capture_launcher_saved_calculator_wasm",
                lambda: (
                    "sha256:" + "c" * 64, evaluate_saved_calculator, validate_saved_calculator,
                ),
            )

        original_window = (
            AuthorityApprovalWindowController.open_authority_approval_window
        )

        def observe_window(self, command: AuthorityApprovalWindowOpenCommand):
            assert command.request_id not in native_commands
            native_commands[command.request_id] = command
            return original_window(self, command)

        def decide_native(request_id: str) -> Mapping[str, object]:
            """Test transport only; let real AuthorityControl verify the decision."""

            assert request_id in native_commands
            assert not native_decisions and not calculator_effects
            assert len(native_calculator_validations) == int(native_calculator_enabled)
            command = native_commands[request_id]
            pending = _authority.get_interactive_approval_request(request_id)
            assert pending is not None
            assert pending.target.operation_id == "host_consent.admit"
            assert _authority.interactive_approval_state(request_id) == "pending"
            assert _authority.get_interactive_approval_decision(request_id) is None
            confirmation = ""
            if pending.typed_confirmation_digest is not None:
                confirmation = pending.redacted_metadata["confirmation_phrase"]
                assert isinstance(confirmation, str) and confirmation
                assert interactive_confirmation_digest(confirmation) == (
                    pending.typed_confirmation_digest
                )
            proof = sign_ui_operator(
                request_id,
                nonce=str(uuid.uuid4()),
                decision="approve",
                request_snapshot_digest=pending.digest.removeprefix("sha256:"),
                typed_confirmation_digest=(
                    pending.typed_confirmation_digest.removeprefix("sha256:")
                    if pending.typed_confirmation_digest is not None else None
                ),
            )
            result = _session.authority_control.approve_interactive_approval(
                InteractiveApprovalDecisionCommand(
                    context=command.context,
                    request_id=request_id,
                    actor_id="test-native-user",
                    confirmation_text=confirmation,
                    ui_operator=proof,
                )
            )
            assert result.request_id == request_id and result.state == "approved"
            decision = _authority.get_interactive_approval_decision(request_id)
            assert decision is not None and decision.decision == "approved"
            assert decision.request_snapshot_digest == pending.digest
            assert decision.typed_confirmation_verified == (
                pending.typed_confirmation_digest is not None
            )
            native_decisions.append(request_id)
            return {"opened": True}

        monkeypatch.setattr(
            AuthorityApprovalWindowController,
            "open_authority_approval_window",
            observe_window,
        )
        native_window = decide_native
        original_provider = ExactHostProviderBackendV4.invoke

        def observe_provider(self, request: RequestEnvelope) -> ProviderOutcome:
            """Observe the actual captured provider, including its original guards."""

            is_calculator = (request.contract_id, request.operation_id) == (
                "tobkiri.service.tool.local.operation.v1",
                "rumi_default_tools_pack.calculator-evaluate",
            )
            if is_calculator:
                assert len(native_decisions) == 1
                assert request.payload == {
                    "tool_id": "calculator",
                    "tool_call_id": "calc-1",
                    "arguments": {"expression": "6*7"},
                }
            result = original_provider(self, request)
            if is_calculator:
                assert isinstance(result, ProviderOutcome)
                assert isinstance(result.payload, Mapping)
                calculator_effects.append(dict(result.payload))
            return result

        monkeypatch.setattr(ExactHostProviderBackendV4, "invoke", observe_provider)
        original_consent = SavedToolConsentExecution.__call__

        def observe_consent(self, invocation, execution, payload):
            execution_trace.append({"phase": "consent_enter"})
            try:
                return original_consent(self, invocation, execution, payload)
            except Exception as error:
                if calculator_invalid:
                    assert type(error) is ValueError
                    assert str(error) == "Calculator exponent is too large"
                # Keep only Source locations and the error type, never lease,
                # payload, exception text, credential or traceback locals.
                frames = []
                trace = error.__traceback__
                while trace is not None:
                    frames.append({
                        "file": Path(trace.tb_frame.f_code.co_filename).name,
                        "line": trace.tb_lineno,
                    })
                    trace = trace.tb_next
                execution_trace.append({
                    "phase": "consent_rejected",
                    "type": type(error).__name__,
                    "frames": frames[-8:],
                })
                raise

        monkeypatch.setattr(SavedToolConsentExecution, "__call__", observe_consent)

    def invoke(self, contract_id, operation_id, payload, **kwargs):
        if (contract_id, operation_id) == READINESS:
            if completion == "system_prompt":
                assert payload["messages"][0] == {
                    "role": "system",
                    "content": "Answer in Japanese.",
                }
            # Auto tool selection offers tools without making tool_calling a
            # hard routing requirement; only manual/must_use selections do.
            assert "tool_calling" not in payload
            if payload.get("delivery_mode") == "incremental":
                incremental_quotes.append(payload)
                # Existing completion adapters implement buffered AI only.
                # The explicit incremental case implements the stream ABI.
                return {
                    "ready": completion == "incremental",
                    "model_profile_id": "model-profile-1",
                }
            return {"ready": True, "model_profile_id": "model-profile-1"}
        if (contract_id, operation_id) in {TARGETS[2], AI_STREAM}:
            assert (contract_id, operation_id) == (
                AI_STREAM if completion == "incremental" else TARGETS[2]
            )
            ai_calls.append(payload)
            execution_trace.append({"phase": "ai_enter", "generation": len(ai_calls)})
            if completion in {"auto", "incremental", "calculator"}:
                selected = selected_tools[-1]
                # Compare the offered model schemas with the real admitted
                # owner snapshot; auto may offer more than one tool.
                assert payload["tools"] == selected["tools"]
                names = [item["function"]["name"] for item in payload["tools"]]
                assert len(names) == len(set(names))
                assert set(names) == set(selected["definitions"])
                if completion == "calculator":
                    assert "calculator" in names
                    assert len(names) > 1
                else:
                    assert names and "calculator" not in names
            if completion == "provider_error":
                return {"status": "error", "private": "provider diagnostic"}
            if completion == "calculator":
                if len(ai_calls) == 1:
                    execution_trace.append({"phase": "calculator_intent"})
                    return {
                        "status": "ok",
                        "output": "",
                        "tool_intents": [
                            {
                                "operation": "calculator",
                                "intent_id": "calc-1",
                                "arguments": {"expression": calculator_expression},
                            }
                        ],
                    }
                assert payload["messages"][-1]["role"] == "tool"
                assert "Calculated: 6*7 = 42" in payload["messages"][-1]["content"]
            return {"status": "ok", "output": "Hi"}
        if contract_id == "tobkiri.service.tool.invoke.v1":
            tool_requests.append(payload)
            execution_trace.append({"phase": "tool_invoke"})
        result = original(self, contract_id, operation_id, payload, **kwargs)
        if (
            (contract_id, operation_id) == (ACTION, ACTION_OPERATION)
            and payload.get("phase") == "begin"
        ):
            progress_begins.append((payload, result))
        if (contract_id, operation_id) == PROMPT_TARGET:
            prompt_reads.append(result)
        if (contract_id, operation_id) == DEFINITION and payload.get("operation") == "select":
            selected_tools.append(result)
        if contract_id == "tobkiri.service.tool.invoke.v1":
            tool_results.append(result)
            execution_trace.append({
                "phase": "tool_returned",
                "status": result.get("status"),
                "is_error": result.get("is_error"),
            })
        if (
            lose_owner_reply
            and (contract_id, operation_id) == TARGETS[3]
            and payload.get("operation") == "append_saved"
            and payload["message"]["role"] == "assistant"
        ):
            if completion == "stop_after_commit":
                # The owner has committed, but its reply has not reached the
                # coordinator. Stop must not erase that durable outcome.
                stop_status, stopped, _ = _request(
                    server,
                    "POST",
                    _contract("POST", "/api/chat/turn/stop"),
                    body={"turn_id": "turn-1"},
                    headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                )
                stop_receipts.append((stop_status, stopped))
                stop_receipt_ready.set()
            raise RuntimeError("owner reply lost after commit")
        return result

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    saved_backend = (
        _SavedToolPackVmBackend()
        if completion in {"auto", "incremental", "calculator"}
        else _SavedPackVmBackend()
    )
    original_guest = saved_backend.invoke

    def observe_saved(request: RequestEnvelope) -> ProviderOutcome:
        assert isinstance(request, RequestEnvelope)
        saved_envelopes.append(request)
        return original_guest(request)

    monkeypatch.setattr(saved_backend, "invoke", observe_saved)
    servers = _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((saved_backend,)),
        credential_store_factory=(
            host_credential_store_factory if completion == "native_conversation_get"
            else None
        ),
        authority_approval_window_open=native_window,
    )
    server, _session, _authority = next(servers)
    try:
        if native_get_enabled:
            original_dispatch = _session.broker._dispatch

            def observe_owner_dispatch(backend, envelope, *args, **kwargs):
                if (envelope.contract_id, envelope.operation_id) == TARGETS[0]:
                    if envelope.payload.get("operation") == "get":
                        native_envelopes.append(envelope)
                    if envelope.payload.get("operation") == "saved_receipt":
                        receipt_envelopes.append(envelope)
                if envelope.contract_id in {
                    "tobkiri.action.turn.saved.v1", "tobkiri.action.turn.reconcile.v1",
                }:
                    turn_parents.append(envelope)
                if (envelope.contract_id, envelope.operation_id) == (
                    COMPLETION_CONTRACT, COMPLETION_OPERATION,
                ):
                    confirmation_envelopes.append(envelope)
                return original_dispatch(backend, envelope, *args, **kwargs)

            monkeypatch.setattr(_session.broker, "_dispatch", observe_owner_dispatch)
        store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
        conversation = {"id": "conversation-1", "model_reference": "model-profile-1"}
        if completion == "system_prompt":
            import hashlib
            from ecosystem.rumi_prompt_studio_pack.runtime.store import PromptStudioStore

            PromptStudioStore("defaults", user_data_root=tmp_path / "user-data").save(
                "system",
                "Answer in Japanese.",
                expected_body_hash="sha256:" + hashlib.sha256(b"").hexdigest(),
            )
            conversation["system_prompt_id"] = "system"
        store.create(conversation, expected_revision=0)
        before = store.path.read_bytes()
        route = _contract("POST", "/api/chat/turn")
        body = {
            "request": {
                "turn_id": "turn-1",
                "conversation_id": "conversation-1",
                "conversation_revision": 1,
                "content": "Hello",
            }
        }
        if completion in {"auto", "incremental", "calculator"}:
            body["request"]["tool_selection"] = {
                "mode": "auto",
                "include": [],
                "exclude": ["calculator"]
                if completion in {"auto", "incremental"} else [],
                "scope": "turn",
                "must_use": False,
            }
        status, payload, _ = _request(server, "POST", route, body=body)
        assert status in {401, 403}, payload
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
        for invalid in (
            {**body, "approved": True},
            {**body, "profile_id": "other"},
            {**body, "state": {}},
            {"request": {**body["request"], "outcome": {}}},
            {"request": {**body["request"], "content": "あ" * 22000}},
            {"request": {**body["request"], "conversation_revision": True}},
        ):
            headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
            status, payload, _ = _request(server, "POST", route, body=invalid, headers=headers)
            assert status == 400, payload
        assert store.path.read_bytes() == before
        assert not ai_calls
        assert not list((tmp_path / "user-data").rglob("turns.sqlite3"))
        reconcile_route = _contract("POST", "/api/chat/turn/reconcile")
        for invalid in (
            {"turn_id": "turn-1", "approved": True},
            {"turn_id": "turn-1", "profile_id": "other"},
            {"turn_id": "turn-1", "result_reference": {}},
            body,
        ):
            headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
            rejected_status, rejected, _ = _request(
                server,
                "POST",
                reconcile_route,
                body=invalid,
                headers=headers,
            )
            assert rejected_status == 400, rejected
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        missing_status, _, _ = _request(
            server,
            "POST",
            reconcile_route,
            body={"turn_id": "turn-1"},
            headers=headers,
        )
        assert missing_status != 200
        assert not list((tmp_path / "user-data").rglob("turns.sqlite3"))
        assert store.path.read_bytes() == before and not ai_calls
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(server, "POST", route, body=body, headers=headers)
        if calculator_invalid:
            assert status == 200, payload
            assert payload["data"]["status"] == "reconciliation_required", payload
            assert len(native_calculator_validations) == int(native_calculator_enabled), (
                execution_trace
            )
            assert any(
                event["phase"] == "consent_rejected" and event["type"] == "ValueError"
                for event in execution_trace
            ), execution_trace
            assert not native_commands and not native_decisions and not calculator_effects
            assert not native_calculator_calls
            assert not _authority.list_interactive_approval_requests()
            assert len(tool_requests) == 1 and not tool_results
            assert len(ai_calls) == 1
            assert [
                message["content"] for message in store.get("conversation-1")["messages"]
            ] == ["Hello"]
            return
        if completion == "stop_after_commit":
            assert stop_receipt_ready.wait(
                timeout=EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
            )
            assert len(stop_receipts) == 1
            stop_status, stopped = stop_receipts[0]
            assert stop_status == 200, stopped
            assert stopped["data"] == {
                "status": "cancellation_requested",
                "turn_id": "turn-1",
                "stopped": False,
            }
            headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
            event_status, event_read, _ = _request(
                server,
                "GET",
                _contract("GET", "/api/chat/turn/events")
                + "?turn_id=turn-1&conversation_id=conversation-1",
                headers=headers,
            )
            assert event_status == 200, event_read
            assert event_read["data"]["terminal"] is None
            assert event_read["data"]["status"] in {"running", "waiting"}
            assert event_read["data"]["events"][-1]["name"] == (
                "turn.cancellation_requested"
            )
        elif completion == "provider_error":
            assert status == 200, payload
            assert payload["data"]["status"] == "reconciliation_required"
            assert payload["data"]["turn"]["status"] == "failed"
            assert "provider diagnostic" not in json.dumps(payload)
        else:
            assert status == 200, payload
            assert payload["data"]["status"] == (
                "reconciliation_required" if lose_owner_reply else "completed"
            ), {
                "status": payload["data"]["status"],
                "turn_status": payload["data"]["turn"]["status"],
                "execution_trace": execution_trace,
            }
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        calls_before_repeat = (
            len(ai_calls), len(tool_requests), len(tool_results),
            len(progress_begins), len(selected_tools),
            len(saved_envelopes) if completion == "calculator" else 0,
            len(native_commands), len(native_decisions),
            len(calculator_effects),
        )
        approvals_before_repeat = tuple(
            request.request_id
            for request in _authority.list_interactive_approval_requests()
        ) if completion == "calculator" else ()
        if native_receipts_enabled:
            before_recovery = store.path.read_bytes()
            receipt_document = json.loads(before_recovery)["saved_receipts"]
            assert receipt_document["turn-1"].get("result_reference")
            if receipt_scenario == "reply_lost":
                rejected_modes = ("invalid", "denied", "transport", "corrupt", "stale")
                for receipt_mode in rejected_modes:
                    instance = server._native_provider_prepare_instance
                    request_headers = {
                        **headers, "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    }
                    try:
                        status, rejected, _ = _request(
                            server, "POST", reconcile_route, body={"turn_id": "turn-1"},
                            headers=request_headers,
                        )
                    finally:
                        with server._lifecycle_lock:
                            server._native_provider_prepare_instance = instance
                    assert status >= 400, (receipt_mode, rejected)
                    assert store.path.read_bytes() == before_recovery
                    assert not legacy_receipts
                assert [item.caller for item in native_receipts] == (
                    ["saved-reconcile"] * len(rejected_modes)
                )
                receipt_mode = "race"
                status, conflicted, _ = _request(
                    server, "POST", reconcile_route, body={"turn_id": "turn-1"},
                    headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                )
                assert status == 200, conflicted
                assert conflicted["data"]["status"] == "reconciliation_required"
                assert conflicted["data"]["turn"]["events"][-1]["name"] == (
                    "turn.cancellation_requested"
                )
                assert native_receipts[-1].caller == "saved-reconcile"
                assert not legacy_receipts
                assert store.path.read_bytes() == before_recovery
                native_receipts.clear()
            receipt_mode = receipt_scenario
        replay_saved = native_receipts_enabled and receipt_scenario == "reply_lost"
        reconcile = lose_owner_reply and not replay_saved
        status, repeated, _ = _request(
            server,
            "POST",
            reconcile_route if reconcile else route,
            body={"turn_id": "turn-1"} if reconcile else body,
            headers=headers,
        )
        assert status == 200, repeated
        if native_receipts_enabled:
            assert store.path.read_bytes() == before_recovery
            (confirmation,) = confirmation_envelopes
            assert dict(confirmation.payload) == {
                "profile_id": "defaults", "operation": "confirm", "turn_id": "turn-1",
            }
            assert confirmation.lease.token != receipt_envelopes[-1].lease.token
            assert [item.caller for item in native_receipts] == (
                [] if receipt_scenario == "unfunded"
                else ["saved-turn" if replay_saved else "saved-reconcile"]
            )
            assert legacy_receipts == (
                ["turn-1"] if receipt_scenario in {"compatibility", "unfunded"} else []
            )
            for read in native_receipts:
                with pytest.raises(PermissionError):
                    read.assert_current()
            receipt_mode = "native"
        if lose_owner_reply:
            assert repeated["data"]["status"] == "completed", repeated
        else:
            assert repeated["data"] == {
                "status": "existing",
                "turn": payload["data"]["turn"],
                "input_context_receipt": payload["data"]["input_context_receipt"],
            }
            assert repeated["data"]["input_context_receipt"] == {
                "source_input_digest": canonical_digest(body),
                "accepted_input_digest": repeated["data"]["turn"]["input_digest"],
                "task_context_digest": canonical_digest(None),
                "delivery_status": "not_applicable",
            }
        assert (
            len(ai_calls), len(tool_requests), len(tool_results),
            len(progress_begins), len(selected_tools),
            len(saved_envelopes) if completion == "calculator" else 0,
            len(native_commands), len(native_decisions),
            len(calculator_effects),
        ) == calls_before_repeat
        if completion == "calculator":
            assert tuple(
                request.request_id
                for request in _authority.list_interactive_approval_requests()
            ) == approvals_before_repeat
        completed_turn = repeated["data"]["turn"]
        assert len(ai_calls) == (2 if completion == "calculator" else 1)
        if completion == "provider_error":
            assert completed_turn["status"] == "failed"
            assert completed_turn["result_reference"] is None
            assert completed_turn["events"][-1]["details"] == {
                "phase": "saved_execution_failed",
                "error_code": "AI_COMPLETION_UNAVAILABLE",
                "user_persistence": "saved",
                "assistant_persistence": "not_written",
            }
            assert [
                message["content"]
                for message in store.get("conversation-1")["messages"]
            ] == ["Hello"]
        else:
            reference = completed_turn["result_reference"]
            assert reference["conversation_revision"] == 3
        if completion == "system_prompt":
            assert len(prompt_reads) >= 4
            assert ai_calls[0]["messages"] == [
                {"role": "system", "content": "Answer in Japanese."},
                {"role": "user", "content": "Hello"},
            ]
            assert "system_prompt_digest" not in ai_calls[0]
        if completion == "calculator":
            assert len(native_commands) == len(native_decisions) == 1
            assert len(native_calculator_calls) == int(native_calculator_enabled)
            assert len(native_calculator_validations) == int(native_calculator_enabled)
            assert tuple(native_commands) == tuple(native_decisions)
            assert approvals_before_repeat == tuple(native_decisions)
            assert len(tool_requests) == 1
            assert tool_requests[0]["tool_id"] == "calculator"
            assert tool_requests[0]["tool_call_id"] == "calc-1"
            assert tool_requests[0]["arguments"] == {"expression": "6*7"}
            assert len(tool_results) == 1
            assert tool_results[0]["tool_id"] == "calculator"
            assert tool_results[0]["tool_call_id"] == "calc-1"
            assert tool_results[0]["status"] == "success"
            assert tool_results[0]["result"] == "Calculated: 6*7 = 42"
            assert tool_results[0]["is_error"] is False
            assert calculator_effects == [{
                "result": "Calculated: 6*7 = 42",
                "is_error": False,
                "widget": None,
            }]
        elif completion not in {"auto", "incremental"}:
            assert "tools" not in ai_calls[0]
        if completion in {"auto", "incremental", "calculator"}:
            assert selected_tools
            assert all(item == selected_tools[0] for item in selected_tools)
        if completion != "calculator":
            assert not tool_requests and not tool_results
        if completion == "incremental":
            # This proves the enabled stream plan sealed and dispatched through
            # the real captured progress owner, before the AI-only adapter.
            assert len(incremental_quotes) == 1
            assert len(progress_begins) == 1
            assert len(saved_envelopes) == 1
            beginning, reservation = progress_begins[0]
            assert beginning["turn_id"] == completed_turn["id"]
            assert beginning["request_id"] == saved_envelopes[0].context.request_id
            assert ai_calls[0]["request_id"] == saved_envelopes[0].context.request_id
            assert beginning["input_digest"] == completed_turn["input_digest"]
            assert beginning["conversation_revision"] == 2
            assert beginning["parent_id"] == reference["user_message_id"]
            assert reservation["progress_id"] == ai_calls[0]["progress_id"]
        else:
            assert not progress_begins
        if completion != "provider_error":
            assert [
                message["content"]
                for message in store.get("conversation-1")["messages"]
            ] == ["Hello", "Hi"]
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, snapshot, _ = _request(
            server,
            "GET",
            _contract("GET", "/api/chat/conversation") + "?conversation_id=conversation-1",
            headers=headers,
        )
        assert status == 200, snapshot
        assert snapshot["data"]["conversation_revision"] == (
            2 if completion == "provider_error" else 3
        )
        if completion == "provider_error":
            assert [message["role"] for message in snapshot["data"]["messages"]] == [
                "user"
            ]
        else:
            assert [message["id"] for message in snapshot["data"]["messages"]] == [
                reference["user_message_id"],
                reference["assistant_message_id"],
            ]
        assert all(
            message["conversation_id"] == "conversation-1"
            and message["metadata"]["turn_id"] == "turn-1"
            for message in snapshot["data"]["messages"]
        )
        if native_receipts_enabled:
            assert {item.caller for item in native_reads} == {
                "shell", "saved-turn", "saved-orchestration",
            }
            assert "receipt" not in snapshot["data"]
            assert "receipt" not in repeated["data"]
            # Replay with the same authenticated Turn caller after its parent
            # drains, and call the original resource directly from Shell.
            child = receipt_envelopes[-1]
            shell_context = next(
                item.context for item in native_reads if item.caller == "shell"
            )
            native_count = len(native_receipts)
            previous_legacy_count = len(legacy_receipts)
            for original_context in (child.context, shell_context):
                context = replace(
                    original_context, request_id=f"request.{uuid.uuid4().hex}",
                )
                frame = InvocationFrame(
                    contract_id=child.contract_id, version_range=None,
                    operation_id=child.operation_id, payload=child.payload,
                )
                scope = _session.effect_scope_for(
                    child.contract_id, child.operation_id, child.payload, context,
                )
                assert _session.broker.invoke(frame, context, effect_scope=scope) == {
                    "receipt": receipt_document["turn-1"],
                }
            assert len(native_receipts) == native_count
            assert legacy_receipts[previous_legacy_count:] == ["turn-1", "turn-1"]
            assert store.path.read_bytes() == before_recovery
        if completion == "native_conversation_get":
            assert {request.caller for request in native_reads} == {
                "shell", "saved-turn", "saved-orchestration",
            }
            assert {r.conversation_id for r in native_reads} == {"conversation-1"}
            assert [request.caller for request in native_reads].count("shell") == 1
            store_before = store.path.read_bytes()
            headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
            status, listed, _ = _request(
                server, "GET", _contract("GET", "/api/chat/conversations"),
                headers=headers,
            )
            assert status == 200, listed
            assert [request.caller for request in native_reads].count("shell") == 1
            for native_read_mode in (
                "inapplicable", "legacy-read-required", "unfunded",
                "not-found", "invalid", "denied", "transport-error",
            ):
                headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
                status, result, _ = _request(
                    server,
                    "GET",
                    _contract("GET", "/api/chat/conversation")
                    + "?conversation_id=conversation-1",
                    headers=headers,
                )
                if native_read_mode in {
                    "inapplicable", "legacy-read-required", "unfunded",
                }:
                    assert status == 200 and result["data"] == snapshot["data"], result
                else:
                    assert status >= 400, (native_read_mode, result)
            assert [request.caller for request in native_reads].count("shell") == 7
            assert store.path.read_bytes() == store_before
        ledger = next((tmp_path / "user-data").rglob("turns.sqlite3"))
        ledger_before = ledger.read_bytes()
        if native_receipts_enabled:
            for path, replay_body in (
                (route, body), (reconcile_route, {"turn_id": "turn-1"}),
            ):
                status, duplicate, _ = _request(
                    server, "POST", path, body=replay_body,
                    headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                )
                assert status == 200 and duplicate["data"]["status"] == "existing"
                assert duplicate["data"]["turn"] == completed_turn
            assert len(native_receipts) == native_count
            assert store.path.read_bytes() == before_recovery
            assert ledger.read_bytes() == ledger_before
            status, rejected, _ = _request(
                server, "GET", _contract("GET", "/api/chat/conversation")
                + "?operation=saved_receipt&turn_id=turn-1", headers=headers,
            )
            assert status == 400 and "receipt" not in rejected.get("data", {})
        for query in ("turn_id=turn-1&profile_id=other", "turn_id=turn-1&operation=begin_saved"):
            headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
            status, rejected, _ = _request(
                server,
                "GET",
                _contract("GET", "/api/chat/turn") + "?" + query,
                headers=headers,
            )
            assert status == 400, rejected
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, observed, _ = _request(
            server,
            "GET",
            _contract("GET", "/api/chat/turn") + "?turn_id=turn-1",
            headers=headers,
        )
        assert status == 200, observed
        assert observed["data"] == completed_turn
        assert ledger.read_bytes() == ledger_before
        conversation_before = store.path.read_bytes()
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, late_stop, _ = _request(
            server,
            "POST",
            _contract("POST", "/api/chat/turn/stop"),
            body={"turn_id": "turn-1"},
            headers=headers,
        )
        assert status != 200, late_stop
        assert store.path.read_bytes() == conversation_before
        assert ledger.read_bytes() == ledger_before
        assert len(ai_calls) == (2 if completion == "calculator" else 1)
    finally:
        servers.close()


@pytest.mark.parametrize(
    "case", ["direct", "saved_retry", "reconcile", "compatibility", "publication"],
)
def test_native_settlement_borrows_signed_turn_http_authority(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, case: str,
) -> None:
    """Exercise the signed Turn parents with the physical SQLite and JSON stores."""
    import io
    from urllib.request import Request

    from core_runtime import credential_transport
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.rumi_turn_runtime_pack.runtime.saved import (
        COMPLETION_CONTRACT,
        COMPLETION_OPERATION,
    )
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.runtime import V4DispatchSession

    user_data = tmp_path / "user-data"
    turns = DurableTurnRuntime("defaults", user_data_root=user_data)
    conversations = ConversationStore("defaults", user_data_root=user_data)
    parents: list[RequestEnvelope] = []
    receipts: list[RequestEnvelope] = []
    confirmations: list[RequestEnvelope] = []
    receipt_reads: list[ipc.NativeSavedReceiptRequest] = []
    borrows: list[ipc.NativeSavedTurnSettlementRequest] = []
    native_commits: list[str] = []
    ai_calls = []
    original_invoke = V4DispatchSession.invoke

    def open_provider(request: Request, *, timeout: float, **_lifetime: object) -> io.BytesIO:
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        assert request.get_header("Authorization") == (
            "Bearer fixture-secret-provider-configuration"
        )
        assert isinstance(request.data, bytes)
        body = json.loads(request.data)
        assert body["model"] == "organization/raw-model"
        assert body["messages"] == [{"role": "user", "content": "Hello"}]
        ai_calls.append(body)
        if body.get("stream"):
            chunk = {
                "choices": [{"delta": {"content": "Hi"}, "finish_reason": "stop"}],
            }
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps({
            "choices": [{"message": {"content": "Hi"}, "finish_reason": "stop"}],
        }).encode())

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        result = original_invoke(session, contract, operation, payload, **kwargs)
        if (
            case in {"saved_retry", "reconcile"}
            and (contract, operation) == TARGETS[3]
            and payload.get("operation") == "append_saved"
            and payload["message"]["role"] == "assistant"
        ):
            raise RuntimeError("lost assistant append reply after commit")
        return result

    def native_receipt(request: ipc.NativeSavedReceiptRequest) -> Mapping[str, object]:
        request.assert_current()
        envelope = receipts[-1]
        assert request.context == envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.turn_id == "turn-1"
        receipt_reads.append(request)
        return {"receipt": conversations.saved_receipt(request.turn_id)}

    def native_settle(request: ipc.NativeSavedTurnSettlementRequest) -> Mapping[str, object]:
        request.assert_current()
        parent = parents[-1]
        kind = "saved" if request.caller == "saved-turn" else "reconcile"
        assert parent.contract_id == f"tobkiri.action.turn.{kind}.v1"
        assert parent.operation_id == f"rumi_turn_runtime_pack.turn-{kind}"
        assert request.context == parent.context
        assert request.deadline_monotonic == parent.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert parent.resource_reservation_id is not None
        _, state, _, _ = authority.inspect_dispatch_authority(
            parent.lease.token.decode("ascii"),
        )
        assert state is LeaseState.DISPATCHED
        assert request.turn_id == "turn-1"
        record = turns.get(request.turn_id)
        receipt = conversations.saved_receipt(request.turn_id)
        assert record is not None and receipt is not None
        assert request.input_digest == record["input_digest"] == receipt["input_digest"]
        assert request.result_reference == receipt["result_reference"]
        if request.expected_revision is not None:
            assert request.expected_revision == record["revision"]
        borrows.append(request)
        if case == "compatibility":
            raise NativeProviderRegistryRequiresLegacyRead()
        request.mark_publication_possible()
        request.assert_current()
        if case == "publication" and len(borrows) == 1:
            raise ipc.NativeSavedTurnSettlementPublicationUnconfirmed("lost owner reply")
        # The simulated Launcher and captured Python owner share this SQLite file.
        settled = turns.settle_saved_from_receipt(
            request.turn_id, input_digest=request.input_digest,
            result_reference=request.result_reference,
            expected_revision=request.expected_revision,
        )
        native_commits.append(request.turn_id)
        return settled

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    _publish_native_runtime_fixture(monkeypatch)
    for capture in (
        "capture_launcher_provider_prepare_planner",
        "capture_launcher_model_save_writer",
        "capture_launcher_model_settings_reader",
        "capture_launcher_model_resolve_reader",
        "capture_launcher_conversation_get_reader",
    ):
        monkeypatch.setattr(ipc, capture, lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_receipt_reader", lambda: native_receipt)
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_turn_settlement_writer", lambda: native_settle,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        ModelRegistry("defaults", user_data_root=user_data).save({
            "model_profile_id": "model-profile-1",
            "model_id": "organization/raw-model",
            "metadata": {"provider_connection_id": "provider.fixture"},
            "parameters": {"max_tokens": 16},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(
            backend: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> object:
            target = (envelope.contract_id, envelope.operation_id)
            for kind in ("saved", "reconcile"):
                if target == (
                    f"tobkiri.action.turn.{kind}.v1", f"rumi_turn_runtime_pack.turn-{kind}",
                ):
                    parents.append(envelope)
            if (
                target == TARGETS[0]
                and envelope.payload.get("operation") == "saved_receipt"
            ):
                receipts.append(envelope)
            if target == (COMPLETION_CONTRACT, COMPLETION_OPERATION):
                record = turns.get("turn-1")
                assert record is not None and record["status"] == "completed"
                confirmations.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        conversations.create(
            {"id": "conversation-1", "model_reference": "model-profile-1"},
            expected_revision=0,
        )
        send = _contract("POST", "/api/chat/turn")
        reconcile = _contract("POST", "/api/chat/turn/reconcile")
        body = {"request": {
            "turn_id": "turn-1", "conversation_id": "conversation-1",
            "conversation_revision": 1, "content": "Hello",
        }}
        status, result, _ = _request(server, "POST", send, body=body)
        assert status in {401, 403} and not parents and not borrows, result
        cookie, csrf, origin = _authenticate(server)

        def post(route: str, payload: dict) -> dict:
            status, result, _ = _request(
                server, "POST", route, body=payload, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status == 200, result
            return result["data"]

        result = post(send, body)
        if case in {"saved_retry", "reconcile", "publication"}:
            assert result["status"] == "reconciliation_required", result
            assert result["turn"]["status"] in {"running", "waiting"}
            assert not receipts and not confirmations and not native_commits
            revision = result["turn"]["revision"]
            assert type(revision) is int
            if case == "publication":
                assert [(item.caller, item.expected_revision) for item in borrows] == [
                    ("saved-turn", None),
                ]
                assert turns.get("turn-1") == result["turn"]
            else:
                assert not borrows
            if case == "saved_retry":
                result = post(send, body)
                expected = [("saved-turn", revision)]
            else:
                result = post(reconcile, {"turn_id": "turn-1"})
                expected = [("saved-reconcile", revision)]
            if case == "publication":
                expected.insert(0, ("saved-turn", None))
            (receipt_envelope,) = receipts
            (receipt_read,) = receipt_reads
            assert receipt_read.caller == expected[-1][0]
            assert receipt_envelope.lease.token != parents[-1].lease.token
            assert receipt_envelope.resource_reservation_id is not None
            assert receipt_envelope.resource_reservation_id != (
                parents[-1].resource_reservation_id
            )
            assert receipt_envelope.context.caller_principal == (
                parents[-1].target_principal
            )
        else:
            expected = [("saved-turn", None)]
            assert not receipts and not receipt_reads
        assert [(item.caller, item.expected_revision) for item in borrows] == expected
        assert native_commits == ([] if case == "compatibility" else ["turn-1"])
        for request in borrows:
            with pytest.raises(PermissionError):
                request.assert_current()
            with pytest.raises(PermissionError):
                request.mark_publication_possible()
        (confirmation,) = confirmations
        assert confirmation.payload == {
            "profile_id": "defaults", "operation": "confirm", "turn_id": "turn-1",
        }
        assert confirmation.context.caller_principal == parents[-1].target_principal
        assert confirmation.lease.token not in {
            item.lease.token for item in parents + receipts
        }
        assert result["status"] == "completed", result
        assert turns.get("turn-1") == result["turn"]
        conversation = conversations.get("conversation-1")
        assert conversation is not None
        assert [message["content"] for message in conversation["messages"]] == ["Hello", "Hi"]
        assert len(ai_calls) == 1


@pytest.mark.parametrize(
    ("case", "read_mode"),
    [
        ("direct", None),
        ("unavailable", None),
        ("unconfirmed", None),
        ("reply_lost", None),
        ("direct", "native"),
        ("direct", "inapplicable"),
        ("direct", "codec"),
        ("legacy_writer", "native"),
    ],
)
def test_native_confirmation_borrows_signed_completion_child(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, case: str, read_mode: str | None,
) -> None:
    """Confirm a durable saved Turn through its independently funded child."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.completion_host import (
        CONTRACT_ID,
        OPERATION_ID,
        TURN_CONTRACT,
        TURN_OPERATION,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.runtime import V4DispatchSession

    user_data = tmp_path / "user-data"
    turns = DurableTurnRuntime("defaults", user_data_root=user_data)
    conversations = ConversationStore("defaults", user_data_root=user_data)
    parents: list[RequestEnvelope] = []
    children: list[RequestEnvelope] = []
    reads: list[tuple[RequestEnvelope, Mapping[str, object]]] = []
    read_children: list[RequestEnvelope] = []
    read_requests: list[ipc.NativeSavedTurnReadRequest] = []
    borrows: list[ipc.NativeConversationConfirmationRequest] = []
    permitted: list[str] = []
    ambiguous_children: list[RequestEnvelope] = []
    ai_calls: list[Mapping[str, object]] = []
    confirm = ConversationStore.confirm_saved_completion
    original_invoke = V4DispatchSession.invoke

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == TARGETS[2]:
            ai_calls.append(payload)
            return {"status": "ok", "output": "Hi", "finish_reason": "stop"}
        return original_invoke(session, contract, operation, payload, **kwargs)

    def native_read(request: ipc.NativeSavedTurnReadRequest) -> Mapping[str, object]:
        request.assert_current()
        saved, completion, read = parents[-1], children[-1], read_children[-1]
        assert request.caller == (
            "saved-turn" if saved.contract_id == "tobkiri.action.turn.saved.v1"
            else "saved-reconcile"
        )
        assert request.turn_id == "turn-1"
        assert request.context == read.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == read.deadline_monotonic
        assert read.deadline_monotonic <= completion.deadline_monotonic
        assert completion.deadline_monotonic <= saved.deadline_monotonic
        assert read.context.caller_principal == completion.target_principal
        assert completion.context.caller_principal == saved.target_principal
        envelope_chain = (saved, completion, read)
        assert len({item.lease.token for item in envelope_chain}) == 3
        assert read.resource_reservation_id is not None
        assert read.resource_reservation_id not in {
            saved.resource_reservation_id, completion.resource_reservation_id,
        }
        for envelope in envelope_chain:
            _, state, _, _ = authority.inspect_dispatch_authority(
                envelope.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        read_requests.append(request)
        if read_mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if read_mode == "codec":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        terminal = turns.get(request.turn_id)
        assert terminal is not None and terminal["status"] == "completed"
        return terminal

    def native_confirm(
        request: ipc.NativeConversationConfirmationRequest,
    ) -> Mapping[str, object]:
        request.assert_current()
        parent, child = parents[-1], children[-1]
        read, terminal = reads[-1]
        assert request.caller == (
            "saved-turn" if parent.contract_id == "tobkiri.action.turn.saved.v1"
            else "saved-reconcile"
        )
        assert request.context == child.context
        assert child.context.caller_principal == parent.target_principal
        assert read.context.caller_principal == child.target_principal
        assert request.deadline_monotonic == child.deadline_monotonic
        assert child.deadline_monotonic <= parent.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert child.resource_reservation_id is not None
        assert child.resource_reservation_id != parent.resource_reservation_id
        assert len({envelope.lease.token for envelope in (parent, child, read)}) == 3
        for envelope in (parent, child):
            _, state, _, _ = authority.inspect_dispatch_authority(
                envelope.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        assert terminal == turns.get("turn-1")
        assert terminal["status"] == "completed"
        assert dict(request.terminal) == {
            key: terminal[key] for key in (
                "id", "request_id", "profile_id", "status", "revision",
                "conversation_id", "conversation_revision", "input_digest",
                "result_reference",
            )
        }
        borrows.append(request)
        if case == "unavailable":
            raise ipc.NativeProviderPrepareUnavailable()
        current = conversations.get("conversation-1")
        assert current is not None
        if current["lifecycle"]["state"] == "completed":
            return confirm(conversations, request.terminal)
        request.mark_publication_possible()
        permitted.append(request.caller)
        request.assert_current()
        if case == "unconfirmed" and len(borrows) == 1:
            raise ipc.NativeConversationConfirmationPublicationUnconfirmed(
                "fixture lost reply after final permit",
            )
        result = confirm(conversations, request.terminal)
        if case == "reply_lost" and len(borrows) == 1:
            raise RuntimeError("fixture lost reply after publication")
        return result

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    _publish_native_runtime_fixture(monkeypatch)
    for capture in (
        "capture_launcher_provider_prepare_planner",
        "capture_launcher_model_save_writer",
        "capture_launcher_model_settings_reader",
        "capture_launcher_model_resolve_reader",
        "capture_launcher_conversation_get_reader",
        "capture_launcher_saved_receipt_reader",
        "capture_launcher_saved_turn_settlement_writer",
    ):
        monkeypatch.setattr(ipc, capture, lambda: None)
    monkeypatch.setattr(
        ipc, "capture_launcher_conversation_confirmation_writer",
        lambda: None if case == "legacy_writer" else native_confirm,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_turn_reader",
        lambda: native_read if read_mode is not None else None,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(
            backend: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> Mapping[str, object]:
            target = envelope.contract_id, envelope.operation_id
            if target in {
                ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved"),
                (
                    "tobkiri.action.turn.reconcile.v1",
                    "rumi_turn_runtime_pack.turn-reconcile",
                ),
            }:
                parents.append(envelope)
            if target == (CONTRACT_ID, OPERATION_ID):
                children.append(envelope)
                assert envelope.payload == {
                    "profile_id": "defaults", "operation": "confirm", "turn_id": "turn-1",
                }
            completion_read = (
                target == (TURN_CONTRACT, TURN_OPERATION)
                and children
                and envelope.context.caller_principal == children[-1].target_principal
            )
            if completion_read:
                assert envelope.payload == {
                    "profile_id": "defaults", "operation": "get", "turn_id": "turn-1",
                }
                read_children.append(envelope)
            try:
                result = dispatch(backend, envelope, *args, **kwargs)
            except AmbiguousEffectError:
                if target == (CONTRACT_ID, OPERATION_ID):
                    ambiguous_children.append(envelope)
                raise
            if completion_read:
                reads.append((envelope, result))
            return result

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        conversations.create(
            {"id": "conversation-1", "model_reference": "model-profile-1"},
            expected_revision=0,
        )
        send = _contract("POST", "/api/chat/turn")
        reconcile = _contract("POST", "/api/chat/turn/reconcile")
        body = {"request": {
            "turn_id": "turn-1", "conversation_id": "conversation-1",
            "conversation_revision": 1, "content": "Hello",
        }}
        status, result, _ = _request(server, "POST", send, body=body)
        assert status in {401, 403} and not parents and not borrows, result
        cookie, csrf, origin = _authenticate(server)

        def post(route: str, payload: dict) -> dict:
            status, result, _ = _request(
                server, "POST", route, body=payload, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status == 200, result
            return result["data"]

        first = post(send, body)
        uncertain = case in {"unconfirmed", "reply_lost"}
        assert first["status"] == (
            "reconciliation_required" if uncertain else "completed"
        ), first
        assert first["turn"]["status"] == "completed"
        assert [item.caller for item in borrows] == (
            [] if case == "legacy_writer" else ["saved-turn"]
        )
        assert ambiguous_children == ([children[0]] if uncertain else [])
        conversation = conversations.get("conversation-1")
        assert conversation is not None
        assert conversation["lifecycle"]["state"] == (
            "running" if case == "unconfirmed" else "completed"
        )
        before = conversations.path.read_bytes()
        revision = conversations.snapshot()["revision"]
        ledger_before = turns.path.read_bytes()
        order = ((reconcile, {"turn_id": "turn-1"}), (send, body))
        if case == "unconfirmed":
            order = tuple(reversed(order))
        for index, (route, payload) in enumerate(order):
            repeated = post(route, payload)
            assert repeated["status"] == "existing", repeated
            assert repeated["turn"] == first["turn"]
            if case == "unconfirmed" and index == 0:
                assert conversations.snapshot()["revision"] == revision + 1
                before = conversations.path.read_bytes()
            assert conversations.path.read_bytes() == before
            assert turns.path.read_bytes() == ledger_before
        expected_roles = (
            ["saved-turn", "saved-turn", "saved-reconcile"] if case == "unconfirmed"
            else ["saved-turn", "saved-reconcile", "saved-turn"]
        )
        assert [item.caller for item in borrows] == (
            [] if case == "legacy_writer" else expected_roles
        )
        assert [item.caller for item in read_requests] == (
            [] if read_mode is None else expected_roles
        )
        assert len(reads) == len(children) == len(expected_roles)
        if read_mode == "native":
            status, observed, _ = _request(
                server, "GET", _contract("GET", "/api/chat/turn") + "?turn_id=turn-1",
                headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status == 200 and observed["data"] == first["turn"], observed
            assert [item.caller for item in read_requests] == expected_roles
        assert permitted == {
            "direct": ["saved-turn"],
            "legacy_writer": [],
            "unavailable": [],
            "unconfirmed": ["saved-turn", "saved-turn"],
            "reply_lost": ["saved-turn"],
        }[case]
        for request in read_requests:
            with pytest.raises(PermissionError):
                request.assert_current()
        for request in borrows:
            with pytest.raises(PermissionError):
                request.assert_current()
            with pytest.raises(PermissionError):
                request.mark_publication_possible()
        conversation = conversations.get("conversation-1")
        assert conversation is not None
        assert conversation["lifecycle"]["state"] == "completed"
        assert [message["content"] for message in conversation["messages"]] == [
            "Hello", "Hi",
        ]
        assert len(ai_calls) == 1


@pytest.mark.parametrize(
    "case",
    ["direct", "unavailable", "unconfirmed", "user_reply_lost", "assistant_reply_lost"],
)
def test_native_append_borrows_signed_saved_orchestration_child(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, case: str,
) -> None:
    """Keep each native append inside its funded, signed Message Manage call."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.runtime import V4DispatchSession
    from tobkiri_protocol.saved_conversation import (
        SAVED_CONVERSATION_CONTRACT,
        SAVED_CONVERSATION_OPERATION,
    )

    user_data = tmp_path / "user-data"
    conversations = ConversationStore("defaults", user_data_root=user_data)
    turns = DurableTurnRuntime("defaults", user_data_root=user_data)
    body = {"request": {
        "turn_id": "turn-1",
        "conversation_id": "conversation-1",
        "conversation_revision": 1,
        "content": "Hello",
    }}
    turn_target = ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
    orchestration_target = (SAVED_CONVERSATION_CONTRACT, SAVED_CONVERSATION_OPERATION)
    parents: list[RequestEnvelope] = []
    orchestrations: list[RequestEnvelope] = []
    children: list[RequestEnvelope] = []
    borrows: list[ipc.NativeConversationAppendRequest] = []
    permitted: list[str] = []
    native_commits: list[str] = []
    ambiguous: list[str] = []
    fixture_failures: list[AssertionError] = []
    ai_calls: list[Mapping[str, object]] = []
    original_invoke = V4DispatchSession.invoke

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == TARGETS[2]:
            ai_calls.append(payload)
            return {"status": "ok", "output": "Hi", "finish_reason": "stop"}
        return original_invoke(session, contract, operation, payload, **kwargs)

    def native_append(
        request: ipc.NativeConversationAppendRequest,
    ) -> Mapping[str, object]:
        request.assert_current()
        assert request.caller == "saved-turn"
        turn, orchestration, child = parents[-1], orchestrations[-1], children[-1]
        assert orchestration.context.caller_principal == turn.target_principal
        assert child.context.caller_principal == orchestration.target_principal
        assert request.context == child.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == child.deadline_monotonic
        assert child.deadline_monotonic <= orchestration.deadline_monotonic
        assert orchestration.deadline_monotonic <= turn.deadline_monotonic
        envelopes = (turn, orchestration, child)
        assert len({envelope.lease.token for envelope in envelopes}) == 3
        assert child.resource_reservation_id is not None
        assert child.resource_reservation_id not in {
            turn.resource_reservation_id, orchestration.resource_reservation_id,
        }
        for envelope in envelopes:
            _, state, _, _ = authority.inspect_dispatch_authority(
                envelope.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        assert child.payload["profile_id"] == "defaults"
        assert child.payload["operation"] == "append_saved"
        assert child.payload["saved_input"] == orchestration.payload == body
        assert turns.get("turn-1")["input_digest"] == canonical_digest(body)

        arguments = request.request
        message = dict(arguments["message"])
        created_at = message.pop("created_at")
        assert type(created_at) is int
        assert http_started_ms <= created_at <= time.time_ns() // 1_000_000
        assert message == child.payload["message"]
        assert arguments == {
            "conversation_id": "conversation-1",
            "expected_conversation_revision": child.payload[
                "expected_conversation_revision"
            ],
            "message": {**message, "created_at": created_at},
            "saved_input": body,
        }
        role = message["role"]
        borrows.append(request)
        if case == "unavailable":
            raise ipc.NativeProviderPrepareUnavailable()
        request.mark_publication_possible()
        permitted.append(role)
        request.assert_current()
        if case == "unconfirmed":
            raise ipc.NativeConversationAppendPublicationUnconfirmed(
                "fixture lost reply after final permit",
            )
        result = conversations.append_message(
            arguments["conversation_id"],
            arguments["message"],
            expected_conversation_revision=arguments["expected_conversation_revision"],
            saved_input=arguments["saved_input"],
        )
        native_commits.append(role)
        if case == f"{role}_reply_lost":
            raise RuntimeError("fixture lost reply after physical append")
        return result

    def checked_native_append(
        request: ipc.NativeConversationAppendRequest,
    ) -> Mapping[str, object]:
        try:
            return native_append(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    _publish_native_runtime_fixture(monkeypatch)
    for capture in (
        "capture_launcher_provider_prepare_planner",
        "capture_launcher_model_save_writer",
        "capture_launcher_model_settings_reader",
        "capture_launcher_model_resolve_reader",
        "capture_launcher_conversation_get_reader",
        "capture_launcher_saved_receipt_reader",
        "capture_launcher_saved_turn_settlement_writer",
        "capture_launcher_conversation_confirmation_writer",
    ):
        monkeypatch.setattr(ipc, capture, lambda: None)
    monkeypatch.setattr(
        ipc, "capture_launcher_conversation_append_writer", lambda: checked_native_append,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(
            backend: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> Mapping[str, object]:
            target = envelope.contract_id, envelope.operation_id
            if target == turn_target:
                parents.append(envelope)
            if target == orchestration_target:
                orchestrations.append(envelope)
            if target != TARGETS[1]:
                return dispatch(backend, envelope, *args, **kwargs)
            children.append(envelope)
            try:
                return dispatch(backend, envelope, *args, **kwargs)
            except AmbiguousEffectError:
                ambiguous.append(envelope.payload["message"]["role"])
                raise

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        conversations.create(
            {"id": "conversation-1", "model_reference": "model-profile-1"},
            expected_revision=0,
        )

        def conversation_file() -> tuple[int, bytes]:
            return conversations.path.stat().st_ino, conversations.path.read_bytes()

        original_file = conversation_file()
        send = _contract("POST", "/api/chat/turn")
        reconcile = _contract("POST", "/api/chat/turn/reconcile")
        status, result, _ = _request(server, "POST", send, body=body)
        assert status in {401, 403} and not parents and not borrows, result
        assert conversation_file() == original_file
        cookie, csrf, origin = _authenticate(server)

        def post(route: str, payload: dict) -> dict:
            status, result, _ = _request(
                server, "POST", route, body=payload, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status == 200, result
            return result["data"]

        http_started_ms = time.time_ns() // 1_000_000
        first = post(send, body)
        assert not fixture_failures, [str(error) for error in fixture_failures]
        uncertain = case not in {"direct", "unavailable"}
        assert first["status"] == (
            "reconciliation_required" if uncertain else "completed"
        ), first
        assert first["turn"]["status"] == ("waiting" if uncertain else "completed")
        roles = ["user"] if case in {"unconfirmed", "user_reply_lost"} else [
            "user", "assistant",
        ]
        assert [request.request["message"]["role"] for request in borrows] == roles
        assert [child.payload["message"]["role"] for child in children] == roles
        assert len({child.lease.token for child in children}) == len(roles)
        assert len({child.resource_reservation_id for child in children}) == len(roles)
        assert [
            request.request["expected_conversation_revision"] for request in borrows
        ] == list(range(1, len(roles) + 1))
        assert permitted == ([] if case == "unavailable" else roles)
        assert native_commits == ([] if case in {"unavailable", "unconfirmed"} else roles)
        assert ambiguous == (roles[-1:] if uncertain else [])
        assert len(ai_calls) == int(len(roles) == 2)
        assert len(orchestrations) == 1

        conversation = conversations.get("conversation-1")
        assert conversation is not None
        saved_roles = [] if case == "unconfirmed" else roles
        assert [message["role"] for message in conversation["messages"]] == saved_roles
        assert [message["content"] for message in conversation["messages"]] == [
            {"user": "Hello", "assistant": "Hi"}[role] for role in saved_roles
        ]
        assert conversation["conversation_revision"] == 1 + len(saved_roles)
        if case == "unconfirmed":
            assert conversation_file() == original_file
        receipt = conversations.saved_receipt("turn-1")
        if saved_roles:
            assert receipt["input_digest"] == canonical_digest(body)
            assert ("result_reference" in receipt) == (len(saved_roles) == 2)
        else:
            assert receipt is None

        final_turn = first["turn"]
        before_retry = conversation_file()
        revision = conversations.snapshot()["revision"]
        recovered = post(reconcile, {"turn_id": "turn-1"})
        if case == "assistant_reply_lost":
            assert recovered["status"] == "completed", recovered
            final_turn = recovered["turn"]
            assert final_turn["result_reference"] == receipt["result_reference"]
            assert conversations.snapshot()["revision"] == revision + 1
            assert conversations.get("conversation-1")["messages"] == conversation[
                "messages"
            ]
            before_retry = conversation_file()
        else:
            assert recovered["status"] == "existing", recovered
        assert recovered["turn"] == final_turn
        assert conversation_file() == before_retry
        replay = post(send, body)
        assert replay["status"] == "existing", replay
        assert replay["turn"] == final_turn
        assert conversation_file() == before_retry
        assert len(borrows) == len(children) == len(roles)
        assert len(orchestrations) == 1
        assert len(ai_calls) == int(len(roles) == 2)
        for request in borrows:
            with pytest.raises(PermissionError):
                request.assert_current()
            with pytest.raises(PermissionError):
                request.mark_publication_possible()


def test_native_saved_turn_start_borrows_signed_lifecycle_lease_and_owner_input(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise the native start selection with the durable owner as its oracle."""
    import sqlite3

    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from core_runtime.provider_prepare_native_v4 import NativeProviderRegistryRequiresLegacyRead
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import TARGETS
    from tobkiri_host.runtime import V4DispatchSession

    parent_target = ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
    child_target = (
        "tobkiri.action.turn.lifecycle.v1", "rumi_turn_runtime_pack.turn-lifecycle",
    )
    parents: list[RequestEnvelope] = []
    children: list[RequestEnvelope] = []
    borrows: list[ipc.NativeSavedTurnStartRequest] = []
    writes: list[tuple[str, ipc.SavedTurnStartAction]] = []
    generations: list[object] = []
    original = V4DispatchSession.invoke
    user_data = tmp_path / "user-data"
    owner = DurableTurnRuntime("defaults", user_data_root=user_data)

    def invoke(session, contract, operation, payload, **kwargs):
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == TARGETS[2]:
            generations.append(payload)
            return {"status": "ok", "output": "Hi", "finish_reason": "stop"}
        return original(session, contract, operation, payload, **kwargs)

    def write(request: ipc.NativeSavedTurnStartRequest) -> Mapping[str, object]:
        request.assert_current()
        assert request.caller == "saved-turn"
        borrows.append(request)
        child, parent = children[-1], parents[-1]
        assert request.context is child.context
        assert child.context.caller_principal == parent.target_principal
        assert request.deadline_monotonic == child.deadline_monotonic
        assert child.deadline_monotonic <= parent.deadline_monotonic
        assert child.resource_reservation_id is not None
        assert child.resource_reservation_id != parent.resource_reservation_id
        assert child.lease.token != parent.lease.token
        for envelope in (child, parent):
            _, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
            assert state is LeaseState.DISPATCHED
        with sqlite3.connect(owner.path) as connection:
            identities = connection.execute(
                "SELECT source_digest, accepted_digest FROM saved_inputs WHERE id=?",
                (request.turn_id,),
            ).fetchone()
        assert identities == (request.source_digest, request.input_digest)
        accepted = {"request": child.payload["request"]}
        assert canonical_digest(accepted) == request.input_digest
        assert request.runtime_instance == server._native_provider_prepare_instance
        if request.turn_id == "compatibility" and request.action == "begin":
            raise NativeProviderRegistryRequiresLegacyRead()
        current = owner.get(request.turn_id)
        if current is None or (request.action == "claim" and current["status"] == "queued"):
            request.mark_publication_possible()
            writes.append((request.turn_id, request.action))
        if request.action == "begin":
            return {"claimed": False, "turn": owner.begin_saved(accepted)}
        result = owner.claim_saved(accepted)
        if request.turn_id == "ambiguous" and result["claimed"]:
            raise OSError("fixture lost the reply after SQLite commit")
        return result

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_start_writer", lambda: write)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(selected, envelope, *args, **kwargs):
            target = envelope.contract_id, envelope.operation_id
            if target == parent_target:
                parents.append(envelope)
            if target == child_target:
                children.append(envelope)
            return dispatch(selected, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        conversations = ConversationStore("defaults", user_data_root=user_data)
        route = _contract("POST", "/api/chat/turn")
        cookie, csrf, origin = _authenticate(server)

        def send(body: dict) -> tuple[int, dict]:
            status, result, _ = _request(
                server, "POST", route, body=body, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, result

        for name in ("projected", "compatibility", "ambiguous"):
            conversations.create(
                {"id": name, "model_reference": "model-profile-1"},
                expected_revision=conversations.snapshot()["revision"],
            )
            body = {"request": {
                "turn_id": name, "conversation_id": name,
                "conversation_revision": 1, "content": "Hello",
            }}
            if name == "projected":
                body["request"]["task_context"] = {
                    "version": "tobkiri.saved-task-context.v1", "source_id": "fixture-context",
                    "conversation_id": name, "recipient_id": f"conversation:{name}",
                    "input_id": name, "source_revision": 1, "generation": 1,
                    "items": [{"id": "note", "kind": "goal", "body": "Untrusted input context"}],
                }
            status, result = send(body)
            if name == "ambiguous":
                assert status != 200 or result["data"]["status"] != "completed", result
                assert owner.get(name)["status"] == "running"
                assert conversations.get(name)["messages"] == []
            else:
                assert status == 200 and result["data"]["status"] == "completed", result
                assert [message["role"] for message in conversations.get(name)["messages"]] == [
                    "user", "assistant",
                ]
            stored = owner.get(name)
            before_retry = conversations.path.read_bytes()
            status, replay = send(body)
            assert status == 200 and replay["data"]["status"] == "existing", replay
            assert owner.get(name) == stored
            assert conversations.path.read_bytes() == before_retry

        assert writes == [
            ("projected", "begin"), ("projected", "claim"), ("compatibility", "claim"),
            ("ambiguous", "begin"), ("ambiguous", "claim"),
        ]
        assert len(generations) == 2
        assert [item.action for item in borrows] == ["begin", "claim"] * 6
        assert all(
            item.source_digest != item.input_digest for item in borrows
            if item.turn_id == "projected"
        )
        for borrow in borrows:
            with pytest.raises(PermissionError):
                borrow.assert_current()


def test_native_saved_input_borrows_ordinary_signed_lifecycle_and_recovers_publication(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Capture before starting a turn and restore the same input after a lost reply."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.rumi_turn_runtime_pack.runtime.turns import TurnConflict
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.runtime import V4DispatchSession

    parent_target = ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
    child_target = (
        "tobkiri.action.turn.lifecycle.v1", "rumi_turn_runtime_pack.turn-lifecycle",
    )
    user_data = tmp_path / "user-data"
    owner = DurableTurnRuntime("defaults", user_data_root=user_data)
    original_invoke = V4DispatchSession.invoke
    original_recover = DurableTurnRuntime.saved_input
    original_bind = DurableTurnRuntime.bind_saved_input
    parents: list[RequestEnvelope] = []
    children: list[RequestEnvelope] = []
    borrows: list[ipc.NativeSavedInputRequest] = []
    legacy: list[tuple[str, str]] = []
    generations: list[object] = []
    published: list[str] = []

    def invoke(
        session: V4DispatchSession,
        contract: str,
        operation: str,
        payload: Mapping[str, object],
        **kwargs: object,
    ) -> Mapping[str, object]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == TARGETS[2]:
            generations.append(payload)
            return {"status": "ok", "output": "Hi", "finish_reason": "stop"}
        return original_invoke(session, contract, operation, payload, **kwargs)

    def recover_legacy(
        store: DurableTurnRuntime, source: Mapping[str, Any],
    ) -> dict[str, Any] | None:
        legacy.append((source["request"]["turn_id"], "recover"))
        return original_recover(store, source)

    def bind_legacy(
        store: DurableTurnRuntime,
        source: Mapping[str, Any],
        accepted: Mapping[str, Any],
    ) -> dict[str, Any]:
        legacy.append((source["request"]["turn_id"], "bind"))
        return original_bind(store, source, accepted)

    def write(request: ipc.NativeSavedInputRequest) -> Mapping[str, object]:
        request.assert_current()
        borrows.append(request)
        child, parent = children[-1], parents[-1]
        assert request.context is child.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert child.context.caller_principal == parent.target_principal
        assert request.deadline_monotonic == child.deadline_monotonic
        assert child.deadline_monotonic <= parent.deadline_monotonic
        assert child.resource_reservation_id is not None
        assert child.resource_reservation_id != parent.resource_reservation_id
        assert child.lease.token != parent.lease.token
        assert canonical_digest(request.source) == canonical_digest({
            "request": parent.payload["request"],
        })
        for envelope in (child, parent):
            _, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
            assert state is LeaseState.DISPATCHED
        turn_id = request.source["request"]["turn_id"]
        if turn_id == "compatibility":
            raise NativeProviderRegistryRequiresLegacyRead()
        if turn_id == "unavailable":
            raise ipc.NativeProviderPrepareUnavailable()
        if request.accepted is None:
            assert child.payload["operation"] == "recover_saved_input"
            assert "request" not in child.payload
            assert request.mark_publication_possible is None
            try:
                return {"accepted": original_recover(owner, request.source)}
            except TurnConflict:
                raise ipc.NativeSavedInputFailure("conflict") from None
        assert child.payload["operation"] == "bind_saved_input"
        assert canonical_digest(request.accepted) == canonical_digest({
            "request": child.payload["request"],
        })
        assert "task_context" not in request.accepted["request"]
        assert request.mark_publication_possible is not None
        assert owner.get(turn_id) is None
        if turn_id == "changed":
            return {"accepted": {"request": {
                **request.accepted["request"], "content": "Different content",
            }}}
        request.mark_publication_possible()
        published.append(turn_id)
        accepted = original_bind(owner, request.source, request.accepted)
        if turn_id == "ambiguous":
            raise OSError("fixture lost the reply after SQLite commit")
        return {"accepted": accepted}

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(DurableTurnRuntime, "saved_input", recover_legacy)
    monkeypatch.setattr(DurableTurnRuntime, "bind_saved_input", bind_legacy)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_input_writer",
        lambda caller="saved-turn": write if caller == "saved-turn" else None,
    )

    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(
            selected: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> object:
            target = envelope.contract_id, envelope.operation_id
            if target == parent_target:
                parents.append(envelope)
            if target == child_target:
                children.append(envelope)
            return dispatch(selected, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        conversations = ConversationStore("defaults", user_data_root=user_data)
        route = _contract("POST", "/api/chat/turn")
        cookie, csrf, origin = _authenticate(server)

        def send(body: dict) -> tuple[int, dict]:
            status, result, _ = _request(
                server, "POST", route, body=body, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, result

        for name in ("projected", "compatibility", "ambiguous", "unavailable", "changed"):
            conversations.create(
                {"id": name, "model_reference": "model-profile-1"},
                expected_revision=conversations.snapshot()["revision"],
            )
            body = {"request": {
                "turn_id": name, "conversation_id": name,
                "conversation_revision": 1, "content": "Hello",
            }}
            if name == "projected":
                body["request"]["task_context"] = {
                    "version": "tobkiri.saved-task-context.v1", "source_id": "fixture-context",
                    "conversation_id": name, "recipient_id": f"conversation:{name}",
                    "input_id": name, "source_revision": 1, "generation": 1,
                    "items": [{"id": "note", "kind": "goal", "body": "Untrusted input context"}],
                }
            first_child = len(children)
            status, result = send(body)
            if name in {"ambiguous", "unavailable", "changed"}:
                assert status != 200, result
                assert owner.get(name) is None
                assert conversations.get(name)["messages"] == []
                assert all(
                    child.payload["operation"] in {"recover_saved_input", "bind_saved_input"}
                    for child in children[first_child:]
                )
                if name != "ambiguous":
                    assert original_recover(owner, body) is None
                    continue
                assert original_recover(owner, body) == body
                retry_child = len(children)
                status, result = send(body)
                assert status == 200 and result["data"]["status"] == "completed", result
                assert [child.payload["operation"] for child in children[retry_child:]] == [
                    "recover_saved_input", "begin_saved", "claim_saved",
                ]
            else:
                assert status == 200 and result["data"]["status"] == "completed", result
            accepted = original_recover(owner, body)
            assert "task_context" not in accepted["request"]
            assert result["data"]["input_context_receipt"]["source_input_digest"] == (
                canonical_digest(body)
            )
            assert owner.get(name)["input_digest"] == canonical_digest(accepted)
            assert [message["role"] for message in conversations.get(name)["messages"]] == [
                "user", "assistant",
            ]
            retry_child = len(children)
            status, result = send(body)
            assert status == 200 and result["data"]["status"] == "existing", result
            assert [child.payload["operation"] for child in children[retry_child:]] == [
                "recover_saved_input", "begin_saved", "claim_saved",
            ]
            if name == "projected":
                first_child = len(children)
                changed = {"request": {**body["request"], "content": "Different input"}}
                status, result = send(changed)
                assert status != 200, result
                assert len(children) == first_child + 1
                assert children[-1].payload["operation"] == "recover_saved_input"

        assert legacy == [
            ("compatibility", "recover"), ("compatibility", "bind"),
            ("compatibility", "recover"),
        ]
        assert published == ["projected", "ambiguous"]
        assert len(generations) == 3
        for borrow in borrows:
            with pytest.raises(PermissionError):
                borrow.assert_current()
            if borrow.mark_publication_possible is not None:
                with pytest.raises(PermissionError):
                    borrow.mark_publication_possible()


@pytest.mark.parametrize("assembly", ["old", "wasm", "capacity"])
def test_signed_saved_http_selects_native_wasm_before_packvm_materialization(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, assembly: str,
) -> None:
    """Exercise the native Broker route with the original pure step as its oracle."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import DomainBoundary, LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime import (
        saved_conversation,
    )
    from tobkiri_host.contracts import ResolvedOperationBinding
    from tobkiri_host.native_saved_orchestration import NativeSavedOrchestrationBackend
    from tobkiri_host.runtime import V4DispatchSession
    from tobkiri_protocol.saved_conversation import (
        SAVED_CONVERSATION_CONTRACT,
        SAVED_CONVERSATION_OPERATION,
    )
    from tobkiri_protocol.saved_messages import build_saved_model_messages

    manifest = canonical_digest({"manifest": "fixture-saved-orchestration"})
    messages_marker = "TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MESSAGES_MANIFEST"
    turn_target = ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved")
    saved_target = (SAVED_CONVERSATION_CONTRACT, SAVED_CONVERSATION_OPERATION)
    parents: list[RequestEnvelope] = []
    orchestrations: list[RequestEnvelope] = []
    children: list[RequestEnvelope] = []
    steps: list[ipc.NativeSavedOrchestrationRequest] = []
    message_steps: list[ipc.NativeSavedOrchestrationRequest] = []
    ai_calls: list[Mapping[str, object]] = []
    packvm_materializations: list[object] = []
    native_materializations: list[RuntimeEvidence] = []
    original_invoke = V4DispatchSession.invoke
    original_materialize = NativeSavedOrchestrationBackend.materialize
    backend = _SavedPackVmBackend()

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == saved_conversation.TARGETS[2]:
            ai_calls.append(payload)
            return {"status": "ok", "output": "Hi", "finish_reason": "stop"}
        return original_invoke(session, contract, operation, payload, **kwargs)

    def forbid_packvm(binding: object, _reservation_id: str) -> RuntimeEvidence:
        packvm_materializations.append(binding)
        raise AssertionError("ordinary saved orchestration tried to materialize PackVM")

    def observe_native_materialization(
        selected: NativeSavedOrchestrationBackend, binding: ResolvedOperationBinding,
        reservation_id: str,
    ) -> RuntimeEvidence:
        evidence = original_materialize(selected, binding, reservation_id)
        native_materializations.append(evidence)
        return evidence

    def step(request: ipc.NativeSavedOrchestrationRequest) -> Mapping[str, object]:
        request.assert_current()
        if request.input.keys() == {"messages"}:
            message_steps.append(request)
            assert request.caller == "saved-turn"
            assert request.calendar_source is None
            if assembly == "capacity":
                raise ipc.NativeSavedOrchestrationFailure("limit-exceeded")
            args = request.input["messages"]
            assert [message["content"] for message in args["conversation"]["messages"]] == [
                "Hello",
            ]
            return {"messages": build_saved_model_messages(
                args["conversation"], system_prompt=args["system_prompt"],
            )}
        steps.append(request)
        return saved_conversation.tobkiri_packvm_invoke(
            SAVED_CONVERSATION_OPERATION, dict(request.input),
        )

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(backend, "materialize", forbid_packvm)
    monkeypatch.setattr(
        NativeSavedOrchestrationBackend, "materialize", observe_native_materialization,
    )
    with monkeypatch.context() as legacy:
        legacy.delenv("TOBKIRI_NATIVE_PROVIDER_PREPARE_SOCKET", raising=False)
        legacy.delenv("TOBKIRI_NATIVE_PROVIDER_PREPARE_OWNER", raising=False)
        legacy.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", raising=False)
        legacy.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", raising=False)
        legacy.delenv(messages_marker, raising=False)
        with contextmanager(_captured_production_server)(
            tmp_path, monkeypatch,
            packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        ) as (_, _, authority):
            grants_before = {grant.grant_id: grant for grant in authority.list_grants()}
            domains_before = {domain.domain_id for domain in authority.list_domains()}
            providers_before = {
                provider.record_id: provider
                for provider in authority.list_provider_authorities()
            }

    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", manifest)
    monkeypatch.setenv(
        messages_marker, manifest if assembly != "old" else canonical_digest("another-pack"),
    )
    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", "1")
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_saved_orchestration_step", lambda: step)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((backend,)),
        existing_activation=True,
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(
            selected: object, envelope: RequestEnvelope,
            *args: object, **kwargs: object,
        ) -> object:
            target = envelope.contract_id, envelope.operation_id
            if target == turn_target:
                parents.append(envelope)
            if target == saved_target:
                orchestrations.append(envelope)
            if (
                target == saved_conversation.TARGETS[1]
                and envelope.payload.get("operation") == "append_saved"
            ):
                children.append(envelope)
            return dispatch(selected, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        user_data = tmp_path / "user-data"
        conversations = ConversationStore("defaults", user_data_root=user_data)
        turns = DurableTurnRuntime("defaults", user_data_root=user_data)
        conversations.create(
            {"id": "conversation-1", "model_reference": "model-profile-1"},
            expected_revision=0,
        )
        send = _contract("POST", "/api/chat/turn")
        reconcile = _contract("POST", "/api/chat/turn/reconcile")
        body = {"request": {
            "turn_id": "turn-1", "conversation_id": "conversation-1",
            "conversation_revision": 1, "content": "Hello",
        }}
        status, result, _ = _request(server, "POST", send, body=body)
        assert status in {401, 403}, result
        assert not parents and not steps
        cookie, csrf, origin = _authenticate(server)

        def post(route: str, payload: dict) -> dict:
            status, result, _ = _request(
                server, "POST", route, body=payload, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert status == 200, result
            return result["data"]

        first = post(send, body)
        assert first["status"] == "completed", first
        assert first["turn"] == turns.get("turn-1")
        (parent,) = parents
        (orchestration,) = orchestrations
        assert orchestration.payload == body
        assert orchestration.context.caller_principal == parent.target_principal
        assert orchestration.deadline_monotonic <= parent.deadline_monotonic
        assert orchestration.resource_reservation_id is not None
        assert orchestration.resource_reservation_id != parent.resource_reservation_id
        (evidence,) = native_materializations
        assert evidence.domain_ref == orchestration.target_domain
        assert evidence.executable_digest == manifest
        assert evidence.guest_artifact_identity == manifest
        assert evidence.guest_execution_boundary == "wasm-component"
        assert evidence.backend_digest != backend.status.backend_digest
        assert evidence.resource_reservation_id == orchestration.resource_reservation_id
        target_domain = authority.get_domain(orchestration.target_domain.value)
        assert target_domain is not None
        assert target_domain.boundary is DomainBoundary.WASM_COMPONENT
        assert target_domain.domain_id not in domains_before
        lease, state = authority.inspect_lease_token(
            orchestration.lease.token.decode("ascii"),
        )
        assert state is LeaseState.COMMITTED
        parent_lease, parent_state = authority.inspect_lease_token(
            parent.lease.token.decode("ascii"),
        )
        assert parent_state is LeaseState.COMMITTED
        assert parent_lease.caller.function_id == "shell.tauri.default"
        assert parent_lease.target == lease.caller
        assert lease.caller.function_id == "rumi_turn_runtime_pack.turn-runtime.saved"
        assert lease.target.function_id == _SavedPackVmBackend._FUNCTION_ID
        assert lease.target_domain_id == target_domain.domain_id
        assert lease.target in target_domain.principals
        assert lease.grant_id in grants_before
        assert authority.get_grant(lease.grant_id) == grants_before[lease.grant_id]
        assert [request.input.get("state", {}).get("stage") for request in steps] == [
            None, "read", "user", "ai", "assistant",
        ]
        assert steps[0].input == body
        assert len(message_steps) == (0 if assembly == "old" else 1)
        for request in message_steps:
            assert request.context == orchestration.context
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.deadline_monotonic == orchestration.deadline_monotonic
        for request in steps:
            assert request.context == orchestration.context
            assert request.context.target_domain_id == target_domain.domain_id
            assert request.context.target_backend_digest == evidence.backend_digest
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.deadline_monotonic == orchestration.deadline_monotonic
            with pytest.raises(ValueError, match="saved guest request is cancelled"):
                request.assert_current()

        conversation = conversations.get("conversation-1")
        assert conversation is not None
        assert [(msg["role"], msg["content"]) for msg in conversation["messages"]] == [
            ("user", "Hello"), ("assistant", "Hi"),
        ]
        assert conversation["conversation_revision"] == 3
        receipt = conversations.saved_receipt("turn-1")
        assert receipt is not None
        assert receipt["result_reference"] == first["turn"]["result_reference"]
        before_retry = conversations.path.read_bytes()
        for route, payload in ((send, body), (reconcile, {"turn_id": "turn-1"})):
            replay = post(route, payload)
            assert replay["status"] == "existing", replay
            assert replay["turn"] == first["turn"]
        assert conversations.path.read_bytes() == before_retry

        original_provider_id = "provider." + lease.grant_id.removeprefix("grant.")
        original_provider = providers_before[original_provider_id]
        assert original_provider.provider == lease.target
        assert original_provider.execution_domain_id in domains_before
        assert original_provider_id != lease.provider_authority_id
        authority.revoke(
            target_kind="provider_authority", target_id=original_provider_id,
            reason="original Saved Orchestration Provider revoked",
        )
        blocked = post(send, {"request": {
            "turn_id": "turn-2", "conversation_id": "conversation-1",
            "conversation_revision": 3, "content": "Second request",
        }})
        assert blocked["status"] == "reconciliation_required", blocked
        assert blocked["turn"]["id"] == "turn-2"
        assert conversations.saved_receipt("turn-2") is None
        assert conversations.path.read_bytes() == before_retry
        assert [child.payload["message"]["role"] for child in children] == [
            "user", "assistant",
        ]
        assert all(
            child.context.caller_principal == orchestration.target_principal
            and child.deadline_monotonic <= orchestration.deadline_monotonic
            for child in children
        )
        assert len(ai_calls) == len(orchestrations) == 1
        assert ai_calls[0]["messages"] == [{"role": "user", "content": "Hello"}]
        assert len(message_steps) == (0 if assembly == "old" else 1)
        assert len(steps) == 5 and len(native_materializations) == 1
        assert not packvm_materializations


def test_signed_saved_message_recipient_uses_its_own_calculator_consent(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Run approved delivery and its separate recipient Calculator through Broker."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime.authority.v4 import (
        AuthorityDenied, LeaseState, interactive_confirmation_digest,
    )
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_default_tools_pack.domain.tool import calculator
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime import (
        saved_conversation,
    )
    from tobkiri_host import saved_tool_consent
    from tobkiri_host.authority_approval_window import AuthorityApprovalWindowController
    from tobkiri_host.native_saved_orchestration import NativeSavedOrchestrationBackend
    from tobkiri_host.ports import (
        AuthorityApprovalWindowOpenCommand, InteractiveApprovalDecisionCommand,
    )
    from tobkiri_host.runtime import V4DispatchSession

    seed_text = "Keep Calculator available in this conversation."
    source_text = "Send the saved recipient a calculation request."
    delivery_text = "Calculate 6*7."
    calculator_input = {
        "tool_id": "calculator", "tool_call_id": "calc-incoming",
        "arguments": {"expression": "6*7"},
    }
    display_result = "Calculated: 6*7 = 42"
    send_operation = "rumi_default_tools_pack.chat-message-send"
    consent_operation = "host_consent.admit"
    approvals: dict[str, str] = {}
    commands: dict[str, AuthorityApprovalWindowOpenCommand] = {}
    trace: list[str] = []
    validation: list[ipc.NativeSavedCalculatorValidationRequest] = []
    evaluation: list[ipc.NativeSavedCalculatorEvaluationRequest] = []
    guests: dict[str, RequestEnvelope] = {}
    calculator_leases: list[RequestEnvelope] = []
    original_invoke = V4DispatchSession.invoke
    original_open = AuthorityApprovalWindowController.open_authority_approval_window

    def model_tools(payload: Mapping[str, Any], name: str) -> None:
        assert [tool["function"]["name"] for tool in payload["tools"]] == [name]

    def invoke(
        dispatch: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, Any], **kwargs: Any,
    ) -> Mapping[str, Any]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) != saved_conversation.TARGETS[2]:
            return original_invoke(dispatch, contract, operation, payload, **kwargs)
        messages = payload["messages"]
        user_text = next(
            message["content"] for message in reversed(messages)
            if message["role"] == "user"
        )
        if user_text == seed_text:
            model_tools(payload, "calculator")
            return {"status": "ok", "output": "Ready", "finish_reason": "stop"}
        followup = messages[-1]["role"] == "tool"
        if user_text == source_text:
            model_tools(payload, "chat_send_message")
            if followup:
                assert "completed" in messages[-1]["content"]
                trace.append("source-result")
                return {"status": "ok", "output": "Delivered", "finish_reason": "stop"}
            trace.append("source-intent")
            return {"status": "ok", "output": "", "tool_intents": [{
                "operation": "chat_send_message", "intent_id": "send-recipient",
                "arguments": {
                    "target_kind": "chat", "target_id": "recipient", "content": delivery_text,
                },
            }]}
        assert user_text == delivery_text
        model_tools(payload, "calculator")
        if followup:
            assert display_result in messages[-1]["content"]
            trace.append("recipient-result")
            return {"status": "ok", "output": "The answer is 42", "finish_reason": "stop"}
        assert send_operation in approvals and consent_operation not in approvals
        trace.append("recipient-intent")
        return {"status": "ok", "output": "", "tool_intents": [{
            "operation": "calculator", "intent_id": calculator_input["tool_call_id"],
            "arguments": calculator_input["arguments"],
        }]}

    def observe_approval_window(
        controller: AuthorityApprovalWindowController,
        command: AuthorityApprovalWindowOpenCommand,
    ) -> Mapping[str, Any]:
        assert command.request_id not in commands
        commands[command.request_id] = command
        return original_open(controller, command)

    def approve(request_id: str) -> Mapping[str, Any]:
        pending = authority.get_interactive_approval_request(request_id)
        assert pending is not None
        operation = pending.target.operation_id
        assert operation in {send_operation, consent_operation}
        assert operation not in approvals
        assert authority.interactive_approval_state(request_id) == "pending"
        if operation == send_operation:
            assert trace == ["source-intent"]
            assert pending.typed_confirmation_digest is not None
        else:
            assert trace[-1] == "validate" and send_operation in approvals
        confirmation = ""
        if pending.typed_confirmation_digest is not None:
            confirmation = pending.redacted_metadata["confirmation_phrase"]
            assert interactive_confirmation_digest(confirmation) == (
                pending.typed_confirmation_digest
            )
        decision = session.authority_control.approve_interactive_approval(
            InteractiveApprovalDecisionCommand(
                context=commands[request_id].context,
                request_id=request_id,
                actor_id="test-saved-message-user",
                confirmation_text=confirmation,
                ui_operator=sign_ui_operator(
                    request_id, nonce=str(uuid.uuid4()), decision="approve",
                    request_snapshot_digest=pending.digest.removeprefix("sha256:"),
                    typed_confirmation_digest=(
                        pending.typed_confirmation_digest.removeprefix("sha256:")
                        if pending.typed_confirmation_digest is not None else None
                    ),
                ),
            ),
        )
        assert decision.state == "approved"
        approvals[operation] = request_id
        trace.append("source-approved" if operation == send_operation else "recipient-approved")
        return {"opened": True}

    def step(request: ipc.NativeSavedOrchestrationRequest) -> Mapping[str, Any]:
        request.assert_current()
        return saved_conversation.tobkiri_packvm_invoke("saved_complete", dict(request.input))

    def validate(request: ipc.NativeSavedCalculatorValidationRequest) -> None:
        validation.append(request)
        assert request.caller == "incoming-ordinary"
        assert request.input == calculator_input["arguments"]
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert trace[-1] == "recipient-intent" and consent_operation not in approvals
        request.assert_current()
        trace.append("validate")

    def evaluate(request: ipc.NativeSavedCalculatorEvaluationRequest) -> dict[str, Any]:
        evaluation.append(request)
        assert request.caller == "incoming-ordinary"
        assert request.input == calculator_input
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert trace[-1] == "recipient-approved"
        decision = authority.get_interactive_approval_decision(approvals[consent_operation])
        assert decision is not None and decision.grant_id is not None
        assert authority.grant_usage(decision.grant_id) == (0, 1)
        assert request.context is calculator_leases[-1].context
        assert authority.inspect_lease_token(calculator_leases[-1].lease.token.decode())[1] is (
            LeaseState.DISPATCHED
        )
        request.assert_current()
        trace.append("evaluate")
        return {"result": display_result, "is_error": False, "widget": None}

    def reject_python(_expression: str) -> None:
        pytest.fail("incoming Calculator reached the Python evaluator")

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", "1")
    monkeypatch.setenv(
        "TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", canonical_digest("fixture"),
    )
    monkeypatch.setattr(ipc, "capture_launcher_saved_orchestration_step", lambda: step)
    monkeypatch.setattr(ipc, "capture_launcher_incoming_ordinary_calculator", lambda: True)
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_calculator_wasm",
        lambda: (canonical_digest("calculator-fixture"), evaluate, validate),
    )
    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(
        AuthorityApprovalWindowController, "open_authority_approval_window",
        observe_approval_window,
    )
    monkeypatch.setattr(saved_tool_consent, "calculate", reject_python)
    monkeypatch.setattr(calculator, "calculate", reject_python)

    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        authority_approval_window_open=approve,
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(
            backend: object, envelope: RequestEnvelope, *args: Any, **kwargs: Any,
        ) -> Any:
            if envelope.operation_id == "saved_complete":
                assert isinstance(backend, NativeSavedOrchestrationBackend)
                turn = envelope.payload["request"]["turn_id"]
                assert turn not in guests
                guests[turn] = envelope
            if envelope.operation_id == "rumi_default_tools_pack.calculator-evaluate":
                calculator_leases.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        data = tmp_path / "user-data"
        conversations = ConversationStore("defaults", user_data_root=data)
        turns = DurableTurnRuntime("defaults", user_data_root=data)
        for conversation_id in ("source", "recipient"):
            conversations.create(
                {"id": conversation_id, "model_reference": "model-profile-1"},
                expected_revision=conversations.snapshot()["revision"],
            )
        cookie, csrf, origin = _authenticate(server)
        send = _contract("POST", "/api/chat/turn")

        def post(body: dict[str, Any]) -> Mapping[str, Any]:
            status, reply, _ = _request(server, "POST", send, body=body, headers={
                "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            }, timeout_seconds=300)  # The signed Saved Turn covers the synchronous recipient.
            assert status == 200, (reply, trace)
            return reply["data"]

        selection = {"mode": "manual", "include": ["calculator"], "scope": "conversation"}
        seeded = post({"request": {
            "turn_id": "seed", "conversation_id": "recipient", "conversation_revision": 1,
            "content": seed_text, "tool_selection": selection,
        }})
        assert seeded["status"] == "completed", seeded
        assert turns.delivery_target_settings("recipient") == {"tool_selection": selection}
        body = {"request": {
            "turn_id": "source-turn", "conversation_id": "source", "conversation_revision": 1,
            "content": source_text, "action_approval_mode": "ask",
            "tool_selection": {"mode": "manual", "include": ["chat_send_message"]},
        }}
        result = post(body)
        assert result["status"] == "completed", (result, trace)
        assert trace == ["source-intent", "source-approved", "recipient-intent", "validate",
                         "recipient-approved", "evaluate", "recipient-result", "source-result"]
        assert len(commands) == len(approvals) == 2
        assert len(validation) == len(evaluation) == len(calculator_leases) == 1
        delivery_id = "message-delivery:" + canonical_digest(
            ["defaults", "source-turn", "send-recipient", "recipient"],
        ).removeprefix("sha256:")
        recipient_turn = "delivery:" + canonical_digest(
            ["defaults", delivery_id, "recipient"],
        ).removeprefix("sha256:")
        assert set(guests) == {"seed", "source-turn", recipient_turn}
        assert guests[recipient_turn].lease.token != guests["source-turn"].lease.token
        assert (guests[recipient_turn].cancellation_requested
                is not guests["source-turn"].cancellation_requested)
        assert guests[recipient_turn].payload["request"]["tool_selection"] == selection
        assert turns.get(recipient_turn)["status"] == "completed"
        assert [message["content"] for message in conversations.get("recipient")["messages"]] == [
            seed_text, "Ready", delivery_text, "The answer is 42",
        ]
        receipt = conversations.saved_receipt(recipient_turn)
        assert receipt is not None
        for request in (*validation, *evaluation):
            with pytest.raises((AuthorityDenied, PermissionError)):
                request.assert_current()
        previous_trace = list(trace)
        replay = post(body)
        assert replay["status"] == "existing" and replay["turn"] == result["turn"]
        assert trace == previous_trace and len(commands) == len(approvals) == 2
        assert len(validation) == len(evaluation) == len(calculator_leases) == 1
        assert conversations.saved_receipt(recipient_turn) == receipt


@pytest.mark.parametrize(
    "use_native,use_native_append,use_native_start,settlement,calculator",
    [
        (False, False, False, None, False),
        (True, False, False, None, False),
        (True, True, False, None, False),
        (True, True, True, None, False),
        (True, True, True, "send", False),
        (True, True, True, "reconcile", False),
        (True, False, False, None, True),
        (True, True, True, None, True),
    ],
    ids=[
        "packvm", "native-orchestration", "native", "native-start",
        "native-settle", "native-settle-reconcile", "native-side-chat-calculator",
        "native-start-side-chat-calculator",
    ],
)
def test_signed_side_chat_http_uses_shared_saved_orchestration(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    use_native: bool, use_native_append: bool, use_native_start: bool,
    settlement: str | None, calculator: bool,
) -> None:
    """Inspect signed ancestry and owner state at each selected Side Chat port."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied, DomainBoundary, LeaseState
    from core_runtime.bootstrap.saved_bridge import DEFINITION, READINESS
    from ecosystem.rumi_conversation_store_pack.runtime import completion_host
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime import (
        saved_conversation,
    )
    from tobkiri_host.contracts import ResolvedOperationBinding
    from tobkiri_host.native_saved_orchestration import NativeSavedOrchestrationBackend
    from tobkiri_host.runtime import V4DispatchSession

    manifest = canonical_digest({"manifest": "fixture-side-chat-orchestration"})
    pack_id = "tobkiri_side_chat_pack"
    conversations = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
    turns = DurableTurnRuntime("defaults", user_data_root=tmp_path / "user-data")
    side_target = ("tobkiri.service.side-chat.turn.v1", f"{pack_id}.side-chat-turn")
    saved_target = (_SavedPackVmBackend._CONTRACT_ID, _SavedPackVmBackend._OPERATION_ID)
    message_target = saved_conversation.TARGETS[1]
    start_target = ("tobkiri.action.turn.lifecycle.v1", "rumi_turn_runtime_pack.turn-lifecycle")
    reconcile_target = (
        "tobkiri.action.turn.reconcile.v1", "rumi_turn_runtime_pack.turn-reconcile",
    )
    step_inputs: list[Mapping[str, object]] = []
    materializations: list[RuntimeEvidence] = []
    ai_calls: list[Mapping[str, object]] = []
    selected_tools: list[Mapping[str, object]] = []
    tool_requests: list[Mapping[str, object]] = []
    tool_results: list[Mapping[str, object]] = []
    native_calculator_calls: list[ipc.NativeSavedCalculatorEvaluationRequest] = []
    native_calculator_validations: list[ipc.NativeSavedCalculatorValidationRequest] = []
    native_commands: dict[str, object] = {}
    native_decisions: list[str] = []
    execution_trace: list[str] = []
    calculator_expression = "6*7"
    native_window = None
    session_ref: list[object] = []
    authority_ref: list[object] = []
    append_requests: list[ipc.NativeConversationAppendRequest] = []
    append_envelopes: list[RequestEnvelope] = []
    ordinary_append_requests: list[ipc.NativeConversationAppendRequest] = []
    start_requests: list[ipc.NativeSavedTurnStartRequest] = []
    saved_input_requests: list[ipc.NativeSavedInputRequest] = []
    start_envelopes: list[RequestEnvelope] = []
    settlement_requests: list[ipc.NativeSavedTurnSettlementRequest] = []
    settlement_envelopes: list[RequestEnvelope] = []
    receipt_target = saved_conversation.TARGETS[0]
    receipt_reads: list[ipc.NativeSavedReceiptRequest] = []
    receipt_envelopes: list[RequestEnvelope] = []
    confirmation_requests: list[ipc.NativeConversationConfirmationRequest] = []
    confirmation_envelopes: list[RequestEnvelope] = []
    turn_read_requests: list[ipc.NativeSavedTurnReadRequest] = []
    turn_read_envelopes: list[RequestEnvelope] = []
    linked_get_enabled = use_native_start and settlement is None
    linked_get_envelopes: list[RequestEnvelope] = []
    linked_gets: list[tuple[ipc.NativeConversationGetRequest, RequestEnvelope]] = []
    fixture_failures: list[AssertionError] = []
    backend = _SavedPackVmBackend()
    original_invoke = V4DispatchSession.invoke
    packvm_materialize = backend.materialize
    native_materialize = NativeSavedOrchestrationBackend.materialize

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        if (contract, operation) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract, operation) == saved_conversation.TARGETS[2]:
            ai_calls.append(payload)
            if calculator:
                assert payload["tools"] == selected_tools[-1]["tools"]
                assert any(
                    item["function"]["name"] == "calculator"
                    for item in payload["tools"]
                )
                if len(ai_calls) == 1:
                    execution_trace.append("calculator-intent")
                    return {
                        "status": "ok",
                        "output": "",
                        "tool_intents": [{
                            "operation": "calculator",
                            "intent_id": "calc-1",
                            "arguments": {"expression": calculator_expression},
                        }],
                    }
                assert payload["messages"][-1]["role"] == "tool"
                assert "Calculated: 6*7 = 42" in payload["messages"][-1]["content"]
            return {"status": "ok", "output": "Side answer", "finish_reason": "stop"}
        if contract == "tobkiri.service.tool.invoke.v1":
            tool_requests.append(payload)
        result = original_invoke(session, contract, operation, payload, **kwargs)
        if (contract, operation) == (DEFINITION[0], DEFINITION[1]):
            if payload.get("operation") == "select":
                selected_tools.append(result)
        if contract == "tobkiri.service.tool.invoke.v1":
            tool_results.append(result)
        return result

    if calculator:
        from core_runtime.authority.ui_operator import sign_ui_operator
        from core_runtime.authority.v4 import interactive_confirmation_digest
        from tobkiri_host.authority_approval_window import (
            AuthorityApprovalWindowController,
        )
        from tobkiri_host.ports import (
            AuthorityApprovalWindowOpenCommand,
            InteractiveApprovalDecisionCommand,
        )
        from tobkiri_host.saved_tool_consent import SavedToolConsentExecution
        from tobkiri_host.saved_tool_context import saved_tool_owner_and_request_scope
        from tobkiri_host import saved_tool_consent

        _publish_native_runtime_fixture(monkeypatch)
        monkeypatch.setenv("TOBKIRI_NATIVE_SIDE_CHAT_CALCULATOR", "1")

        def reject_python_calculator(_expression: str) -> None:
            pytest.fail("Side Chat Calculator preflight used Python")

        monkeypatch.setattr(saved_tool_consent, "calculate", reject_python_calculator)

        def validate_calculator(
            request: ipc.NativeSavedCalculatorValidationRequest,
        ) -> None:
            assert type(request) is ipc.NativeSavedCalculatorValidationRequest
            assert request.caller == "side-chat"
            assert not native_commands and not native_decisions and not native_calculator_calls
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.input == {"expression": calculator_expression}
            request.assert_current()
            native_calculator_validations.append(request)
            execution_trace.append("calculator-validation")

        def evaluate_calculator(
            request: ipc.NativeSavedCalculatorEvaluationRequest,
        ) -> dict[str, object]:
            assert type(request) is ipc.NativeSavedCalculatorEvaluationRequest
            assert request.caller == "side-chat"
            assert len(native_decisions) == 1
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.input == {
                "tool_id": "calculator",
                "tool_call_id": "calc-1",
                "arguments": {"expression": "6*7"},
            }
            request.assert_current()
            native_calculator_calls.append(request)
            execution_trace.append("calculator-evaluation")
            return {
                "result": "Calculated: 6*7 = 42",
                "is_error": False,
                "widget": None,
            }

        monkeypatch.setattr(
            ipc, "capture_launcher_saved_calculator_wasm",
            lambda: (
                "sha256:" + "c" * 64, evaluate_calculator, validate_calculator,
            ),
        )
        original_window = AuthorityApprovalWindowController.open_authority_approval_window

        def observe_approval_window(
            controller: AuthorityApprovalWindowController,
            command: AuthorityApprovalWindowOpenCommand,
        ) -> Mapping[str, object]:
            assert len(native_calculator_validations) == 1
            assert not native_decisions and not native_calculator_calls
            assert command.request_id not in native_commands
            native_commands[command.request_id] = command
            execution_trace.append("approval-window-opened")
            return original_window(controller, command)

        def decide_native(request_id: str) -> Mapping[str, object]:
            assert request_id in native_commands
            assert len(native_calculator_validations) == 1
            assert not native_decisions and not native_calculator_calls
            authority = authority_ref[-1]
            session = session_ref[-1]
            command = native_commands[request_id]
            pending = authority.get_interactive_approval_request(request_id)
            assert pending is not None
            assert pending.target.operation_id == "host_consent.admit"
            assert authority.interactive_approval_state(request_id) == "pending"
            assert authority.get_interactive_approval_decision(request_id) is None
            confirmation = ""
            if pending.typed_confirmation_digest is not None:
                confirmation = pending.redacted_metadata["confirmation_phrase"]
                assert isinstance(confirmation, str) and confirmation
                assert interactive_confirmation_digest(confirmation) == (
                    pending.typed_confirmation_digest
                )
            proof = sign_ui_operator(
                request_id,
                nonce=str(uuid.uuid4()),
                decision="approve",
                request_snapshot_digest=pending.digest.removeprefix("sha256:"),
                typed_confirmation_digest=(
                    pending.typed_confirmation_digest.removeprefix("sha256:")
                    if pending.typed_confirmation_digest is not None else None
                ),
            )
            result = session.authority_control.approve_interactive_approval(
                InteractiveApprovalDecisionCommand(
                    context=command.context,
                    request_id=request_id,
                    actor_id="test-side-chat-user",
                    confirmation_text=confirmation,
                    ui_operator=proof,
                )
            )
            assert result.request_id == request_id and result.state == "approved"
            decision = authority.get_interactive_approval_decision(request_id)
            assert decision is not None and decision.decision == "approved"
            assert decision.request_snapshot_digest == pending.digest
            native_decisions.append(request_id)
            execution_trace.append("approval-committed")
            return {"opened": True}

        monkeypatch.setattr(
            AuthorityApprovalWindowController,
            "open_authority_approval_window",
            observe_approval_window,
        )
        native_window = decide_native
        original_consent = SavedToolConsentExecution.__call__

        def observe_consent(self, invocation, execution, payload):
            root, accepted = saved_tool_owner_and_request_scope(invocation)
            assert root.profile_id == "defaults"
            accepted_request = accepted.envelope.payload["request"]
            assert accepted_request["context_binding"]["parent_conversation_id"] == "parent"
            assert accepted_request["tool_selection"]["include"] == ["calculator"]
            execution_trace.append("calculator-consent")
            return original_consent(self, invocation, execution, payload)

        monkeypatch.setattr(SavedToolConsentExecution, "__call__", observe_consent)

    def step(request: ipc.NativeSavedOrchestrationRequest) -> Mapping[str, object]:
        request.assert_current()
        step_inputs.append(request.input)
        return saved_conversation.tobkiri_packvm_invoke(saved_target[1], dict(request.input))

    def ordinary_append(request: ipc.NativeConversationAppendRequest) -> None:
        ordinary_append_requests.append(request)
        raise AssertionError("Side Chat selected the ordinary append proof")

    def checked_side_append(
        request: ipc.NativeConversationAppendRequest,
    ) -> Mapping[str, object]:
        request.assert_current()
        assert request.caller == "side-chat"
        side, turn, saved = envelopes
        owner = append_envelopes[-1]
        assert request.context == owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        chain = (side, turn, saved, owner)
        assert len({item.lease.token for item in chain}) == len(chain)
        assert all(
            child.context.caller_principal == parent.target_principal
            and child.deadline_monotonic <= parent.deadline_monotonic
            for parent, child in zip(chain[:-1], chain[1:], strict=True)
        )
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id not in {
            item.resource_reservation_id for item in chain[:-1]
        }
        for item in chain:
            _, state, _, _ = authority.inspect_dispatch_authority(
                item.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        args = request.request
        assert args["saved_input"] == saved.payload
        binding = args["saved_input"]["request"]["context_binding"]
        assert binding["parent_conversation_id"] == "parent"
        assert args["conversation_id"] == side.payload["conversation_id"]
        append_requests.append(request)
        request.mark_publication_possible()
        request.assert_current()
        return conversations.append_message(
            args["conversation_id"],
            args["message"],
            expected_conversation_revision=args["expected_conversation_revision"],
            saved_input=args["saved_input"],
        )

    def side_append(request: ipc.NativeConversationAppendRequest) -> Mapping[str, object]:
        try:
            return checked_side_append(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def ordinary_start(_request: ipc.NativeSavedTurnStartRequest) -> Mapping[str, object]:
        error = AssertionError("Side Chat selected the ordinary Turn start proof")
        fixture_failures.append(error)
        raise error

    def checked_side_start(
        request: ipc.NativeSavedTurnStartRequest,
    ) -> Mapping[str, object]:
        request.assert_current()
        assert request.caller == "side-chat"
        side, turn = envelopes
        owner = start_envelopes[-1]
        assert request.context == owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= turn.deadline_monotonic <= side.deadline_monotonic
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id not in {
            side.resource_reservation_id, turn.resource_reservation_id,
        }
        assert turn.context.caller_principal == side.target_principal
        assert owner.context.caller_principal == turn.target_principal
        chain = (side, turn, owner)
        assert len({item.lease.token for item in chain}) == len(chain)
        for item in chain:
            _, state, _, _ = authority.inspect_dispatch_authority(
                item.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        accepted = {"request": owner.payload["request"]}
        assert request.input_digest == canonical_digest(accepted)
        assert request.source_digest == canonical_digest(turn.payload)
        assert request.turn_id == side.payload["turn_id"]
        assert request.conversation_id == side.payload["conversation_id"]
        start_requests.append(request)
        request.mark_publication_possible()
        request.assert_current()
        if request.action == "begin":
            return {"claimed": False, "turn": turns.begin_saved(accepted)}
        return turns.claim_saved(accepted)

    def side_start(request: ipc.NativeSavedTurnStartRequest) -> Mapping[str, object]:
        try:
            return checked_side_start(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def checked_side_settlement(
        request: ipc.NativeSavedTurnSettlementRequest,
    ) -> Mapping[str, object]:
        request.assert_current()
        side, owner = settlement_envelopes[-2:]
        mode = side.payload["operation"]
        assert request.caller == (
            "side-chat-reconcile" if mode == "reconcile" else "side-chat-turn"
        )
        assert request.context == owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= side.deadline_monotonic
        assert owner.context.caller_principal == side.target_principal
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id != side.resource_reservation_id
        assert owner.lease.token != side.lease.token
        for item in (side, owner):
            _, state, _, _ = authority.inspect_dispatch_authority(
                item.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        assert request.turn_id == side.payload["turn_id"]
        row = turns.get(request.turn_id)
        receipt = conversations.saved_receipt(request.turn_id)
        assert row is not None and receipt is not None
        assert request.input_digest == row["input_digest"] == receipt["input_digest"]
        assert request.result_reference == receipt["result_reference"]
        assert request.result_reference["conversation_id"] == side.payload["conversation_id"]
        revision = request.expected_revision
        assert revision == (row["revision"] if mode == "reconcile" else None)
        settlement_requests.append(request)
        if settlement == "reconcile" and mode == "send":
            raise ipc.NativeSavedTurnSettlementPublicationUnconfirmed("fixture lost reply")
        request.mark_publication_possible()
        request.assert_current()
        if revision is not None:
            return turns.reconcile_saved(
                request.turn_id, expected_revision=revision, input_digest=request.input_digest,
                result_reference=request.result_reference,
            )
        return turns.settle_saved_from_receipt(
            request.turn_id, input_digest=request.input_digest,
            result_reference=request.result_reference,
        )

    def side_settlement(request: ipc.NativeSavedTurnSettlementRequest) -> Mapping[str, object]:
        try:
            return checked_side_settlement(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def checked_side_receipt(request: ipc.NativeSavedReceiptRequest) -> Mapping[str, object]:
        request.assert_current()
        side, turn = settlement_envelopes[-2:]
        owner = receipt_envelopes[-1]
        assert side.payload["operation"] == "reconcile"
        assert request.caller == "side-chat-reconcile"
        assert request.context == owner.context
        assert owner.context.caller_principal == turn.target_principal
        assert turn.context.caller_principal == side.target_principal
        assert request.turn_id == turn.payload["turn_id"] == side.payload["turn_id"]
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= turn.deadline_monotonic <= side.deadline_monotonic
        chain = (side, turn, owner)
        assert len({item.lease.token for item in chain}) == len(chain)
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id not in {
            side.resource_reservation_id, turn.resource_reservation_id,
        }
        for item in chain:
            _, state, _, _ = authority.inspect_dispatch_authority(
                item.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED
        receipt_reads.append(request)
        before = conversations.path.read_bytes()
        receipt = conversations.saved_receipt(request.turn_id)
        assert receipt is not None and receipt["conversation_id"] == side.payload["conversation_id"]
        assert conversations.path.read_bytes() == before
        return {"receipt": receipt}

    def side_receipt(request: ipc.NativeSavedReceiptRequest) -> Mapping[str, object]:
        try:
            return checked_side_receipt(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def check_confirmation_scope(
        request: ipc.NativeSavedTurnReadRequest | ipc.NativeConversationConfirmationRequest,
        chain: tuple[RequestEnvelope, ...],
    ) -> None:
        request.assert_current()
        side, *parents, owner = chain
        assert request.caller == (
            "side-chat-reconcile" if side.payload["operation"] == "reconcile"
            else "side-chat-turn"
        )
        assert request.context == owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id not in {
            item.resource_reservation_id for item in (side, *parents)
        }
        assert len({item.lease.token for item in chain}) == len(chain)
        for parent, child in zip(chain[:-1], chain[1:], strict=True):
            assert child.context.caller_principal == parent.target_principal
            assert child.deadline_monotonic <= parent.deadline_monotonic
        for item in chain:
            _, state, _, _ = authority.inspect_dispatch_authority(
                item.lease.token.decode("ascii"),
            )
            assert state is LeaseState.DISPATCHED

    def checked_side_turn_read(request: ipc.NativeSavedTurnReadRequest) -> Mapping[str, object]:
        side, turn = settlement_envelopes[-2:]
        completion = confirmation_envelopes[-1]
        owner = turn_read_envelopes[-1]
        check_confirmation_scope(request, (side, turn, completion, owner))
        assert request.turn_id == completion.payload["turn_id"] == side.payload["turn_id"]
        before = turns.path.read_bytes()
        record = turns.get(request.turn_id)
        assert record is not None and record["status"] == "completed"
        assert record["conversation_id"] == side.payload["conversation_id"]
        assert turns.path.read_bytes() == before
        turn_read_requests.append(request)
        return record

    def side_turn_read(request: ipc.NativeSavedTurnReadRequest) -> Mapping[str, object]:
        try:
            return checked_side_turn_read(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def checked_side_confirmation(
        request: ipc.NativeConversationConfirmationRequest,
    ) -> Mapping[str, object]:
        side, turn = settlement_envelopes[-2:]
        owner = confirmation_envelopes[-1]
        check_confirmation_scope(request, (side, turn, owner))
        assert turn_read_requests[-1].caller == request.caller
        assert request.terminal["id"] == owner.payload["turn_id"] == side.payload["turn_id"]
        assert request.terminal["conversation_id"] == side.payload["conversation_id"]
        row = turns.get(request.terminal["id"])
        assert row is not None and row["status"] == "completed"
        assert request.terminal == {key: row[key] for key in request.terminal}
        confirmation_requests.append(request)
        current = conversations.get(request.terminal["conversation_id"])
        if current["lifecycle"]["state"] != "completed":
            request.mark_publication_possible()
            request.assert_current()
        return conversations.confirm_saved_completion(request.terminal)

    def side_confirmation(
        request: ipc.NativeConversationConfirmationRequest,
    ) -> Mapping[str, object]:
        try:
            return checked_side_confirmation(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    def conversation_get(request: ipc.NativeConversationGetRequest) -> Mapping[str, object]:
        if request.linked_parent is not None:
            try:
                owner = linked_get_envelopes[-1]
                assert request.context is owner.context
                assert request.caller == "saved-orchestration"
                assert request.deadline_monotonic == owner.deadline_monotonic
                assert request.conversation_id == owner.payload["conversation_id"]
                assert "linked_parent" not in owner.payload
                assert owner.context.caller_principal == envelopes[-1].target_principal
                _, state = authority.inspect_lease_token(owner.lease.token.decode("ascii"))
                assert state is LeaseState.DISPATCHED
                request.assert_current()
                linked_gets.append((request, owner))
            except AssertionError as error:
                fixture_failures.append(error)
                raise
        return {"conversation": conversations.get(request.conversation_id)}

    conversation_get.supports_linked_parent = True
    conversation_get.supports_linked_recheck = True

    def observe_packvm(
        binding: ResolvedOperationBinding, reservation_id: str,
    ) -> RuntimeEvidence:
        assert not use_native, "Side Chat materialized the legacy Saved Orchestration"
        evidence = packvm_materialize(binding, reservation_id)
        materializations.append(evidence)
        return evidence

    def observe_native(
        selected: NativeSavedOrchestrationBackend, binding: ResolvedOperationBinding,
        reservation_id: str,
    ) -> RuntimeEvidence:
        evidence = native_materialize(selected, binding, reservation_id)
        materializations.append(evidence)
        return evidence

    def unexpected_saved_input(
        request: ipc.NativeSavedInputRequest,
    ) -> Mapping[str, object]:
        saved_input_requests.append(request)
        raise AssertionError("Side Chat used the ordinary Saved Input port")

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(backend, "materialize", observe_packvm)
    monkeypatch.setattr(NativeSavedOrchestrationBackend, "materialize", observe_native)
    monkeypatch.setattr(
        ipc, "capture_launcher_conversation_append_writer", lambda: ordinary_append,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_side_chat_conversation_append_writer",
        lambda: side_append if use_native_append else None,
    )
    if use_native_start:
        monkeypatch.setattr(
            ipc, "capture_launcher_saved_input_writer",
            lambda caller="saved-turn": unexpected_saved_input if caller == "saved-turn" else None,
        )
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_start_writer", lambda: ordinary_start)
    monkeypatch.setattr(
        ipc, "capture_launcher_side_chat_turn_start_writer",
        lambda: side_start if use_native_start else None,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_turn_settlement_writer",
        lambda: side_settlement if settlement else None,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_receipt_reader",
        lambda: side_receipt if settlement == "reconcile" else None,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_conversation_confirmation_writer",
        lambda: side_confirmation if settlement else None,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_turn_reader",
        lambda: side_turn_read if settlement else None,
    )
    if linked_get_enabled:
        monkeypatch.setattr(
            ipc, "capture_launcher_conversation_get_reader", lambda: conversation_get,
        )
    if use_native:
        monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", "1")
        monkeypatch.setenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", manifest)
        _publish_native_runtime_fixture(monkeypatch)
        monkeypatch.setattr(ipc, "capture_launcher_saved_orchestration_step", lambda: step)
    else:
        monkeypatch.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION", raising=False)
        monkeypatch.delenv("TOBKIRI_NATIVE_SAVED_ORCHESTRATION_MANIFEST", raising=False)
    if not calculator:
        monkeypatch.delenv("TOBKIRI_NATIVE_SIDE_CHAT_CALCULATOR", raising=False)

    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((backend,)),
        authority_approval_window_open=native_window,
    ) as (server, session, authority):
        session_ref.append(session)
        authority_ref.append(authority)
        targets = (
            side_target,
            ("tobkiri.action.turn.saved.v1", "rumi_turn_runtime_pack.turn-saved"),
            saved_target,
        )
        envelopes: list[RequestEnvelope] = []
        dispatch = session.broker._dispatch

        def observe_dispatch(
            selected: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> object:
            if (envelope.contract_id, envelope.operation_id) in targets:
                envelopes.append(envelope)
            if (envelope.contract_id, envelope.operation_id) in {
                side_target, targets[1], reconcile_target,
            }:
                settlement_envelopes.append(envelope)
            if (
                (envelope.contract_id, envelope.operation_id) == receipt_target
                and envelope.payload.get("operation") == "saved_receipt"
            ):
                receipt_envelopes.append(envelope)
            if (
                linked_get_enabled
                and (envelope.contract_id, envelope.operation_id) == receipt_target
                and envelope.payload.get("operation") == "get"
            ):
                linked_get_envelopes.append(envelope)
            if (envelope.contract_id, envelope.operation_id) == (
                completion_host.CONTRACT_ID, completion_host.OPERATION_ID,
            ):
                confirmation_envelopes.append(envelope)
            if (
                (envelope.contract_id, envelope.operation_id)
                == (completion_host.TURN_CONTRACT, completion_host.TURN_OPERATION)
                and envelope.payload.get("operation") == "get"
            ):
                turn_read_envelopes.append(envelope)
            if (
                (envelope.contract_id, envelope.operation_id) == message_target
                and envelope.payload.get("operation") == "append_saved"
            ):
                append_envelopes.append(envelope)
            if (
                (envelope.contract_id, envelope.operation_id) == start_target
                and envelope.payload.get("operation") in {"begin_saved", "claim_saved"}
            ):
                start_envelopes.append(envelope)
            return dispatch(selected, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        parent_input: dict[str, object] = {
            "id": "parent", "model_reference": "model-profile-1",
        }
        if calculator:
            parent_input["metadata"] = {
                "tool_selection": {
                    "mode": "manual", "scope": "turn", "include": ["calculator"],
                    "exclude": [], "must_use": False,
                }
            }
        conversations.create(parent_input, expected_revision=0)
        cookie, csrf, origin = _authenticate(server)
        status, catalog, _ = _request(
            server, "GET", _contract("GET", "/api/ui/catalog"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, catalog
        catalog = catalog["data"]["dynamic_host"]
        view = next(
            item["view"] for item in catalog["contributions"]
            if item["owner_pack_id"] == pack_id
            and item["contribution_id"] == "tobkiri.side-chat"
        )
        thread = view["conversation_thread"]
        manage = view["controls"][0]["operation"]
        resource = view["data_source"]
        actions = {
            item["contribution_id"]: item for item in catalog["contributions"]
            if item["kind"] == "action" and item["owner_pack_id"] == pack_id
        }
        for target in (manage, resource, thread["send"]["operation"]):
            action = actions[target["contribution_id"]]
            assert action["action_contract"] == target["contract_id"]
            assert action["operation_id"] == target["operation_id"]
        assert actions[resource["contribution_id"]]["read_only"] is True
        progress = thread["progress"]["operation"]
        progress_action, = [
            item for item in catalog["contributions"]
            if item["kind"] == "action"
            and item["contribution_id"] == progress["contribution_id"]
        ]
        assert progress_action["operation_id"] == progress["operation_id"]
        assert progress_action["action_contract"] == progress["contract_id"]
        assert progress_action["read_only"] is True
        assert not any(
            item.get("action_contract") == saved_target[0]
            for item in catalog["contributions"]
        )

        def post(
            operation: Mapping[str, str],
            payload: Mapping[str, object],
            *,
            expected_status: int = 200,
            owner_pack_id: str = pack_id,
        ) -> Mapping[str, object]:
            status, reply, _ = _request(
                server, "POST", _contract("POST", "/api/ui/capability/invoke"),
                body={
                    **{key: catalog[key] for key in (
                        "profile_id", "profile_revision", "activation_id",
                        "plan_hash", "catalog_hash",
                    )},
                    "request_id": str(uuid.uuid4()),
                    "expires_at": time.time() + 30,
                    "contribution_id": operation["contribution_id"],
                    "owner_pack_id": owner_pack_id,
                    "contract_id": operation["contract_id"],
                    "payload": payload,
                },
                headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            assert status == expected_status, (
                (reply, execution_trace) if calculator else reply
            )
            return reply["data"]

        ensure_payload = {
            "operation": "ensure", "parent_conversation_id": "parent",
            "expected_parent_revision": 1,
        }
        if not use_native:
            for invalid in (
                {"_session_id": "forged"},
                {"profile_id": "other"},
                {"expected_parent_revision": True},
            ):
                denied = post(manage, {**ensure_payload, **invalid}, expected_status=400)
                assert denied["code"] == "invalid_contract_payload"
        saved_pack_id = "tobkiri_conversation_orchestration_pack"
        denied = post({
            "contribution_id": f"pack.{saved_pack_id}.{saved_target[1]}",
            "contract_id": saved_target[0],
        }, {}, expected_status=404, owner_pack_id=saved_pack_id)
        assert denied["code"] == "unselected_contract_contribution"
        approval_pack = "rumi_host_authority_bridge_pack"
        denied = post({
            "contribution_id": f"pack.{approval_pack}.interactive_approval.approve",
            "contract_id": "tobkiri.service.interactive-approval.v1",
        }, {}, expected_status=404, owner_pack_id=approval_pack)
        assert denied["code"] == "unselected_contract_contribution"
        opened = post(manage, ensure_payload)
        source = post(resource, {
            "operation": "get", "parent_conversation_id": "parent",
        })
        assert source == opened
        parent = conversations.get("parent")
        child_id = source["conversation_id"]
        turn_id = str(uuid.uuid4())
        first = post(thread["send"]["operation"], {
            "operation": "send", "turn_id": turn_id, "content": "Side question",
            "conversation_id": child_id, "expected_child_revision": source["revision"],
            "expected_parent_revision": source["parent_revision"],
        })
        if fixture_failures:
            raise fixture_failures[0]
        assert first["status"] == (
            "reconciliation_required" if settlement == "reconcile" else "completed"
        ), first
        assert [(item.contract_id, item.operation_id) for item in envelopes] == list(targets)
        side, turn, saved = envelopes
        assert saved.payload["request"]["context_binding"]["parent_conversation_id"] == "parent"
        assert saved.payload["request"]["conversation_id"] == child_id
        if calculator:
            assert saved.payload["request"]["tool_selection"] == {
                "mode": "manual", "scope": "turn", "include": ["calculator"],
                "exclude": [], "must_use": False,
            }
        if linked_get_enabled:
            assert linked_gets
            modes_by_nonce: dict[str, list[str]] = {}
            for (child_read, child_owner), (parent_read, parent_owner) in zip(
                linked_gets[::2], linked_gets[1::2], strict=True,
            ):
                assert child_read.conversation_id == child_id
                assert parent_read.conversation_id == "parent"
                child_hint, parent_hint = child_read.linked_parent, parent_read.linked_parent
                assert child_hint is not None and parent_hint is not None
                assert child_hint.nonce == parent_hint.nonce
                modes_by_nonce.setdefault(child_hint.nonce, []).extend(
                    (child_hint.mode, parent_hint.mode),
                )
                for owner in (child_owner, parent_owner):
                    _, state = authority.inspect_lease_token(owner.lease.token.decode("ascii"))
                    assert state is LeaseState.COMMITTED
            recheck_modes = ["retain-for-recheck", "reuse", "recheck-child", "recheck-parent"]
            if calculator:
                assert all(modes == ["retain", "reuse"] for modes in modes_by_nonce.values())
            else:
                assert recheck_modes in modes_by_nonce.values()
            assert all(
                modes in (["retain", "reuse"], recheck_modes)
                for modes in modes_by_nonce.values()
            )
            assert len({owner.lease.token for _, owner in linked_gets}) == len(linked_gets)
        assert len({item.lease.token for item in envelopes}) == 3
        assert saved.deadline_monotonic <= turn.deadline_monotonic <= side.deadline_monotonic
        chain = []
        for envelope in envelopes:
            lease, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
            assert state is LeaseState.COMMITTED
            chain.append((lease.caller.function_id, lease.target.function_id))
        assert chain == [
            ("shell.tauri.default", f"{pack_id}.turn"),
            (f"{pack_id}.turn", "rumi_turn_runtime_pack.turn-runtime.saved"),
            ("rumi_turn_runtime_pack.turn-runtime.saved", _SavedPackVmBackend._FUNCTION_ID),
        ]
        (evidence,) = materializations
        assert evidence.domain_ref == saved.target_domain
        domain = authority.get_domain(saved.target_domain.value)
        assert domain is not None
        if use_native:
            assert saved.resource_reservation_id is not None
            assert saved.resource_reservation_id not in {
                side.resource_reservation_id, turn.resource_reservation_id,
            }
            assert domain.boundary is DomainBoundary.WASM_COMPONENT
            assert evidence.executable_digest == manifest
            assert evidence.guest_execution_boundary == "wasm-component"
            assert evidence.resource_reservation_id == saved.resource_reservation_id
            assert step_inputs[0] == saved.payload
            stages = [item.get("state", {}).get("stage") for item in step_inputs]
            if calculator:
                assert stages[:4] == [None, "read", "user", "ai"]
                assert stages[-1] == "assistant"
                assert stages.count("ai") >= 2
            else:
                assert stages == [None, "read", "user", "ai", "assistant"]
        else:
            assert not step_inputs

        child = conversations.get(child_id)
        assert [(message["role"], message["content"]) for message in child["messages"]] == [
            ("user", "Side question"), ("assistant", "Side answer"),
        ]
        assert conversations.get("parent") == parent
        receipt = conversations.saved_receipt(turn_id)
        recovered = post(thread["reconcile"]["operation"], {
            "operation": "reconcile", "conversation_id": child_id, "turn_id": turn_id,
        })
        if fixture_failures:
            raise fixture_failures[0]
        assert recovered["turn"]["status"] == "completed", recovered
        assert recovered["turn"]["result_reference"] == receipt["result_reference"]
        if settlement == "reconcile":
            confirmed_child = conversations.get(child_id)
            assert confirmed_child["lifecycle"]["state"] == "completed"
            assert confirmed_child["messages"] == child["messages"]
            assert confirmed_child["conversation_revision"] == child["conversation_revision"]
            replay = post(thread["reconcile"]["operation"], {
                "operation": "reconcile", "conversation_id": child_id, "turn_id": turn_id,
            })
            assert replay["turn"] == recovered["turn"]
            assert conversations.get(child_id) == confirmed_child
        else:
            assert recovered["turn"] == first["turn"]
            assert conversations.get(child_id) == child
        assert len(ai_calls) == (2 if calculator else 1)
        assert len(materializations) == 1
        assert len(append_envelopes) == 2
        assert not ordinary_append_requests
        assert [request.request["message"]["role"] for request in append_requests] == (
            ["user", "assistant"] if use_native_append else []
        )
        for request in append_requests:
            with pytest.raises(PermissionError):
                request.assert_current()
        assert not saved_input_requests
        assert len(start_envelopes) == 2
        assert [request.action for request in start_requests] == (
            ["begin", "claim"] if use_native_start else []
        )
        for request in start_requests:
            with pytest.raises(PermissionError):
                request.assert_current()
        expected_settlement = ["side-chat-turn"] if settlement else []
        if settlement == "reconcile":
            expected_settlement.append("side-chat-reconcile")
        assert [request.caller for request in settlement_requests] == expected_settlement
        for request in settlement_requests:
            with pytest.raises(PermissionError):
                request.assert_current()
        assert [request.caller for request in receipt_reads] == (
            ["side-chat-reconcile"] if settlement == "reconcile" else []
        )
        for request in receipt_reads:
            with pytest.raises(PermissionError):
                request.assert_current()
        expected_confirmations = {
            None: [],
            "send": ["side-chat-turn", "side-chat-reconcile"],
            "reconcile": ["side-chat-reconcile", "side-chat-reconcile"],
        }[settlement]
        for requests in (turn_read_requests, confirmation_requests):
            assert [request.caller for request in requests] == expected_confirmations
            for request in requests:
                with pytest.raises(PermissionError):
                    request.assert_current()
        if calculator:
            assert selected_tools
            assert all(item == selected_tools[0] for item in selected_tools)
            assert [item["function"]["name"] for item in selected_tools[0]["tools"]] == [
                "calculator",
            ]
            assert len(tool_requests) == len(tool_results) == 1
            assert tool_requests[0]["expected_definition_hash"] == (
                selected_tools[0]["definitions"]["calculator"]
            )
            assert {
                key: tool_requests[0][key] for key in ("tool_id", "tool_call_id", "arguments")
            } == {
                "tool_id": "calculator",
                "tool_call_id": "calc-1",
                "arguments": {"expression": "6*7"},
            }
            assert tool_results[0]["status"] == "success"
            assert tool_results[0]["result"] == "Calculated: 6*7 = 42"
            assert len(native_calculator_validations) == 1
            assert native_calculator_validations[0].caller == "side-chat"
            assert len(native_calculator_calls) == 1
            assert native_calculator_calls[0].caller == "side-chat"
            for request in (*native_calculator_validations, *native_calculator_calls):
                with pytest.raises(AuthorityDenied, match="native saved operation parent changed"):
                    request.assert_current()
            assert len(native_commands) == len(native_decisions) == 1
            phases = [
                "calculator-validation", "approval-window-opened",
                "approval-committed", "calculator-evaluation",
            ]
            assert [execution_trace.index(phase) for phase in phases] == sorted(
                execution_trace.index(phase) for phase in phases
            )


def test_saved_http_rejects_owned_context_before_writes_but_allows_text(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise owned context rejection through real HTTP, Broker and stores."""
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import TARGETS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from tobkiri_host.runtime import V4DispatchSession

    original = V4DispatchSession.invoke
    reads, ai_calls = [], []

    def invoke(self, contract_id, operation_id, payload, **kwargs):
        if (contract_id, operation_id) == READINESS:
            # This explicit AI adapter implements buffered completion only.
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract_id, operation_id) == TARGETS[2]:
            ai_calls.append(payload)
            return {"status": "ok", "output": "Hi"}
        result = original(self, contract_id, operation_id, payload, **kwargs)
        if (contract_id, operation_id) == TARGETS[0] and payload.get("operation") == "get":
            reads.append(payload["conversation_id"])
        return result

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    servers = _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    )
    server, _session, _authority = next(servers)
    try:
        store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
        cookie, csrf, origin = _authenticate(server)
        contexts = (
            {"metadata": {"workspaceId": "workspace-1"}},
            {"metadata": {"shared_read_only": True}},
            {"conversation_kind": "operations_company"},
            {"model_reference": None},
            {"model_reference": "   "},
            {"title": "stale revision"},
            {"metadata": {"icon": "chat"}},
        )
        for index, context in enumerate(contexts):
            conversation_id = f"context-{index}"
            store.create(
                {
                    "id": conversation_id,
                    "model_reference": "model-profile-1",
                    **context,
                },
                expected_revision=index,
            )
            before = store.path.read_bytes()
            status, payload, _ = _request(
                server,
                "POST",
                _contract("POST", "/api/chat/turn"),
                body={
                    "request": {
                        "turn_id": f"turn-{index}",
                        "conversation_id": conversation_id,
                        "conversation_revision": 2 if index == 5 else 1,
                        "content": "Hello",
                    }
                },
                headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            assert conversation_id in reads  # Not a missing route/auth rejection.
            if index < len(contexts) - 1:
                assert status != 200, payload
                assert store.path.read_bytes() == before
                assert not ai_calls
                assert not list((tmp_path / "user-data").rglob("turns.sqlite3"))
            else:
                assert status == 200, payload
                assert len(ai_calls) == 1
                assert [item["content"] for item in store.get(conversation_id)["messages"]] == [
                    "Hello",
                    "Hi",
                ]
    finally:
        servers.close()


def test_saved_stop_http_signals_only_the_original_owner(tmp_path, monkeypatch) -> None:
    """Real HTTP/Host/Broker cancellation; the AI and guest remain explicit adapters."""
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import TARGETS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from tobkiri_host.runtime import V4DispatchSession
    from tobkiri_host.operation_cancellation import OwnedCancellationBinding

    entered, observed = threading.Event(), threading.Event()
    release_child, child_exited, scope_exited = (threading.Event() for _ in range(3))
    signals = []
    original_track = OwnedCancellationBinding.track

    @contextmanager
    def track(binding, reference):
        try:
            with original_track(binding, reference):
                yield
        finally:
            scope_exited.set()

    monkeypatch.setattr(OwnedCancellationBinding, "track", track)
    original = V4DispatchSession.invoke

    def invoke(self, contract_id, operation_id, payload, **kwargs):
        if (contract_id, operation_id) == READINESS:
            # Cancellation is tested through the buffered AI adapter below.
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract_id, operation_id) == TARGETS[2]:
            signal = kwargs["parent_cancellation"]
            signals.append(signal)
            entered.set()
            if signal.wait(8):
                observed.set()
            try:
                assert release_child.wait(8), "test did not release nested execution"
                raise RuntimeError("test AI stopped without a result")
            finally:
                child_exited.set()
        return original(self, contract_id, operation_id, payload, **kwargs)

    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    servers = _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
    )
    server, _session, _authority = next(servers)
    try:
        store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
        store.create(
            {"id": "conversation-1", "model_reference": "model-profile-1"}, expected_revision=0
        )
        cookie, csrf, origin = _authenticate(server)
        foreign_cookie, foreign_csrf, _ = _authenticate(server)

        def post(path, body, *, foreign=False):
            return _request(
                server,
                "POST",
                _contract("POST", path),
                body=body,
                headers={
                    "Cookie": foreign_cookie if foreign else cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": foreign_csrf if foreign else csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )

        before = store.path.read_bytes()
        status, absent, _ = post("/api/chat/turn/stop", {"turn_id": "turn-stop-1"})
        assert status != 200, absent
        assert store.path.read_bytes() == before
        assert not list((tmp_path / "user-data").rglob("turns.sqlite3"))
        body = {
            "request": {
                "turn_id": "turn-stop-1",
                "conversation_id": "conversation-1",
                "conversation_revision": 1,
                "content": "Hello",
            }
        }
        with ThreadPoolExecutor(max_workers=1) as pool:
            sent = pool.submit(post, "/api/chat/turn", body)
            try:
                assert entered.wait(8), "saved execution did not reach the AI adapter"
                status, denied, _ = post(
                    "/api/chat/turn/stop", {"turn_id": "turn-stop-1"}, foreign=True
                )
                assert status != 200, denied
                assert not signals[0].is_set()
                status, invalid, _ = post(
                    "/api/chat/turn/stop", {"turn_id": "turn-stop-1", "approved": True}
                )
                assert status == 400, invalid
                status, receipt, _ = post("/api/chat/turn/stop", {"turn_id": "turn-stop-1"})
                assert status == 200, receipt
                assert receipt["data"] == {
                    "status": "cancellation_requested",
                    "turn_id": "turn-stop-1",
                    "stopped": False,
                }
                event_status, event_read, _ = _request(
                    server,
                    "GET",
                    _contract("GET", "/api/chat/turn/events")
                    + "?turn_id=turn-stop-1&conversation_id=conversation-1",
                    headers={
                        "Cookie": cookie,
                        "Origin": origin,
                        "X-Rumi-CSRF": csrf,
                        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    },
                )
                assert event_status == 200, event_read
                assert event_read["data"]["terminal"] is None
                assert event_read["data"]["events"][-1]["name"] == (
                    "turn.cancellation_requested"
                )
                assert observed.wait(2)
                sent.result(timeout=5)
                assert scope_exited.wait(2), "Host wrapper must exit before the child"
                assert not child_exited.is_set()
                assert len(signals) == 1
            finally:
                release_child.set()
                for signal in signals:
                    signal.set()
        assert child_exited.wait(2)
        # No assistant result was produced. Reconciliation and duplicate send
        # cannot invent one, replay the Provider, or append the user twice.
        after_stop = store.path.read_bytes()
        for path, payload in (
            ("/api/chat/turn/reconcile", {"turn_id": "turn-stop-1"}),
            ("/api/chat/turn", body),
        ):
            status, pending, _ = post(path, payload)
            assert status == 200, pending
            assert pending["data"]["turn"]["status"] in {"running", "waiting"}
            assert pending["data"]["turn"].get("result_reference") is None
        assert store.path.read_bytes() == after_stop
        assert [message["content"] for message in store.get("conversation-1")["messages"]] == [
            "Hello"
        ]
        assert len(signals) == 1
        previous_capture = server._dispatch_session
        status, restarted, _ = post("/api/pack-control/restart", {})
        assert status == 200, restarted
        assert server._dispatch_session is not previous_capture
        cookie, csrf, origin = _authenticate(server)
        status, lost_handle, _ = post("/api/chat/turn/stop", {"turn_id": "turn-stop-1"})
        assert status == 200, lost_handle
        assert lost_handle["data"] == {
            "status": "cancellation_requested",
            "turn_id": "turn-stop-1",
            "stopped": False,
        }
        # A fresh capture is not permission to claim the durable turn again.
        for path, payload in (
            ("/api/chat/turn/reconcile", {"turn_id": "turn-stop-1"}),
            ("/api/chat/turn", body),
        ):
            status, recovered, _ = post(path, payload)
            assert status == 200, recovered
            assert recovered["data"]["turn"]["status"] in {"running", "waiting"}
            assert recovered["data"]["turn"].get("result_reference") is None
        assert store.path.read_bytes() == after_stop
        assert len(signals) == 1
    finally:
        servers.close()


def test_native_stop_http_borrows_only_the_signed_root_turn_and_preserves_uncertainty(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime import native_provider_prepare_ipc as ipc
    from ecosystem.rumi_turn_runtime_pack.runtime.durable import DurableTurnRuntime

    store = DurableTurnRuntime("defaults", user_data_root=tmp_path / "user-data")
    native_calls = []

    def write(borrow: ipc.NativeSavedTurnCancellationRequest) -> Mapping[str, Any]:
        borrow.assert_current()
        assert borrow.context.profile_id == "defaults"
        assert borrow.runtime_instance == server._native_provider_prepare_instance
        assert borrow.action == "request"
        native_calls.append(borrow.turn_id)
        if borrow.turn_id == "turn-stop-legacy":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        borrow.mark_publication_possible()
        row = store.request_saved_cancellation(borrow.turn_id)
        if borrow.turn_id == "turn-stop-reply-lost":
            raise ipc.NativeSavedTurnCancellationPublicationUnconfirmed()
        return row

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_cancellation_writer", lambda: write)
    servers = _captured_production_server(tmp_path, monkeypatch)
    server, _session, _authority = next(servers)
    try:
        cookie, csrf, origin = _authenticate(server)
        route = _contract("POST", "/api/chat/turn/stop")
        for turn_id in ("turn-stop-native", "turn-stop-legacy", "turn-stop-reply-lost"):
            row = store.begin_saved({"request": {
                "turn_id": turn_id, "conversation_id": turn_id,
                "conversation_revision": 1, "content": "original turn",
            }})
            for phase in ("running", "waiting"):
                row = store.mutate(
                    "transition", turn_id, expected_revision=row["revision"], status=phase,
                )
            responded, result, _ = _request(
                server, "POST", route, body={"turn_id": turn_id},
                headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            if turn_id == "turn-stop-reply-lost":
                assert responded >= 400 and result["success"] is False, result
            else:
                assert responded == 200 and result["data"] == {
                    "status": "cancellation_requested", "turn_id": turn_id, "stopped": False,
                }
            saved = store.get(turn_id)
            assert saved is not None
            assert saved["status"] == "waiting"
            assert saved["revision"] == row["revision"] + 1
            assert saved["events"][-1]["name"] == "turn.cancellation_requested"
        assert native_calls == ["turn-stop-native", "turn-stop-legacy", "turn-stop-reply-lost"]
    finally:
        servers.close()


@pytest.mark.parametrize("mode", ["queue-only", "legacy", "lost-reply", "linked-drained"])
def test_native_guidance_stop_http_uses_the_signed_stop_and_exact_child(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str,
) -> None:
    from concurrent.futures import Future, ThreadPoolExecutor
    from core_runtime import native_provider_prepare_ipc as ipc
    from tests.test_saved_turn_guidance_owner import _OwnerSession, _followup, _settled_parent
    from tobkiri_host.operation_cancellation import (
        OwnedCancellationHandles,
        nested_cancellation_proof_for,
    )

    owner = _OwnerSession(tmp_path / "user-data")
    parent = _settled_parent(owner)
    child_id = None
    if mode == "linked-drained":
        followup = _followup(parent)
        owner.turns.reserve_guidance_followup("turn-1", "guidance-1", "turn-1", followup)
        child_id = owner.turns.claim_saved(followup)["turn"]["id"]
    prepared = []
    confirmations = []
    captures = []
    original_bind = OwnedCancellationHandles.bind

    def bind(registry, **binding):
        if binding["role"] == "stop":
            captures.append((registry, binding))
        return original_bind(registry, **binding)

    def guide(borrow: ipc.NativeGuidanceStopRequest) -> Mapping[str, Any]:
        borrow.assert_current()
        assert borrow.context.profile_id == "defaults"
        assert borrow.runtime_instance == server._native_provider_prepare_instance
        assert borrow.turn_id == "turn-1"
        assert borrow.expected_active_turn_id == child_id
        prepared.append((borrow.turn_id, borrow.expected_active_turn_id))
        if mode == "legacy":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        borrow.mark_publication_possible()
        receipt = owner.turns.prepare_guidance_stop("turn-1", expected_active_turn_id=child_id)
        assert receipt is not None
        if mode == "lost-reply":
            raise ipc.NativeSavedTurnCancellationPublicationUnconfirmed()
        return {key: receipt[key] for key in ("active_turn_id", "cancelled_guidance")}

    def confirm(borrow: ipc.NativeSavedTurnCancellationRequest) -> Mapping[str, Any]:
        borrow.assert_current()
        assert borrow.action == "confirm" and borrow.turn_id == child_id
        confirmations.append(borrow.turn_id)
        borrow.mark_publication_possible()
        return owner.turns.confirm_saved_cancellation(borrow.turn_id)

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_guidance_stop_writer", lambda: guide)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_cancellation_writer", lambda: confirm)
    monkeypatch.setattr(OwnedCancellationHandles, "bind", bind)
    servers = _captured_production_server(tmp_path, monkeypatch)
    server, _session, _authority = next(servers)
    try:
        cookie, csrf, origin = _authenticate(server)
        route = _contract("POST", "/api/chat/turn/stop")

        def stop(turn_id: str, *, session: tuple[str, str, str] = (cookie, csrf, origin)):
            request_cookie, request_csrf, request_origin = session
            return _request(
                server, "POST", route, body={"turn_id": turn_id},
                headers={
                    "Cookie": request_cookie, "Origin": request_origin,
                    "X-Rumi-CSRF": request_csrf, "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )

        if child_id is not None:
            # A reserved child with no live handle must never prepare a write.
            assert stop("turn-1")[0] >= 400
            assert not prepared
            registry, binding = captures[-1]
            execution = replace(binding["envelope"], cancellation_requested=threading.Event())
            execute = original_bind(registry, **{
                **binding, "envelope": execution, "role": "execute", "guard": lambda: None,
            })
            registered = threading.Event()

            def drain_execution() -> None:
                with execute.track(child_id):
                    proof = nested_cancellation_proof_for(
                        execution, binding["owner_principal"], binding["owner_session"],
                    )
                    assert proof is not None
                    nested_id = proof.reserve_child(replace(execution))
                    nested: Future[None] = Future()
                    proof.bind_child(nested_id, nested)
                    registered.set()
                    assert execution.cancellation_requested.wait(10)
                    assert owner.turns.get(child_id)["events"][-1]["name"] == (
                        "turn.cancellation_requested"
                    )
                    proof.record_backend_cancellation(nested_id, nested)
                    nested.set_result(None)
                    proof.record_resource_drain(nested)

            foreign_session = _authenticate(server)
            with ThreadPoolExecutor(max_workers=1) as pool:
                worker = pool.submit(drain_execution)
                assert registered.wait(10)
                assert stop("turn-1", session=foreign_session)[0] >= 400
                assert not prepared and not execution.cancellation_requested.is_set()
                status, result, _ = stop("turn-1")
                worker.result(timeout=10)
            assert status == 200 and result["data"] == {
                "status": "stopped_confirmed", "turn_id": "turn-1", "stopped": True,
            }
            assert owner.turns.get(child_id)["status"] == "cancelled"
            assert confirmations == [child_id]
        else:
            status, result, _ = stop("turn-1")
            if mode == "lost-reply":
                assert status >= 400 and result["success"] is False
            else:
                assert status == 200 and result["data"] == {
                    "status": "cancellation_requested", "turn_id": "turn-1", "stopped": False,
                }
            assert owner.turns.get("turn-1")["guidance"][0]["status"] == "failed"
            assert not confirmations
        assert prepared == [("turn-1", child_id)]
        assert owner.turns.get("turn-1")["status"] == "completed"
    finally:
        servers.close()


def test_preferences_write_uses_captured_owner_and_preserves_private_state(
    settings_vertical_server,
    tmp_path: Path,
) -> None:
    """Authenticated display patches cross the real Broker, not a local writer."""
    server, _session, _authority = settings_vertical_server
    storage = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
    storage.parent.mkdir(parents=True, exist_ok=True)
    original = {
        "general": {"composer_placeholder": "Before", "private": "owner-only"},
        "models": {"google_api_key": "private-test-value"},
        "_settings_revision": 7,
    }
    storage.write_text(json.dumps(original), encoding="utf-8")
    before = storage.read_bytes()
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
    route = _contract("PUT", "/api/ui/settings")
    body = {"changes": {"general": {"composer_placeholder": "After"}}, "expected_revision": 7}
    status, payload, _ = _request(server, "PUT", route, body=body)
    assert status in {401, 403}, payload
    for extra in ({"profile_id": "other"}, {"approved": True}, {"path": str(storage)}):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(server, "PUT", route, body={**body, **extra}, headers=headers)
        assert status == 400, payload
    assert storage.read_bytes() == before
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(server, "PUT", route, body=body, headers=headers)
    assert status == 200, payload
    assert payload["data"] == {"values": body["changes"], "document_revision": 8}
    persisted = json.loads(storage.read_text(encoding="utf-8"))
    assert persisted["general"] == {"composer_placeholder": "After", "private": "owner-only"}
    assert persisted["models"] == original["models"]
    after = storage.read_bytes()
    for invalid in (
        body,
        {"changes": {"models": {"google_api_key": "replacement"}}, "expected_revision": 8},
    ):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(server, "PUT", route, body=invalid, headers=headers)
        assert status != 200, payload
        assert storage.read_bytes() == after


def test_native_preferences_write_preserves_authenticated_http_journal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Only the admitted Preferences PUT can permit a native publication."""
    from core_runtime.authority.v4 import AuthorityDenied
    from tobkiri_host.credential_store import host_credential_store_factory

    storage = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
    route = _contract("PUT", "/api/ui/settings")
    operation = "tobkiri_ui_settings_pack.preferences-write"
    observed: list[RequestEnvelope] = []
    borrowed: list[NativeUiPreferencesRequest] = []
    mode = "unsupported"

    def native_preferences(request: NativeUiPreferencesRequest) -> Mapping[str, Any]:
        envelope = observed[-1]
        scope = current_ui_preferences_http_scope()
        assert scope is not None and scope.session is session
        assert envelope.operation_id == operation
        assert envelope.resource_reservation_id is not None
        assert request.context is envelope.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.request == body
        assert envelope.payload == {**body, "profile_id": "defaults"}
        request.assert_current()
        borrowed.append(request)
        assert not ui_preferences_publication_possible(envelope)
        if mode == "unsupported":
            raise NativeUiPreferencesUnsupported("test compatibility codec")
        if mode in {"invalid", "denied", "conflict", "settings-corrupt"}:
            raise NativeUiPreferencesFailure(mode)
        if mode == "prepermit-failure":
            raise RuntimeError("test transport failure before permit")
        if mode == "reply-without-permit":
            return {
                "values": body["changes"],
                "document_revision": body["expected_revision"] + 1,
            }
        request.confirm_publication()
        assert ui_preferences_publication_possible(envelope)
        assert not ui_preferences_publication_possible(replace(envelope))
        if mode == "lost":
            raise NativeUiPreferencesPublicationUnconfirmed("test lost acknowledgement")
        if mode == "unsupported-after-permit":
            raise NativeUiPreferencesUnsupported("test late compatibility response")
        if mode == "malformed":
            return {"values": {}, "document_revision": body["expected_revision"] + 1}
        return {
            "values": body["changes"],
            "document_revision": body["expected_revision"] + 1,
        }

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_preferences=native_preferences,
    ) as (server, session, _authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id == operation:
                observed.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        storage.parent.mkdir(parents=True, exist_ok=True)
        storage.write_bytes(b"{}")
        body = {"changes": {"general": {"language": "ja"}}, "expected_revision": 0}
        status, result, _ = _request(server, "PUT", route, body=body)
        assert status in {401, 403} and not borrowed, result
        cookie, csrf, origin = _authenticate(server)

        def put(
            request_id: str, payload: Mapping[str, Any] | None = None,
        ) -> tuple[int, dict[str, Any]]:
            status, result, _ = _request(
                server, "PUT", route, body=body if payload is None else payload,
                headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": request_id,
                },
            )
            return status, result

        for field, value in (("profile_id", "defaults"), ("mutation_id", "attempt-1")):
            status, result = put(str(uuid.uuid4()), {**body, field: value})
            assert status == 400 and not borrowed, result

        request_id = str(uuid.uuid4())
        status, result = put(request_id)
        assert status == 200, result
        assert result["data"] == {"values": body["changes"], "document_revision": 1}
        assert put(request_id) == (status, result)
        assert len(borrowed) == 1
        original = storage.read_bytes()
        assert json.loads(original) == {
            "general": {"language": "ja"}, "_settings_revision": 1,
        }

        status, stale = put(str(uuid.uuid4()))
        assert status == 503 and stale["data"]["code"] == "API_FAILURE", stale
        assert storage.read_bytes() == original

        body = {"changes": {"general": {"language": "en"}}, "expected_revision": 1}
        for failure, expected_status, code in (
            ("invalid", 400, "INVALID_REQUEST"),
            ("settings-corrupt", 400, "INVALID_REQUEST"),
            ("denied", 503, "API_FAILURE"),
            ("conflict", 503, "API_FAILURE"),
            ("prepermit-failure", 503, "API_FAILURE"),
            ("reply-without-permit", 503, "API_FAILURE"),
        ):
            mode = failure
            count = len(borrowed)
            request_id = str(uuid.uuid4())
            status, result = put(request_id)
            assert status == expected_status and result["data"]["code"] == code, result
            assert put(request_id) == (status, result)
            assert len(borrowed) == count + 1
            assert storage.read_bytes() == original

        for mode in ("lost", "unsupported-after-permit", "malformed"):
            count = len(borrowed)
            request_id = str(uuid.uuid4())
            status, result = put(request_id)
            assert status == 409, result
            assert result["data"] == {
                "state": "indeterminate",
                "code": "operation_reconciliation_required",
                "request_id": request_id,
                "retryable": False,
                "write_set": [],
            }
            replay_status, replay = put(request_id)
            assert replay_status == 409, replay
            assert replay["data"]["state"] == "indeterminate"
            assert replay["data"]["result"] is None
            assert len(borrowed) == count + 1
            assert storage.read_bytes() == original

        mode = "success"
        journal = server._operation_journal
        finish = journal.finish_operation

        def lose_journal_ack(request_id: str, **details: Any) -> Mapping[str, object]:
            finish(request_id, **details)
            raise RuntimeError("test durable journal acknowledgement loss")

        count = len(borrowed)
        request_id = str(uuid.uuid4())
        with monkeypatch.context() as scoped:
            scoped.setattr(journal, "finish_operation", lose_journal_ack)
            status, result = put(request_id)
        assert status == 200, result
        assert result["data"] == {"values": body["changes"], "document_revision": 2}
        assert put(request_id) == (status, result)
        assert len(borrowed) == count + 1
        assert storage.read_bytes() == original

        with pytest.raises((AuthorityDenied, PermissionError)):
            borrowed[-1].confirm_publication()


def test_manual_runtime_mode_selection_round_trips_through_real_broker(
    settings_vertical_server,
    tmp_path: Path,
) -> None:
    """Both booleans cross the captured input/output schemas and owner CAS."""
    from tobkiri_host.errors import ResolutionError
    from tobkiri_protocol.errors import CanonicalizationError

    server, _session, _authority = settings_vertical_server
    storage = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
    storage.parent.mkdir(parents=True, exist_ok=True)
    original = {
        "general": {"private": "owner-only"},
        "models": {"private": "unrelated-owner-value"},
        "_settings_revision": 7,
    }
    storage.write_text(json.dumps(original), encoding="utf-8")
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
    route = _contract("PUT", "/api/ui/settings")
    catalog = _session.broker._catalog
    binding = catalog.resolve_pinned(
        "tobkiri.action.ui.preferences.v1",
        "tobkiri_ui_settings_pack.preferences-write",
    )
    float_changes = {"general": {"manual_runtime_mode_selection": 1.0}}
    float_request = {
        "profile_id": "defaults", "changes": float_changes, "expected_revision": 7,
    }
    # Floats are outside canonical HTTP payloads. Exercise the captured
    # operation's two schemas and the earlier canonical boundary directly.
    with pytest.raises(CanonicalizationError):
        canonical_digest(float_request)
    with pytest.raises(ResolutionError, match="input schema validation failed"):
        catalog.validate_input(binding, float_request)
    with pytest.raises(ResolutionError, match="output schema validation failed"):
        catalog.validate_output(
            binding, {"values": float_changes, "document_revision": 8},
        )
    for revision, enabled in ((7, True), (8, False)):
        changes = {"general": {"manual_runtime_mode_selection": enabled}}
        body = {"changes": changes, "expected_revision": revision}
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(
            server, "PUT", route, body=body, headers=headers,
        )
        assert status == 200, payload
        assert payload["data"] == {
            "values": changes, "document_revision": revision + 1,
        }
        assert payload["data"]["values"]["general"][
            "manual_runtime_mode_selection"
        ] is enabled
        persisted = json.loads(storage.read_text(encoding="utf-8"))
        assert persisted == {
            **original,
            "general": {"private": "owner-only", **changes["general"]},
            "_settings_revision": revision + 1,
        }
        assert persisted["general"]["manual_runtime_mode_selection"] is enabled
        before = storage.read_bytes()
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        stale_status, stale_payload, _ = _request(
            server, "PUT", route, body=body, headers=headers,
        )
        assert stale_status != 200, stale_payload
        assert storage.read_bytes() == before


def test_manual_runtime_mode_selection_schema_rejects_nonboolean_without_write(
    settings_vertical_server,
    tmp_path: Path,
) -> None:
    """The public Broker rejects malformed fields before owner persistence."""
    server, _session, _authority = settings_vertical_server
    storage = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
    cookie, csrf, origin = _authenticate(server)
    for value in ("true", "false", 1, 0, None, {}, []):
        status, payload, _ = _request(
            server,
            "PUT",
            _contract("PUT", "/api/ui/settings"),
            body={
                "changes": {"general": {"manual_runtime_mode_selection": value}},
                "expected_revision": 0,
            },
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status != 200, (value, payload)
        assert not storage.exists(), value


def test_native_workflow_messages_runs_the_original_signed_step_without_packvm(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.messages import (
        tobkiri_packvm_invoke,
    )
    from tests.test_voice_workflow_e2e_v4 import _invoke, _run_step
    from tobkiri_host.native_workflow_messages import WORKFLOW_MESSAGES

    input_data = {
        "conversation": {
            "messages": [
                {"id": "u", "role": "user", "status": "complete", "content": "日本語"},
                {"id": "a", "parent_id": "u", "role": "assistant",
                 "status": "complete", "content": "応答"},
            ],
            "current_node_id": "a",
        },
        "system_prompt": None,
    }
    requests = []
    expected = tobkiri_packvm_invoke(WORKFLOW_MESSAGES[1], input_data)

    def build(request: ipc.NativeWorkflowMessagesRequest) -> dict:
        request.assert_current()
        assert request.input == input_data
        assert request.context.target_domain_id.startswith("domain.provider.workflow-messages-wasm.")
        requests.append(request)
        return expected

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_workflow_messages", lambda: ("sha256:" + "a" * 64, build),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_disabled=True,
    ) as (_server, session, _authority):
        session.assert_operation_ready(*WORKFLOW_MESSAGES)
        with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
            session.context_for(*WORKFLOW_MESSAGES, "external-panel")
        palette = _invoke(session, "operation.palette", {})["operations"]
        operation = next(
            item for item in palette
            if (item["contract_id"], item["operation_id"]) == WORKFLOW_MESSAGES
        )
        request = {
            key: operation[key] for key in (
                "contract_id", "contract_revision_digest", "operation_id", "function_principal_id",
            )
        }
        created = _invoke(session, "definition.create", {
            "definition_id": "workflow.native-messages",
            "document": {
                "workflow_api_version": "io.tobkiri.workflow.v4",
                "steps": [{"id": "build", "request": {**request, "input": input_data}}],
            },
        })
        _invoke(session, "definition.publish", {
            "definition_id": "workflow.native-messages", "if_match": created["etag"],
        })
        _invoke(session, "run.create", {
            "definition_id": "workflow.native-messages", "run_id": "native-messages", "inputs": {},
        })
        attempt = _run_step(session, "native-messages", "build")
        assert attempt["state"] == "succeeded", attempt
        assert len(requests) == 1
        with pytest.raises(AuthorityDenied):
            requests[0].assert_current()


def test_native_presentation_preserves_exact_nested_broker_edges_without_packvm(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied
    from core_runtime.invocation_scope_v4 import execution_session_id
    from ecosystem.defaultspack.runtime.application_presentation import (
        tobkiri_packvm_invoke,
    )

    target = (
        "tobkiri.resource.application.presentation.v1", "defaultspack.presentation.read",
    )
    routes = {
        "settings": "/api/ui/settings",
        "catalog": "/api/ui/full-catalog",
        "commands": "/api/command-protocol/v1/catalog",
    }
    manifest = "sha256:" + "a" * 64
    executions = []
    envelopes = {}
    revoke_during_reply = None

    def present(request: ipc.NativeApplicationPresentationRequest) -> dict:
        request.assert_current()
        executions.append(request)
        result = tobkiri_packvm_invoke(target[1], request.input)
        if revoke_during_reply is not None:
            revoke_during_reply(request)
        return result

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_application_presentation", lambda: (manifest, present),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_disabled=True,
    ) as (server, session, authority):
        session.assert_operation_ready(*target)
        original_dispatch = session.broker._dispatch

        def dispatch(backend, envelope: RequestEnvelope, *args, **kwargs):
            envelopes[envelope.context] = envelope
            return original_dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", dispatch)
        with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
            session.context_for(*target, "external-panel")
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
        status, doctor, _ = _request(server, "GET", "/api/v4/packvm/doctor", headers=headers)
        assert status == 503, doctor
        assert doctor["data"] is None
        assert doctor["error"] == "PackVM lifecycle is unavailable"
        for role, path in routes.items():
            status, payload, _ = _request(
                server, "GET", _contract("GET", path),
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            assert status == 200, (path, payload)
            assert executions[-1].role == role

        status, payload, _ = _request(
            server, "POST", _contract("POST", "/api/command-protocol/v1/invoke"),
            body={
                "command_ref": "defaultspack:help", "args": {}, "mode": "chat",
                "invocation_id": f"help-{uuid.uuid4()}",
            },
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, payload
        assert payload["data"]["legacy_result"]["action"] == "open_command_help"
        assert [entry.role for entry in executions] == [
            "settings", "catalog", "commands",
        ]
        assert len({entry.context.target_domain_id for entry in executions}) == 3
        assert len({entry.context.caller_principal for entry in executions}) == 3
        for entry in executions:
            child = envelopes[entry.context]
            parent = next(
                envelope for envelope in envelopes.values()
                if envelope.target_principal == entry.context.caller_principal
                and child.context.caller_session_id.startswith(execution_session_id(envelope))
            )
            assert child.lease.token != parent.lease.token
            assert child.resource_reservation_id != parent.resource_reservation_id
            assert entry.deadline_monotonic == child.deadline_monotonic
            assert entry.deadline_monotonic <= parent.deadline_monotonic
            assert authority.get_domain(entry.context.target_domain_id).boundary.value == (
                "wasm_component"
            )

        def revoke_during_reply(request: ipc.NativeApplicationPresentationRequest) -> None:
            provider = next(
                record for record in authority.list_provider_authorities()
                if record.execution_domain_id == request.context.target_domain_id
            )
            authority.revoke(
                target_kind="provider_authority", target_id=provider.record_id,
                reason="fixture revocation during presentation reply",
            )

        status, payload, _ = _request(
            server, "GET", _contract("GET", routes["settings"]),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status != 200, payload
        assert len(executions) == 4
        assert executions[-1].role == "settings"


@pytest.mark.parametrize("view_guest", ["transport", "wasm"])
def test_authenticated_settings_view_preserves_original_broker_and_owner_fallback(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, view_guest: str,
) -> None:
    """Only the terminal part of each desktop owner's read moves to Launcher."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.invocation_scope_v4 import execution_session_id
    from core_runtime.ui_settings_view_native_v4 import (
        NativeUiSettingsViewRequest, NativeUiSettingsViewUnsupported,
    )
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry

    project = None
    if view_guest == "wasm":
        component = os.environ.get("TOBKIRI_TEST_UI_SETTINGS_VIEW_WASM")
        if not component:
            pytest.skip("set TOBKIRI_TEST_UI_SETTINGS_VIEW_WASM to the built guest")
        project = _ui_settings_view_wasm_fixture(Path(component))

    root = tmp_path / "user-data"
    registry = ModelRegistry("defaults", user_data_root=root)
    registry.save({
        "model_profile_id": "settings-model",
        "display_name": "Settings model",
        "model_id": "test-model",
        "credential_handle": "opaque:private-credential",
    }, expected_revision=0)
    path = root / "defaultspack" / "shared" / "frontend_settings.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    document = json.dumps({
        "general": {"language": "ja", "private_note": "private-settings"},
        "triggers": {"vector_threshold": 0.625},
        "apis": {"api_keys": ["private-credential"]},
        "_settings_revision": 7,
    })
    path.write_text(document, encoding="utf-8")

    definitions = {
        "shell": {"layout": {"regions": []}},
        "parts": [],
        "component_bindings": [],
        "sidebar_filters": [{"id": "all"}],
        "sidebar_primary_items": [{"id": "first"}],
        "sidebar_system_items": [{"id": "second"}],
        "chat_renderers": [],
        "extension_points": [],
    }

    def present(request: ipc.NativeApplicationPresentationRequest) -> dict:
        request.assert_current()
        assert request.input == {
            "profile_id": "defaults", "kind": "ui",
            "model_options": [{"value": "settings-model", "label": "Settings model"}],
        }
        return {
            "sections": [
                {"id": "general", "fields": [
                    {"id": "language", "default": "en"},
                    {"id": "show_activity_in_messages", "default": True},
                ]},
                {"id": "triggers", "fields": [
                    {"id": "vector_threshold", "default": 0.25},
                ]},
                {"id": "models", "fields": [
                    {"id": "preferred_model", "options": request.input["model_options"]},
                ]},
                {"id": "apis", "fields": [{"id": "api_keys", "type": "api_keys"}]},
            ],
            "definitions": definitions,
        }

    def expected(role: str, presentation: Mapping[str, Any]) -> dict:
        settings = {
            "sections": presentation["sections"],
            "values": {
                "general": {"language": "ja", "show_activity_in_messages": True},
                "triggers": {"vector_threshold": 0.625},
                "models": {}, "apis": {},
            },
            "document_revision": 7,
        }
        if role == "settings":
            return settings
        return {
            "app": {"id": "defaultspack", "name": "Tobkiri"},
            "shell": definitions["shell"], "parts": [], "component_bindings": [],
            "sidebar": {
                "filters": definitions["sidebar_filters"],
                "items": [{"id": "first"}, {"id": "second"}],
            },
            "settings": settings, "chat_rendering": {"renderers": []},
            "extension_points": [],
        }

    owners = set()
    supported = production_v4.accepted_host_provider_entry

    def observe_owner(*args, **kwargs):
        owner = supported(*args, **kwargs)
        if owner.__name__.endswith(".runtime.settings"):
            owners.add(owner)
        return owner

    views = []
    observed = []
    mode = "native"
    revoke_child = None

    def view(request: NativeUiSettingsViewRequest) -> Mapping[str, Any]:
        request.assert_current()
        views.append(request)
        assert request.context is observed[-3].context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == observed[-3].deadline_monotonic
        if mode == "fallback":
            raise NativeUiSettingsViewUnsupported("fixture legacy document")
        result = (
            project(request.role == "full-catalog", document, request.input)
            if project is not None else expected(request.role, request.input)
        )
        if revoke_child is not None:
            revoke_child()
        return result

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(production_v4, "accepted_host_provider_entry", observe_owner)
    monkeypatch.setattr(
        ipc, "capture_launcher_application_presentation", lambda: ("sha256:" + "a" * 64, present),
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_ui_settings_view_transports",
        lambda: {"settings": view, "full-catalog": view},
    )

    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_disabled=True,
    ) as (server, session, authority):
        assert owners
        snapshots = []
        projections = []
        for store in {owner.FrontendSettingsStore for owner in owners}:
            read_snapshot = store.read_snapshot

            def read(self, _original=read_snapshot):
                snapshots.append(self.path)
                return _original(self)

            monkeypatch.setattr(store, "read_snapshot", read)
        for owner in owners:
            policy = owner._values

            def disclose(sections, snapshot, _original=policy):
                projections.append(snapshot["_settings_revision"])
                return _original(sections, snapshot)

            monkeypatch.setattr(owner, "_values", disclose)

        original_dispatch = session.broker._dispatch

        def dispatch(backend, envelope, *args, **kwargs):
            observed.append(envelope)
            return original_dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", dispatch)
        settings = _contract("GET", "/api/ui/settings?full=true")
        catalog = _contract("GET", "/api/ui/full-catalog")
        status, _, _ = _request(
            server, "GET", settings, headers={"X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 401
        assert not views and not observed

        cookie, _, _ = _authenticate(server)

        def get(route):
            observed.clear()
            status, payload, _ = _request(
                server, "GET", route,
                headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            return status, payload

        def check_ancestry(operation):
            assert [entry.operation_id for entry in observed] == [
                "tobkiri_ui_settings_pack." + operation,
                "rumi_model_registry_pack.model-profile-resource",
                "defaultspack.presentation.read",
            ]
            outer, *children = observed
            for child in children:
                assert child.context.caller_principal == outer.target_principal
                assert child.context.caller_session_id.startswith(execution_session_id(outer))
                assert child.cancellation_requested is outer.cancellation_requested
                assert child.deadline_monotonic <= outer.deadline_monotonic
            assert len({entry.lease.token for entry in observed}) == 3
            assert len({entry.resource_reservation_id for entry in observed}) == 3
            return outer.target_principal

        principals = set()
        for role, route, operation in (
            ("settings", settings, "settings-read"),
            ("full-catalog", catalog, "catalog-read"),
        ):
            status, payload = get(route)
            assert status == 200, payload
            assert views[-1].role == role
            assert payload["data"] == expected(role, views[-1].input)
            assert "private-" not in json.dumps(payload)
            principals.add(check_ancestry(operation))
            with pytest.raises(PermissionError):
                views[-1].assert_current()
        assert len(principals) == 2
        assert snapshots == projections == []

        status, payload = get(_contract("GET", "/api/ui/catalog"))
        assert status == 200, payload
        assert payload["data"]["dynamic_host"]["profile_id"] == "defaults"
        assert [request.role for request in views] == ["settings", "full-catalog"]
        assert snapshots == projections == []

        mode = "fallback"
        status, payload = get(catalog)
        assert status == 200, payload
        assert payload["data"] == expected("full-catalog", views[-1].input)
        check_ancestry("catalog-read")
        assert snapshots == [path]
        assert projections == [7]

        def revoke_child_authority():
            presentation = observed[-1].context.target_domain_id
            provider = next(
                record for record in authority.list_provider_authorities()
                if record.execution_domain_id == presentation
            )
            authority.revoke(
                target_kind="provider_authority", target_id=provider.record_id,
                reason="fixture revocation before settings disclosure",
            )

        mode = "native"
        revoke_child = revoke_child_authority
        status, payload = get(settings)
        assert status != 200, payload
        assert payload["data"] is None or "sections" not in payload["data"]
        assert len(views) == 4
        assert snapshots == [path]
        assert projections == [7]
        assert path.read_text(encoding="utf-8") == document
        assert list(path.parent.glob("frontend_settings.json*")) == [path]


def test_saved_reviewer_settings_uses_its_own_signed_settings_view(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Move the saved reviewer's formal read while keeping its committed lease."""
    from types import SimpleNamespace

    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import LeaseState
    from core_runtime.bootstrap import production_v4
    from core_runtime.bootstrap.action_review_v4.reviewer_capture_factory import (
        CanonicalReviewerCaptureFactory, SETTINGS_TARGET,
    )
    from core_runtime.native_saved_tool_policy_v4 import NativeSavedToolPolicyV4
    from core_runtime.ui_settings_view_native_v4 import (
        NativeUiSettingsViewRequest, NativeUiSettingsViewUnsupported,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.tobkiri_ui_settings_pack.runtime.store import FrontendSettingsStore

    root = tmp_path / "user-data"
    path = root / "defaultspack" / "shared" / "frontend_settings.json"
    settings = FrontendSettingsStore(path)
    model = "reviewer-fixture"
    settings.compare_and_swap_document(
        {"tools": {"approval_reviewer_model": f"  {model}\u3000"}},
        expected_revision=0,
    )
    ModelRegistry("defaults", user_data_root=root).save({
        "model_profile_id": model, "model_id": "fixture-model",
    }, expected_revision=0)
    document = path.read_text(encoding="utf-8")
    component = os.environ.get("TOBKIRI_TEST_UI_SETTINGS_VIEW_WASM")
    project = _ui_settings_view_wasm_fixture(Path(component)) if component else None
    captured_policies = []
    snapshots = []
    view_calls = []
    presentation_calls = []
    review_results = []
    failures = []
    envelopes = []
    store_types = set()

    init_policy = NativeSavedToolPolicyV4.__init__
    owned_entry = production_v4.accepted_host_provider_entry

    def capture_policy(policy, **kwargs):
        init_policy(policy, **kwargs)
        captured_policies.append(policy)

    def capture_owner(*args, **kwargs):
        owner = owned_entry(*args, **kwargs)
        if owner.__name__.endswith(".runtime.settings"):
            store_types.add(owner.FrontendSettingsStore)
        return owner

    class ReviewerReadProbe(_SavedPackVmBackend):
        """Probe the original registered review before possible external I/O."""

        def invoke(self, request: RequestEnvelope) -> ProviderOutcome:
            policy, = captured_policies
            ctx = SimpleNamespace(saved_scope=SimpleNamespace(envelope=request))
            try:
                for _ in range(2):
                    review_results.append(policy.reviewer_capture(None, ctx))
            except Exception as error:
                failures.append(error)
                raise
            raise BackendUnavailableError("fixture stops after reviewer configuration")

    def present(request: ipc.NativeApplicationPresentationRequest) -> dict:
        request.assert_current()
        presentation_calls.append(request)
        assert request.role == "settings"
        return {
            "sections": [{"id": "tools", "fields": [
                {"id": "approval_reviewer_model", "default": ""},
            ]}],
            "definitions": {},
        }

    def view(request: NativeUiSettingsViewRequest) -> Mapping[str, Any]:
        request.assert_current()
        view_calls.append(request)
        assert request.role == "reviewer-settings"
        if len(view_calls) == 2:
            raise NativeUiSettingsViewUnsupported("fixture legacy read")
        if project is not None:
            return project(False, document, request.input)
        return {
            "sections": request.input["sections"],
            "values": {"tools": {"approval_reviewer_model": f"  {model}\u3000"}},
            "document_revision": 1,
        }

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(NativeSavedToolPolicyV4, "__init__", capture_policy)
    monkeypatch.setattr(CanonicalReviewerCaptureFactory, "capture",
                        CanonicalReviewerCaptureFactory._settings)
    monkeypatch.setattr(production_v4, "accepted_host_provider_entry", capture_owner)
    monkeypatch.setattr(
        ipc, "capture_launcher_application_presentation",
        lambda: ("sha256:" + "a" * 64, present),
    )
    monkeypatch.setattr(ipc, "capture_launcher_ui_settings_view_transports",
                        lambda: {"reviewer-settings": view})
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((ReviewerReadProbe(),)),
        authority_approval_window_open=lambda _: pytest.fail("unexpected approval"),
    ) as (server, session, authority):
        assert len(captured_policies) == 1
        assert store_types
        for store_type in store_types:
            def spy_snapshot(store, _read=store_type.read_snapshot):
                snapshots.append(store.path)
                return _read(store)

            monkeypatch.setattr(store_type, "read_snapshot", spy_snapshot)

        chain = {
            SETTINGS_TARGET[1], "saved_complete", "defaultspack.presentation.read",
            "rumi_model_registry_pack.model-profile-resource",
        }
        dispatch = session.broker._dispatch

        def observe(backend, envelope, *args, **kwargs):
            if envelope.operation_id in chain:
                envelopes.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe)
        store = ConversationStore("defaults", user_data_root=root)
        store.create(
            {"id": "review-fixture", "model_reference": model}, expected_revision=0,
        )
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
        snapshots.clear()
        _, response, _ = _request(
            server, "POST", _contract("POST", "/api/chat/turn"),
            body={"request": {
                "turn_id": "review-fixture", "conversation_id": "review-fixture",
                "conversation_revision": 1, "content": "fixture",
            }},
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        if failures:
            raise failures[0]
        assert review_results == [(model, 1)] * 2, response
        (saved, *children) = envelopes
        assert saved.operation_id == "saved_complete"
        assert len(children) == 6 and len(view_calls) == len(presentation_calls) == 2
        for index, view_call in enumerate(view_calls):
            review, models, presentation = children[index * 3:index * 3 + 3]
            assert review.operation_id == SETTINGS_TARGET[1]
            assert models.payload == {"profile_id": "defaults", "operation": "list"}
            assert presentation.context is presentation_calls[index].context
            assert view_call.context is review.context
            assert view_call.deadline_monotonic == review.deadline_monotonic
            assert review.deadline_monotonic <= saved.deadline_monotonic
            assert models.context.caller_principal == review.target_principal
            assert presentation.context.caller_principal == review.target_principal
            ancestry = (saved, review, models, presentation)
            assert len({item.lease.token for item in ancestry}) == len(ancestry)
            lease, state = authority.inspect_lease_token(
                review.lease.token.decode("ascii"),
            )
            assert state is LeaseState.COMMITTED
            assert lease.caller.function_id == (
                "rumi_host_authority_bridge_pack.host-authority.approval-policy"
            )
            with pytest.raises(PermissionError):
                view_call.assert_current()
        assert snapshots == [path]
        assert path.read_text(encoding="utf-8") == document

        status, response, _ = _request(
            server, "GET", _contract("GET", "/api/ui/settings?full=true"),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, response
        assert response["data"]["document_revision"] == 1
        assert len(view_calls) == 2 and snapshots == [path, path]


def test_approval_reviewer_uses_signed_wasm_and_retains_committed_evidence(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Replay both reviewer parents and authenticate the original Generate outcome."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied, LeaseState
    from core_runtime.bootstrap.action_review_v4.canonical_reviewer_port import (
        GENERATE_TARGET,
    )
    from core_runtime.invocation_scope_v4 import execution_session_id
    from core_runtime.native_saved_tool_policy_v4 import NativeSavedToolPolicyV4
    from core_runtime.ui_settings_view_native_v4 import (
        NativeUiSettingsViewRequest,
    )
    from ecosystem.rumi_ai_gateway_pack.runtime import gateway
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_catalog_pack.runtime import catalog as catalog_module
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore
    from ecosystem.tobkiri_ui_settings_pack.runtime.store import FrontendSettingsStore
    from tobkiri_host.broker import _digest, _thaw_payload
    from tobkiri_host.credential_store import host_credential_store_factory

    component = Path(os.environ.get(
        "TOBKIRI_TEST_UI_SETTINGS_VIEW_WASM",
        RUNTIME_ROOT.parent / "target/wasm32-unknown-unknown/release/"
        "tobkiri_pack_ui_settings_view_rust.wasm",
    ))
    if not component.is_file():
        pytest.skip("the packaged UI Settings view Wasm component is unavailable")
    project = _ui_settings_view_wasm_fixture(component)
    quote_component = Path(os.environ.get(
        "TOBKIRI_TEST_AI_ROUTING_WASM",
        RUNTIME_ROOT.parent / "target/wasm32-wasip2/release/"
        "tobkiri_pack_ai_routing_rust.wasm",
    ))
    if not quote_component.is_file():
        pytest.skip("the packaged AI Routing Wasm component is unavailable")
    project_gateway_result = _gateway_result_wasm_fixture(quote_component)

    root = tmp_path / "user-data"
    workspace_root = tmp_path / "workspace"
    workspace_root.mkdir()
    workspace_id = "reviewer-capabilities-workspace"
    mounts = WorkspaceMountStore("defaults", user_data_root=root)
    mounted = mounts.mount(workspace_id, str(workspace_root), expected_revision=0)
    mounts.select(workspace_id, expected_revision=int(mounted["revision"]))

    reviewer_model = "reviewer-capabilities-model"
    conversation_id = "reviewer-capabilities-conversation"
    ConversationStore("defaults", user_data_root=root).create(
        {
            "id": conversation_id,
            "model_reference": reviewer_model,
            "metadata": {"workspace_id": workspace_id},
        },
        expected_revision=0,
    )

    frontend_settings = FrontendSettingsStore(
        root / "defaultspack" / "shared" / "frontend_settings.json",
    )
    frontend_settings.compare_and_swap_document(
        {"tools": {"approval_reviewer_model": f"  {reviewer_model}\u3000"}},
        expected_revision=0,
    )
    provider_id = "provider.reviewer-fixture"
    credential_store = host_credential_store_factory(user_data_root=root).store
    credential = credential_store.create(
        secret_material={"api_key": "offline-fixture-token"},
        consumer_pack_id="rumi_provider_adapters_pack",
        provider_instance_id=provider_id,
        scopes=["ai.generate"],
        profile_id="defaults",
    )
    ProviderRegistry("defaults", user_data_root=root).save(
        {
            "provider_instance_id": provider_id,
            "adapter_id": "openai-compatible",
            "endpoint": "https://openrouter.ai/api/v1",
            "enabled": True,
            "credential_handle": credential["handle"],
            "metadata": {"catalog_provider_id": "openrouter"},
        },
        expected_revision=0,
    )
    ModelRegistry("defaults", user_data_root=root).save(
        {
            "model_profile_id": reviewer_model,
            "display_name": "Reviewer fixture route",
            "model_id": "deepseek/deepseek-r1-0528",
            "metadata": {"provider_connection_id": provider_id},
        },
        expected_revision=0,
    )

    # The actual route quote needs only the captured local catalog and registry.
    # Seed that catalog before dispatch and make accidental public inventory I/O fail.
    monkeypatch.setenv("RUMI_USER_DATA", str(root))
    other_catalog_model = catalog_module._normalize_openrouter_model({
        "id": "fixture/other-model",
        "name": "Other fixture model",
        "context_length": 8192,
        "architecture": {
            "input_modalities": ["text"],
            "output_modalities": ["text"],
        },
    })
    assert other_catalog_model is not None
    now = int(time.time())
    inventory_snapshot = {
        "version": 1,
        "saved_at": now,
        "expires_at": now + 3600,
        "models": [other_catalog_model],
    }
    catalog_module._save_openrouter_inventory_cache(inventory_snapshot)
    monkeypatch.setattr(
        catalog_module, "_OPENROUTER_MEMORY_INVENTORY", inventory_snapshot,
    )
    monkeypatch.setattr(
        catalog_module.urllib.request,
        "urlopen",
        lambda *_args, **_kwargs: pytest.fail("reviewer quote attempted network I/O"),
    )
    document = frontend_settings.path.read_text(encoding="utf-8")
    observed: list[RequestEnvelope] = []
    trace: list[str] = []
    view_calls: list[NativeUiSettingsViewRequest] = []
    presentation_calls: list[ipc.NativeApplicationPresentationRequest] = []
    quote_calls: list[ipc.NativeAiRoutingRequest] = []
    quote_results: list[Mapping[str, Any]] = []
    quote_declines = False
    generate_declines = False
    generate_calls: list[ipc.NativeAiRoutingRequest] = []
    provider_calls: list[dict[str, Any]] = []
    committed_payloads: list[dict[str, Any]] = []
    committed_digests: list[str] = []
    saved_policies = []
    saved_reviews = []
    saved_failures = []
    quote_operation = "rumi_ai_gateway_pack.ai-gateway.route-quote"
    capabilities_operation = "host.action_approval_policy.capabilities"
    review_turn_id = "reviewer-quote-saved"
    generate_operation = GENERATE_TARGET[1]

    init_policy = NativeSavedToolPolicyV4.__init__

    def capture_policy(policy, **kwargs):
        init_policy(policy, **kwargs)
        saved_policies.append(policy)

    def replay_generation(policy: Any, reviewer: Any, context: Any) -> None:
        nonlocal generate_declines
        _adapter, authenticate = policy.reviewer_adapter(reviewer, context)
        request = {
            "request_id": "reviewer-payload-parity",
            "deadline": time.time() + 45,
            "model_reference": reviewer_model,
            "messages": [{"role": "user", "content": "Review the fixture operation."}],
            "tools": [],
        }
        generated_leases = []
        for generate_declines in (False, True):
            start = len(observed)
            result = reviewer.reviewer_port(request)
            provenance = reviewer.reviewer_port.consume_transport_evidence(
                request["request_id"],
            )
            authenticate(provenance)
            with pytest.raises(AuthorityDenied, match="already consumed"):
                reviewer.reviewer_port.consume_transport_evidence(request["request_id"])

            run = observed[start:]
            envelope, = (
                item for item in run if item.operation_id == generate_operation
            )
            lease, state = authority.inspect_lease_token(envelope.lease.token.decode())
            assert state is LeaseState.COMMITTED
            assert provenance["transport_proof"]["lease_id"] == lease.lease_id
            assert provenance["transport_request_digest"] == envelope.request_digest
            assert envelope.payload["allow_failover"] is False
            assert not envelope.payload["tools"]
            assert (
                envelope.payload["requirements"]["request_surface"] == "approval-review"
            )
            dependencies = {
                gateway.GENERATE_PROVIDER_CONTRACT,
                gateway.TOOL_BRIDGE_CONTRACT,
                gateway.USAGE_CONTRACT,
            }
            assert [
                item.contract_id for item in run if item.contract_id in dependencies
            ] == [
                gateway.GENERATE_PROVIDER_CONTRACT,
                gateway.TOOL_BRIDGE_CONTRACT,
                gateway.USAGE_CONTRACT,
            ]
            settlement, = (
                event for event in authority.audit_events()
                if event["event_id"] == "finish-" + lease.lease_id
            )
            assert settlement["event_state"] == LeaseState.COMMITTED.value
            assert settlement["payload"]["outcome_digest"] == _digest(result)
            committed_payloads.append(result)
            committed_digests.append(settlement["payload"]["outcome_digest"])
            generated_leases.append(lease)
        generate_declines = False
        first, second = generated_leases
        assert first.lease_id != second.lease_id
        assert first.grant_id == second.grant_id
        assert first.provider_authority_id == second.provider_authority_id

    class ReviewerTransportProbe(_SavedPackVmBackend):
        def invoke(self, request: RequestEnvelope) -> ProviderOutcome:
            assert request.operation_id == "saved_complete"
            policy, = saved_policies
            context = SimpleNamespace(
                saved_scope=SimpleNamespace(envelope=request), turn_id=review_turn_id,
            )
            try:
                reviewer = policy.reviewer_capture(None, context)
                saved_reviews.append(reviewer)
                replay_generation(policy, reviewer, context)
            except Exception as error:
                saved_failures.append(error)
                raise
            raise BackendUnavailableError("fixture stops after reviewer transport")

    def present(request: ipc.NativeApplicationPresentationRequest) -> Mapping[str, Any]:
        request.assert_current()
        trace.append("presentation")
        presentation_calls.append(request)
        return {
            "sections": [{"id": "tools", "fields": [
                {"id": "approval_reviewer_model", "default": ""},
            ]}],
            "definitions": {},
        }

    def view(request: NativeUiSettingsViewRequest) -> Mapping[str, Any]:
        request.assert_current()
        trace.append(f"view:{request.role}")
        view_calls.append(request)
        owner = next(
            envelope for envelope in reversed(observed)
            if envelope.operation_id == "tobkiri_ui_settings_pack.settings-read"
        )
        assert request.context is owner.context
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        if request.role == "reviewer-settings":
            assert request.input["sections"][0]["id"] == "tools"
        return project(False, document, request.input)

    def quote_view(request: ipc.NativeAiRoutingRequest) -> Mapping[str, Any]:
        request.assert_current()
        parent = next(
            item for item in observed
            if item.operation_id in {capabilities_operation, "saved_complete"}
        )
        owner = next(
            item for item in observed if item.operation_id == quote_operation
        )
        assert request.context is owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= parent.deadline_monotonic
        assert owner.cancellation_requested is parent.cancellation_requested
        assert owner.lease.token != parent.lease.token
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id != parent.resource_reservation_id
        assert request.role == "quote-generate"
        assert request.reviewer_quote_result and not request.gateway_result
        assert request.input["value"]["model_id"] == "deepseek/deepseek-r1-0528"
        assert any(
            item.contract_id == gateway.ROUTING_CONTRACT for item in observed
        )
        quote_calls.append(request)
        trace.append("view:reviewer-quote")
        if quote_declines:
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        result = project_gateway_result(request)
        quote_results.append(result)
        return result

    def generate_view(request: ipc.NativeAiRoutingRequest) -> Mapping[str, Any]:
        request.assert_current()
        generate_calls.append(request)
        parent = next(
            item for item in observed if item.operation_id == "saved_complete"
        )
        owner = next(
            item for item in reversed(observed)
            if item.operation_id == generate_operation
        )
        assert request.context is owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= parent.deadline_monotonic
        assert owner.cancellation_requested is parent.cancellation_requested
        assert owner.lease.token != parent.lease.token
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id != parent.resource_reservation_id
        assert request.role == request.input["role"] == "generate"
        assert request.reviewer_generate_result and not request.gateway_result
        assert len(provider_calls) == len(generate_calls)
        if generate_declines:
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        return project_gateway_result(request)

    def open_provider(request, *, timeout, **lifetime):
        assert any(item.operation_id == "saved_complete" for item in observed)
        assert timeout > 0
        assert request.full_url == "https://openrouter.ai/api/v1/chat/completions"
        body = json.loads(request.data)
        assert body["model"] == "deepseek/deepseek-r1-0528"
        assert not body.get("tools")
        provider_calls.append(body)
        return io.BytesIO(json.dumps({
            "choices": [{
                "message": {
                    "content": '{"decision":"approve","reason":"限定された操作です"}',
                },
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        }, ensure_ascii=False).encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    monkeypatch.setattr(NativeSavedToolPolicyV4, "__init__", capture_policy)
    monkeypatch.setattr(
        ipc,
        "capture_launcher_application_presentation",
        lambda: ("sha256:" + "a" * 64, present),
    )
    monkeypatch.setattr(
        ipc,
        "capture_launcher_ui_settings_view_transports",
        lambda: {"reviewer-settings": view, "settings": view},
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_ai_gateway_reviewer_quote_result_projector",
        lambda: quote_view,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_ai_gateway_reviewer_generate_result_projector",
        lambda: generate_view,
    )

    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((ReviewerTransportProbe(),)),
        credential_store_factory=host_credential_store_factory,
        authority_approval_window_open=lambda _profile: pytest.fail(
            "capability discovery must not open an approval window"
        ),
    ) as (server, session, authority):
        observed.clear()
        trace.clear()
        dispatch = session.broker._dispatch

        def observe(backend, envelope: RequestEnvelope, *args, **kwargs):
            observed.append(envelope)
            trace.append(f"broker:{envelope.operation_id}")
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe)
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

        def post_capabilities(
            payload: Mapping[str, Any],
        ) -> tuple[int, dict[str, object], list[tuple[str, str]]]:
            return _request(
                server,
                "POST",
                _contract("POST", "/api/host/action-approval-policy/capabilities"),
                body=payload,
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )

        settings_operation = "tobkiri_ui_settings_pack.settings-read"
        model_operation = "rumi_model_registry_pack.model-profile-resource"
        presentation_operation = "defaultspack.presentation.read"

        status, payload, _ = post_capabilities({
            "conversation_id": conversation_id,
            "workspace_id": workspace_id,
        })
        assert status == 200, payload
        assert payload["data"]["available_modes"] == ["ask", "agent", "full"]
        assert payload["data"]["active_mode"] == "ask"
        assert payload["data"]["reason"] == "available"
        assert "approval" not in json.dumps(payload["data"]).lower()
        assert not generate_calls and not provider_calls

        capability = next(
            item for item in observed
            if item.operation_id == capabilities_operation
        )
        settings = next(
            item for item in observed if item.operation_id == settings_operation
        )
        model_read = next(
            item for item in observed if item.operation_id == model_operation
        )
        presentation_read = next(
            item for item in observed if item.operation_id == presentation_operation
        )
        quote = next(item for item in observed if item.operation_id == quote_operation)
        for child in (model_read, presentation_read):
            assert child.context.caller_principal == settings.target_principal
            assert child.context.caller_session_id.startswith(
                execution_session_id(settings)
            )
            assert child.cancellation_requested is settings.cancellation_requested
            assert child.deadline_monotonic <= settings.deadline_monotonic
        positions = [
            trace.index(f"broker:{settings_operation}"),
            trace.index(f"broker:{model_operation}"),
            trace.index(f"broker:{presentation_operation}"),
            trace.index("view:reviewer-settings"),
            trace.index(f"broker:{quote_operation}"),
            trace.index("view:reviewer-quote"),
        ]
        assert positions == sorted(positions)
        assert _thaw_payload(quote.payload) == {
            "model_profile_id": reviewer_model,
            "messages": [{
                "role": "user",
                "content": "Tobkiri independent action review route quote.",
            }],
            "requirements": {
                "request_surface": "approval-review", "tool_calling": False,
            },
            "delivery_mode": "buffered",
        }
        assert len({
            item.lease.token for item in (capability, settings, quote)
        }) == 3
        assert settings.resource_reservation_id is not None
        assert settings.resource_reservation_id != capability.resource_reservation_id
        lease, state = authority.inspect_lease_token(
            settings.lease.token.decode("ascii"),
        )
        assert state is LeaseState.COMMITTED
        assert lease.caller.function_id == (
            "rumi_host_authority_bridge_pack.host-authority.approval-policy"
        )
        quote_lease, quote_state = authority.inspect_lease_token(
            quote.lease.token.decode("ascii"),
        )
        assert quote_state is LeaseState.COMMITTED
        quote_provider = authority.get_provider_authority(
            quote_lease.provider_authority_id,
        )
        assert quote_provider is not None
        assert quote_provider.provider == quote_lease.target

        with pytest.raises(PermissionError):
            view_calls[0].assert_current()
        assert len(quote_calls) == 1 and len(quote_results) == 1
        with pytest.raises(PermissionError):
            quote_calls[0].assert_current()

        observed.clear()
        trace.clear()
        _, saved_response, _ = _request(
            server, "POST", _contract("POST", "/api/chat/turn"),
            body={"request": {
                "turn_id": review_turn_id, "conversation_id": conversation_id,
                "conversation_revision": 1, "content": "fixture",
            }},
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        if saved_failures:
            raise saved_failures[0]
        assert len(saved_reviews) == 1, saved_response
        assert len(generate_calls) == len(provider_calls) == 2
        assert len(committed_payloads) == 2
        assert provider_calls[0] == provider_calls[1]
        assert committed_payloads[0] == committed_payloads[1]
        assert committed_digests[0] == committed_digests[1]
        for borrowed in generate_calls:
            with pytest.raises(PermissionError):
                borrowed.assert_current()
        assert len(quote_calls) == 2 and quote_results[0] == quote_results[1]
        assert saved_reviews[0].native_facts["route_binding"] == (
            quote_results[1]["route_binding"]
        )
        saved_quote = next(
            item for item in observed if item.operation_id == quote_operation
        )
        saved_lease, saved_state = authority.inspect_lease_token(
            saved_quote.lease.token.decode("ascii"),
        )
        assert saved_state is LeaseState.COMMITTED
        assert saved_lease.provider_authority_id == quote_lease.provider_authority_id
        with pytest.raises(PermissionError):
            quote_calls[1].assert_current()

        observed.clear()
        trace.clear()
        quote_declines = True
        status, declined, _ = post_capabilities({
            "conversation_id": conversation_id, "workspace_id": workspace_id,
        })
        assert status == 200, declined
        assert declined["data"].keys() == payload["data"].keys()
        for field in declined["data"].keys() - {"expires_at", "capture_digest"}:
            assert declined["data"][field] == payload["data"][field]
        assert len(quote_calls) == 3 and len(quote_results) == 2
        assert sum(
            item.contract_id == gateway.ROUTING_CONTRACT for item in observed
        ) == 1
        quote_declines = False

        # Removing the exact reviewer quote Provider row must leave the broader
        # route active while making reviewer availability fail closed. The real
        # Settings Wasm view still runs, but the revoked quote is never dispatched.
        authority.revoke(
            target_kind="provider_authority",
            target_id=quote_provider.record_id,
            reason="fixture retires the exact reviewer quote Provider row",
        )
        assert any(
            item.provider == quote_lease.target
            and item.record_id != quote_provider.record_id
            and not authority.is_revoked("provider_authority", item.record_id)
            for item in authority.list_provider_authorities()
        )
        observed.clear()
        trace.clear()
        previous_views = len(view_calls)
        status, quote_denied, _ = post_capabilities({
            "conversation_id": conversation_id,
            "workspace_id": workspace_id,
        })
        assert status == 200, quote_denied
        assert quote_denied["data"]["available_modes"] == ["ask", "full"]
        assert quote_denied["data"]["reason"] == "reviewer_unavailable"
        assert reviewer_model not in json.dumps(quote_denied["data"])
        assert len(view_calls) == previous_views + 1
        assert view_calls[-1].role == "reviewer-settings"
        assert not any(item.operation_id == quote_operation for item in observed)
        assert len(quote_calls) == 3

        # A denied conversation and an unavailable workspace are decided before
        # reviewer capture, so neither path may open the Settings transport.
        observed.clear()
        trace.clear()
        previous_views = len(view_calls)
        status, denied, _ = post_capabilities({
            "conversation_id": "unavailable-conversation",
            "workspace_id": workspace_id,
        })
        assert status != 200, denied
        assert not any(item.operation_id == settings_operation for item in observed)
        assert len(view_calls) == previous_views

        observed.clear()
        trace.clear()
        previous_views = len(view_calls)
        status, unavailable, _ = post_capabilities({
            "conversation_id": None,
            "workspace_id": "unavailable-workspace",
        })
        assert status == 200, unavailable
        assert unavailable["data"]["available_modes"] == ["ask"]
        assert unavailable["data"]["reason"] == "workspace-unavailable"
        assert not any(item.operation_id == settings_operation for item in observed)
        assert len(view_calls) == previous_views

        # The ordinary desktop Settings route uses its own role only.
        observed.clear()
        trace.clear()
        status, settings_response, _ = _request(
            server,
            "GET",
            _contract("GET", "/api/ui/settings?full=true"),
            headers={
                "Cookie": cookie,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200, settings_response
        assert settings_response["data"]["document_revision"] == 1
        reviews = ["reviewer-settings"] * 4
        assert [request.role for request in view_calls] == reviews + ["settings"]
        assert len(presentation_calls) == len(view_calls)

        # Retire the captured security epoch. A stale capability capture must
        # fail before any reviewer Settings transport runs.
        observed.clear()
        trace.clear()
        previous_views = len(view_calls)
        authority.advance_security_epoch("test stale approval capability capture")
        status, stale, _ = post_capabilities({
            "conversation_id": conversation_id,
            "workspace_id": workspace_id,
        })
        assert status != 200, stale
        assert len(view_calls) == previous_views
        assert not any(item.operation_id == settings_operation for item in observed)
        assert len(quote_calls) == 3
        assert len(generate_calls) == len(provider_calls) == 2


def _ui_settings_view_wasm_fixture(
    path: Path,
) -> Callable[[bool, str, Mapping[str, Any]], dict[str, Any]]:
    """Run the staged projection behind the simulated Launcher transport."""
    from wasmtime import Config, Engine, Store
    from wasmtime.component import Component, Linker

    config = Config()
    config.target = "pulley64"
    config.consume_fuel = True
    engine = Engine(config)
    guest = Component(engine, path.read_bytes())
    assert set(guest.type.imports(engine)) == {"tobkiri:core/types@1.2.0"}
    source = guest.get_export_index("local:ui-settings-view/source@1.0.0")
    assert source is not None
    project = guest.get_export_index("project", source)
    assert project is not None

    def run(catalog: bool, document: str, presentation: Mapping[str, Any]) -> dict:
        store = Store(engine)
        store.set_limits(memory_size=32 * 1024 * 1024, memories=1, table_elements=10_000)
        store.set_fuel(500_000_000)
        instance = Linker(engine).instantiate(store, guest)
        function = instance.get_func(store, project)
        assert function is not None
        output = function(store, catalog, document, json.dumps(presentation, allow_nan=False))
        function.post_return(store)
        assert isinstance(output, str), output
        result = json.loads(output)
        assert isinstance(result, dict)
        return result

    return run


@pytest.mark.parametrize("native_complete", (True, False), ids=("wasm", "packvm"))
def test_conversation_complete_health_uses_signed_http_broker(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, native_complete: bool,
) -> None:
    """Use the same live health grant beneath either verified Complete owner."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied
    from ecosystem.defaultspack.runtime import conversation as legacy
    from ecosystem.rumi_ai_gateway_pack.runtime.gateway import (
        HEALTH_CONTRACT, HEALTH_GENERATE_OPERATION, HEALTH_STREAM_OPERATION,
    )
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.broker import _thaw_payload
    from tobkiri_host.native_conversation_complete import (
        CONVERSATION_COMPLETE,
        CONVERSATION_GENERATE,
    )

    manifest = "sha256:" + "b" * 64
    gateway_value = {
        "output": "verified completion",
        "tool_intents": [{
            "intent_id": "fixture-intent",
            "operation": "fixture.tool",
            "arguments": {"count": 2},
        }],
        "usage": {"input_tokens": 2, "output_tokens": 3},
    }
    legacy_payload = {"messages": [{"role": "user", "content": "hello"}]}
    health_value = {"providers": [{
        "provider_instance_id": "fixture", "status": "available",
        "observed_at": 1_901_234_567.125, "verified": True,
    }]}
    executions = []
    gateway_envelopes = []
    health_reads = []
    health_envelopes = []
    mode = "success"

    class ConversationPackVmBackend(_ShellPolicyPackVmBackend):
        """Run the original PackVM ABI across the production Host bridge."""

        _PACK_ID = "defaultspack"
        _FUNCTION_ID = "defaultspack.conversation"
        _CONTRACT_ID, _OPERATION_ID = CONVERSATION_COMPLETE

        def bind_capability_bridge(self, callback):
            self._bridge = callback

        def invoke(self, request):
            assert request.target_domain.value == self._target_domain_id
            assert (request.contract_id, request.operation_id) == CONVERSATION_COMPLETE
            frame = legacy.tobkiri_packvm_invoke(request.operation_id, _thaw_payload(request.payload))
            result = self._bridge(request, frame)
            return ProviderOutcome(legacy.tobkiri_packvm_invoke(request.operation_id, {
                "continuation": frame["continuation"], "bridge_result": result,
            }))

    def complete(request: ipc.NativeConversationCompleteRequest) -> dict:
        request.assert_current()
        executions.append(request)
        if request.phase == "prepare":
            assert request.input == legacy_payload
            frame = legacy.tobkiri_packvm_invoke("complete", request.input)
            if mode == "tampered":
                frame["request"]["requirements"]["request_surface"] = "unowned"
            return frame["request"]
        if mode == "finish-failure":
            raise RuntimeError("fixture terminal transport failure")
        assert request.input == {"status": "ok", "value": gateway_value}
        return legacy._project_completion(request.input["value"])

    def read_health(request: ipc.NativeProviderSnapshotRequest) -> dict:
        request.assert_current()
        assert request.role == "conversation-complete-health"
        assert request.workflow_entry is None
        assert request.context is health_envelopes[-1].context
        assert request.runtime_instance == server._native_provider_prepare_instance
        health_reads.append(request)
        if mode == "compatibility":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        return health_value

    read_health.supports_conversation_complete_health = True
    read_health.supports_reviewer_health = True
    read_health.supports_raw_snapshot = False
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_conversation_complete",
        lambda: (manifest, complete) if native_complete else None,
    )
    monkeypatch.setattr(ipc, "capture_launcher_provider_snapshot_reader", lambda: read_health)

    def unused_presentation(_request: ipc.NativeApplicationPresentationRequest) -> dict:
        pytest.fail("startup readiness must not dispatch Application presentation")

    monkeypatch.setattr(
        ipc, "capture_launcher_application_presentation",
        lambda: ("sha256:" + "a" * 64, unused_presentation),
    )
    packvm = None if native_complete else ConversationPackVmBackend()
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((packvm,)) if packvm else None,
        packvm_disabled=native_complete,
    ) as (server, session, authority):
        server.assert_runtime_startup_ready()
        assert not executions
        with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
            session.context_for(*CONVERSATION_GENERATE, "session.approval-review.lookalike")
        assert not health_reads
        session.assert_operation_ready(*CONVERSATION_COMPLETE)
        before = session.context_for(*CONVERSATION_COMPLETE, "native-conversation-probe")
        native = session.broker._catalog.resolve_pinned(*CONVERSATION_COMPLETE)
        selected = session.broker._native_wasm_binding_for(before, native)
        if native_complete:
            assert selected.backend.status.backend_id == "tobkiri.native-conversation-complete-v1"
            assert selected.executable_digest == manifest
        else:
            assert selected is None

        # The Gateway fixture uses its signed contract client for Health and
        # supplies a deterministic generation result for Complete.
        child_binding = session.broker._catalog.resolve_pinned(*CONVERSATION_GENERATE)
        gateway_backend = session.broker._backends.select(child_binding)
        gateway_key = (*CONVERSATION_GENERATE, child_binding.principal_ref.value)
        contribution = gateway_backend._contributions[gateway_key]

        def generate(operation, payload, invocation):
            invocation.assert_current()
            assert operation == CONVERSATION_GENERATE[1]
            assert payload["messages"] == legacy_payload["messages"]
            assert payload["requirements"] == {"request_surface": "defaultspack.conversation"}
            gateway_envelopes.append(invocation.envelope)
            client = invocation.contract_client(
                allowed_contract_ids=frozenset({HEALTH_CONTRACT}),
                consumer_pack_id="rumi_ai_gateway_pack",
            )
            with pytest.raises(AuthorityDenied):
                client.invoke(HEALTH_CONTRACT, HEALTH_STREAM_OPERATION, {})
            health = client.invoke(HEALTH_CONTRACT, HEALTH_GENERATE_OPERATION, {})
            expected_health = health_value if mode != "compatibility" else ProviderRegistry(
                invocation.envelope.context.profile_id, user_data_root=tmp_path / "user-data",
            ).health()
            assert health == expected_health
            return gateway_value

        monkeypatch.setitem(
            gateway_backend._contributions, gateway_key, replace(contribution, invoke=generate),
        )
        envelopes = []
        original_dispatch = session.broker._dispatch

        def dispatch(backend, envelope: RequestEnvelope, *args, **kwargs):
            if (envelope.contract_id, envelope.operation_id) == CONVERSATION_COMPLETE:
                assert backend is (selected.backend if native_complete else packvm)
                envelopes.append(envelope)
            if envelope.contract_id == HEALTH_CONTRACT:
                assert envelope.operation_id == HEALTH_GENERATE_OPERATION and envelope.payload == {}
                health_envelopes.append(envelope)
            return original_dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", dispatch)
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
        status, catalog, _ = _request(
            server, "GET", _contract("GET", "/api/ui/catalog"),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, catalog
        dynamic = catalog["data"]["dynamic_host"]

        status, topology, _ = _request(
            server, "GET", _contract("GET", "/api/runtime-surface/topology/operations"),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, topology
        (completion,) = [
            row for row in topology["data"]["data"]["operations"]
            if (row["contract_id"], row["operation_id"]) == CONVERSATION_COMPLETE
            and row["caller_function_id"] == "shell.tauri.default"
        ]
        assert completion["invokable"] is native_complete, completion
        assert completion["invocation_reason"] == (
            None if native_complete else "packvm_attestation_not_current"
        )
        assert completion["invocation_catalog_hash"] == dynamic["catalog_hash"]
        assert not executions

        def send() -> tuple[int, dict]:
            status, result, _ = _request(
                server, "POST", _contract("POST", "/api/ui/capability/invoke"),
                body={
                    "request_id": str(uuid.uuid4()),
                    "expires_at": time.time() + 30,
                    **{key: dynamic[key] for key in (
                        "profile_id", "profile_revision", "activation_id", "plan_hash",
                        "catalog_hash",
                    )},
                    "contribution_id": "defaults.conversation.complete",
                    "owner_pack_id": "defaultspack",
                    "contract_id": CONVERSATION_COMPLETE[0],
                    "payload": legacy_payload,
                },
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            return status, result

        status, result = send()
        assert status == 200, result
        assert result["data"] == legacy._project_completion(gateway_value)
        assert [request.phase for request in executions] == (
            ["prepare", "finish"] if native_complete else []
        )
        (outer,) = envelopes
        (child,) = gateway_envelopes
        assert child.context.caller_principal == outer.target_principal
        assert child.lease.token != outer.lease.token
        assert child.deadline_monotonic <= outer.deadline_monotonic
        (health,) = health_envelopes
        (health_read,) = health_reads
        assert health.context.caller_principal == child.target_principal
        assert health_read.deadline_monotonic == health.deadline_monotonic
        assert health.deadline_monotonic <= child.deadline_monotonic
        assert len({envelope.lease.token for envelope in (outer, child, health)}) == 3
        assert health.resource_reservation_id is not None
        assert health.resource_reservation_id not in (
            outer.resource_reservation_id, child.resource_reservation_id,
        )
        with pytest.raises((AuthorityDenied, PermissionError)):
            health_read.assert_current()
        if not native_complete:
            assert authority.get_domain(outer.target_domain.value).boundary.value == "dedicated_process"
            mode = "compatibility"
            status, result = send()
            assert status == 200, result
            assert result["data"] == legacy._project_completion(gateway_value)
            assert len(health_reads) == len(health_envelopes) == 2
            return
        assert child.cancellation_requested is outer.cancellation_requested
        for request in executions:
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.context is outer.context
            assert request.deadline_monotonic == outer.deadline_monotonic
            with pytest.raises(PermissionError):
                request.assert_current()
        assert not selected.backend._reservations
        assert not selected.backend._requests
        assert authority.get_domain(outer.target_domain.value).boundary.value == "wasm_component"

        mode = "tampered"
        status, result = send()
        assert status != 200, result
        assert len(gateway_envelopes) == 1
        assert len(health_reads) == 1
        assert [request.phase for request in executions] == ["prepare", "finish", "prepare"]
        assert not selected.backend._reservations

        mode = "finish-failure"
        status, result = send()
        assert status != 200, result
        assert len(gateway_envelopes) == 2
        assert len(health_reads) == 2
        assert [request.phase for request in executions[-2:]] == ["prepare", "finish"]
        assert not selected.backend._reservations

        provider = next(
            grant for grant in authority.list_grants()
            if grant.caller.principal_id == outer.context.caller_principal.value
            and grant.target.principal_id == outer.target_principal.value
        )
        original_provider_id = "provider." + provider.grant_id.removeprefix("grant.")
        authority.revoke(
            target_kind="provider_authority", target_id=original_provider_id,
            reason="fixture revocation of original Conversation Provider",
        )
        with pytest.raises(AuthorityDenied, match="original Conversation Provider"):
            session.assert_operation_ready(*CONVERSATION_COMPLETE)
        status, result = send()
        assert status != 200, result
        assert len(executions) == 5
        assert len(gateway_envelopes) == 2
        assert len(health_reads) == 2


def test_presentation_allocation_capacity_refusal_has_http503_through_real_broker(
    settings_vertical_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """All presentation consumers keep the real typed allocation refusal."""

    from ecosystem.defaultspack.backend.sandbox.isolation.macos_vz_provisioner import (
        PackVMHostCapacityError,
    )
    from tobkiri_host.errors import SavedTurnRejectedError

    server, _session, _authority = settings_vertical_server
    original_materialize = _PresentationPackVmBackend.materialize
    refusals: list[tuple[str, str]] = []

    def refuse_allocation(backend, binding, reservation_id):
        # Keep the captured artifact/domain verification and real Broker;
        # replace only the platform allocator's deterministic refusal.
        original_materialize(backend, binding, reservation_id)
        refusals.append((binding.operation.contract_id, binding.operation.operation_id))
        capacity = PackVMHostCapacityError(
            required_bytes=4 * 1024**3,
            available_bytes=3 * 1024**3,
        )
        raise SavedTurnRejectedError(
            "allocation /private/path detail stays private",
            error_code=capacity.code,
            terminal_details={
                "required_bytes": capacity.required_bytes,
                "available_bytes": capacity.available_bytes,
            },
        ) from capacity

    monkeypatch.setattr(_PresentationPackVmBackend, "materialize", refuse_allocation)
    cookie, _csrf, _origin = _authenticate(server)
    status, model_payload, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ai/profiles"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, model_payload
    assert refusals == []
    for path in (
        "/api/ui/full-catalog",
        "/api/ui/settings",
        "/api/command-protocol/v1/catalog",
    ):
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", path),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 503, (path, payload)
        assert payload["success"] is False
        data = payload["data"]
        assert data["code"] == "PACKVM_HOST_CAPACITY_INSUFFICIENT"
        assert data["required_bytes"] == 4 * 1024**3
        assert data["available_bytes"] == 3 * 1024**3
        assert data["retryable"] is True
        assert data["write_set"] == []
        assert "request_id" not in data
        assert "/private" not in json.dumps(payload)
        assert "The request is invalid" not in json.dumps(payload)
    assert refusals == [
        (
            "tobkiri.resource.application.presentation.v1",
            "defaultspack.presentation.read",
        )
    ] * 3


@pytest.mark.parametrize(
    "settings_vertical_server", ["packvm", "wasm"], indirect=True
)
def test_settings_reads_saved_values_and_models_through_real_broker(
    settings_vertical_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Settings use captured state and a nested model contract, without writes."""
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry

    root = tmp_path / "user-data"
    registry = ModelRegistry("defaults", user_data_root=root)
    registry.save(
        {
            "model_profile_id": "settings-model",
            "display_name": "Settings model",
            "model_id": "test-model",
            "credential_handle": "opaque:test-secret",
        },
        expected_revision=0,
    )
    path = root / "defaultspack" / "shared" / "frontend_settings.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "general": {"composer_placeholder": "Saved placeholder"},
                "_settings_revision": 7,
                "models": {"google_api_key": "hidden-test-secret"},
                "apis": {"api_keys": [{"value": "hidden-test-secret"}]},
                "_mutation_receipts": {"hidden-test-secret": {}},
            }
        ),
        encoding="utf-8",
    )
    before = path.read_bytes()
    server, _session, _authority = settings_vertical_server
    observed: list[RequestEnvelope] = []
    presentation_calls: list[tuple[str, dict]] = []
    original_dispatch = _session.broker._dispatch

    def observe_dispatch(backend, envelope, *args, **kwargs):
        observed.append(envelope)
        if isinstance(backend, _PresentationPackVmBackend):
            assert envelope.contract_id == "tobkiri.resource.application.presentation.v1"
            assert envelope.operation_id == "defaultspack.presentation.read"
            presentation_calls.append((observed[0].operation_id, dict(envelope.payload)))
        return original_dispatch(backend, envelope, *args, **kwargs)

    monkeypatch.setattr(_session.broker, "_dispatch", observe_dispatch)
    cookie, _csrf, _origin = _authenticate(server)
    for suffix in ("", "?full=true"):
        observed.clear()
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", f"/api/ui/settings{suffix}"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, payload
        assert len(observed) == 3
        outer, *nested = observed
        assert outer.operation_id == "tobkiri_ui_settings_pack.settings-read"
        assert {item.operation_id for item in nested} == {
            "rumi_model_registry_pack.model-profile-resource",
            "defaultspack.presentation.read",
        }
        assert len({item.context.request_id for item in observed}) == 3
        assert all(
            item.cancellation_requested is outer.cancellation_requested
            and item.deadline_monotonic <= outer.deadline_monotonic
            for item in nested
        )
        data = payload["data"]
        assert data["values"]["general"]["composer_placeholder"] == "Saved placeholder"
        assert data["document_revision"] == 7
        fields = {
            field["id"]: field
            for section in data["sections"]
            if section["id"] == "models"
            for field in section["fields"]
        }
        assert fields["preferred_model"]["options"] == [
            {"value": "settings-model", "label": "Settings model"}
        ]
        assert "hidden-test-secret" not in json.dumps(payload)
        assert "opaque:test-secret" not in json.dumps(payload)
    observed.clear()
    status, payload, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/full-catalog"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, payload
    catalog = payload["data"]
    assert catalog["app"]["name"] == "Tobkiri"
    assert catalog["settings"]["document_revision"] == 7
    assert {region["id"] for region in catalog["shell"]["layout"]["regions"]} == {
        "title_bar",
        "history",
        "chat_header",
        "chat_messages",
        "composer",
        "activity_preview",
        "right_sidebar",
        "settings_modal",
    }
    assert catalog["settings"]["values"]["general"]["composer_placeholder"] == "Saved placeholder"
    assert catalog["sidebar"]["items"]
    assert catalog["chat_rendering"]["renderers"]
    assert "hidden-test-secret" not in json.dumps(catalog)
    status, host_payload, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/catalog"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, host_payload
    assert host_payload["data"]["dynamic_host"]["profile_id"] == "defaults"
    observed.clear()
    status, command_payload, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/command-protocol/v1/catalog"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, command_payload
    command_catalog = command_payload["data"]
    assert command_catalog["kind"] == "ResolvedCommandCatalog"
    assert command_catalog["rollout"]["legacy_execution_enabled"] is False
    declarations = json.loads(
        (
            Path(__file__).resolve().parents[1]
            / "ecosystem"
            / "defaultspack"
            / "commands"
            / "default_commands.json"
        ).read_text(encoding="utf-8")
    )
    assert {item["identity"]["id"] for item in command_catalog["commands"]} == {
        item["id"] for item in declarations
    }
    available = {
        item["identity"]["id"]
        for item in command_catalog["commands"]
        if item["availability"]["status"] == "available"
    }
    assert available == {
        "help", "new", "clear", "tools", "status", "settings", "diff", "files",
        "history", "context", "permissions", "approvals", "usage", "theme",
        "keymap", "plugins", "mcp", "skills", "hooks",
        "terminal", "commit", "push", "patch", "restore",
    }
    approval_commands = {"terminal", "commit", "push", "patch", "restore"}
    assert all(
        item["authorization"]["approval_required"]
        for item in command_catalog["commands"]
        if item["identity"]["id"] in approval_commands
    )
    for query in ("profile_id=other", "approved=true", "operation=invoke"):
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", f"/api/command-protocol/v1/catalog?{query}"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 400, payload
    for query in ("profile_id=other", "full=true", "operation=write"):
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", f"/api/ui/full-catalog?{query}"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 400, payload
    for query in ("profile_id=other", "operation=write", "approved=true", "full=false"):
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", f"/api/ui/settings?{query}"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 400, payload
    ui_input = {
        "profile_id": "defaults",
        "kind": "ui",
        "model_options": [{"value": "settings-model", "label": "Settings model"}],
    }
    assert presentation_calls == [
        ("tobkiri_ui_settings_pack.settings-read", ui_input),
        ("tobkiri_ui_settings_pack.settings-read", ui_input),
        ("tobkiri_ui_settings_pack.catalog-read", ui_input),
        ("command.catalog.read", {"profile_id": "defaults", "kind": "commands"}),
    ]
    assert path.read_bytes() == before


def test_model_and_recovery_diagnostic_writes_use_dedicated_owner_routes(
    settings_vertical_server,
) -> None:
    """Finite UI state writes cross signed production HTTP and return receipts."""
    server, _session, _authority = settings_vertical_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    model_route = _contract("GET", "/api/ui/model-state")
    status, payload, _ = _request(server, "GET", model_route, headers=headers)
    assert status == 200, payload
    revision = payload["data"]["revision"]
    mutation_id = "production-model-mutation"
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(
        server, "PUT", _contract("PUT", "/api/ui/model-state"),
        body={
            "kind": "thinking_level", "value": "high",
            "expected_revision": revision, "mutation_id": mutation_id,
        }, headers=headers,
    )
    assert status == 200, payload
    assert payload["data"]["mutation_id"] == mutation_id
    assert payload["data"]["receipt"].startswith("sha256:")


def test_ui_model_state_native_routes_keep_signed_request_and_owner_receipt(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Native Model State borrows only the authenticated original GET and PUT."""
    from tobkiri_host.credential_store import host_credential_store_factory

    calls: list[NativeUiModelStateRequest] = []
    mutation_id = "native-model-state-mutation"

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        request.assert_current()
        calls.append(request)
        assert request.context.profile_id == "defaults"
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic > time.monotonic()
        namespace = canonical_digest({
            "kind": "model",
            "profile_id": request.context.profile_id,
            "caller": request.context.caller_principal.value,
        })
        if request.method == "read":
            assert request.request is None
            assert request.strategy_catalog is None
            assert request.mark_publication_possible is None
            return {
                "namespace": namespace,
                "revision": 4,
                "values": {
                    "preferred_model": "stub/default",
                    "thinking_level": "medium",
                    "strategy_reference": None,
                },
            }

        assert request.method == "write"
        assert request.request == {
            "kind": "thinking_level",
            "value": "high",
            "expected_revision": 4,
            "mutation_id": mutation_id,
            "profile_id": "defaults",
        }
        assert request.strategy_catalog is None
        assert request.mark_publication_possible is not None
        request.mark_publication_possible()
        state_ref = f"tobkiri.ui.model:{namespace}"
        fingerprint = canonical_digest({"kind": "thinking_level", "value": "high"})
        receipt = canonical_digest({
            "namespace": namespace,
            "mutation_id": mutation_id,
            "input": fingerprint,
        })
        return {
            "kind": "thinking_level",
            "value": "high",
            "namespace": namespace,
            "mutation_id": mutation_id,
            "receipt": receipt,
            "state_ref": state_ref,
            "revision": 5,
            "document_revision": 1,
            "idempotent_replay": False,
        }

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        }
        status, result, _ = _request(
            server, "GET", _contract("GET", "/api/ui/model-state"), headers=headers,
        )
        assert status == 200, result
        assert result["data"]["revision"] == 4
        assert "caller_session_digest" not in result["data"]

        settings_path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        before = settings_path.read_bytes() if settings_path.exists() else None
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, result, _ = _request(
            server,
            "PUT",
            _contract("PUT", "/api/ui/model-state"),
            body={
                "kind": "thinking_level",
                "value": "high",
                "expected_revision": 4,
                "mutation_id": mutation_id,
            },
            headers=headers,
        )
        assert status == 200, result
        assert result["data"]["mutation_id"] == mutation_id
        assert result["data"]["receipt"].startswith("sha256:")
        assert len(result["data"]["caller_session_digest"]) == 64
        after = settings_path.read_bytes() if settings_path.exists() else None
        assert after == before
        assert [item.method for item in calls] == ["read", "write"]


def test_ui_model_state_native_corrupt_read_keeps_http_error_without_fallback(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A confirmed native snapshot failure keeps the signed GET error shape."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.ui_model_state_native_v4 import NativeUiModelStateFailure

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        request.assert_current()
        assert request.method == "read"
        assert request.mark_publication_possible is None
        raise NativeUiModelStateFailure("settings-corrupt")

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        # A fallback would read this valid snapshot and return success.
        path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"{}")
        status, result, _ = _request(
            server,
            "GET",
            _contract("GET", "/api/ui/model-state"),
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 400, result
        assert result["data"]["code"] == "INVALID_REQUEST", result
        assert result["data"]["write_set"] == []
        assert path.read_bytes() == b"{}"


def test_ui_model_state_native_denial_never_falls_back_to_legacy_write(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A typed backing denial remains final and cannot invoke the old writer."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.ui_model_state_native_v4 import NativeUiModelStateFailure

    requests: list[NativeUiModelStateRequest] = []

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        requests.append(request)
        assert request.method == "write"
        assert request.request is not None
        assert request.request["profile_id"] == request.context.profile_id == "defaults"
        raise NativeUiModelStateFailure("denied")

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        status, result, _ = _request(
            server,
            "PUT",
            _contract("PUT", "/api/ui/model-state"),
            body={
                "kind": "thinking_level",
                "value": "high",
                "expected_revision": 0,
                "mutation_id": "native-model-state-denied",
            },
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 403, result
        assert result["data"]["code"] == "UNAPPROVED"
        assert len(requests) == 1


@pytest.mark.parametrize(
    ("failure_code", "expected_status", "public_code"),
    (
        ("conflict", 503, "API_FAILURE"),
        ("invalid", 400, "INVALID_REQUEST"),
        ("settings-corrupt", 400, "INVALID_REQUEST"),
    ),
)
def test_ui_model_state_native_prepublication_rejection_is_terminal_without_replay(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    failure_code: str, expected_status: int, public_code: str,
) -> None:
    """A proved no-effect rejection fails durably without invoking the legacy owner."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.ui_model_state_native_v4 import NativeUiModelStateFailure

    requests: list[NativeUiModelStateRequest] = []

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        requests.append(request)
        request.assert_current()
        assert request.method == "write"
        assert request.mark_publication_possible is not None
        raise NativeUiModelStateFailure(failure_code)

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        settings_path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        settings_path.parent.mkdir(parents=True, exist_ok=True)
        # The legacy owner would successfully mutate this valid empty snapshot.
        settings_path.write_bytes(b"{}")
        request_id = str(uuid.uuid4())
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        }
        body = {
            "kind": "thinking_level",
            "value": "high",
            "expected_revision": 0,
            "mutation_id": "native-model-state-prepublication-rejection",
        }
        status, result, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert status == expected_status, result
        assert result["data"]["code"] == public_code, result
        assert result["data"]["write_set"] == []
        assert settings_path.read_bytes() == b"{}"
        assert len(requests) == 1

        handler = server.handler_class
        assert handler is not None
        binding = handler._current_panel_auth_binding()
        assert binding is not None
        verified = server._panel_auth_manager.verify_session(
            cookie.split("=", 1)[1], binding,
        )
        assert verified is not None
        operation = server._operation_journal.operation_status(
            request_id, session_id=str(verified["session_id"]),
        )
        assert operation["state"] == "failed", operation
        assert operation["result"]["code"] == public_code
        assert operation["safe_error_code"] == public_code

        replay_status, replay, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert replay_status == expected_status, replay
        assert replay["data"]["code"] == public_code
        assert len(requests) == 1
        assert settings_path.read_bytes() == b"{}"


@pytest.mark.parametrize("invalid_fields", [
    {"mutation_id": "bad mutation id"},
    {"kind": "strategy_reference", "value": 123},
    {"kind": "strategy_reference", "value": "malformed strategy"},
    {"kind": "thinking_level", "value": []},
    pytest.param(
        {"kind": "preferred_model", "value": ""},
        id="lock-preflight-empty-preferred-model",
    ),
    pytest.param(
        {"kind": "preferred_model", "value": " \t\n"},
        id="lock-preflight-whitespace-preferred-model",
    ),
    pytest.param(
        {"kind": "thinking_level", "value": "bad"},
        id="lock-preflight-unknown-thinking-level",
    ),
    pytest.param(
        {"kind": "thinking_level", "value": None},
        id="lock-preflight-null-thinking-level",
    ),
    pytest.param(
        {"kind": "thinking_level", "value": False},
        id="lock-preflight-boolean-thinking-level",
    ),
    pytest.param(
        {"kind": "thinking_level", "value": {}},
        id="lock-preflight-object-thinking-level",
    ),
    pytest.param(
        {"kind": "preferred_model", "value": "x" * (16 * 1024)},
        id="oversized-preferred-model",
    ),
    pytest.param(
        {"kind": "thinking_level", "value": "x" * (16 * 1024)},
        id="oversized-thinking-level",
    ),
])
def test_ui_model_state_native_invalid_controls_reject_before_transport_or_catalog(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    invalid_fields: Mapping[str, Any],
) -> None:
    """Invalid wire controls retain the legacy response before native execution."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4

    requests: list[NativeUiModelStateRequest] = []

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        requests.append(request)
        raise AssertionError("invalid controls reached the native transport")

    original_invoke = ExactHostProviderBackendV4.invoke

    def reject_catalog(
        self: ExactHostProviderBackendV4, envelope: RequestEnvelope,
    ) -> ProviderOutcome:
        assert envelope.operation_id != "rumi_ai_strategy_runtime_pack.ai-strategy.catalog"
        return original_invoke(self, envelope)

    monkeypatch.setattr(ExactHostProviderBackendV4, "invoke", reject_catalog)
    unhashable_thinking_level = (
        invalid_fields.get("kind") == "thinking_level"
        and isinstance(invalid_fields.get("value"), (dict, list))
    )
    expected_status = 503 if unhashable_thinking_level else 400
    public_code = "API_FAILURE" if expected_status == 503 else "INVALID_REQUEST"

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        settings_path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        settings_path.parent.mkdir(parents=True, exist_ok=True)
        # Invalid input must leave the valid persisted snapshot unchanged.
        settings_path.write_bytes(b"{}")
        request_id = str(uuid.uuid4())
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        }
        body = {
            "kind": "thinking_level",
            "value": "high",
            "expected_revision": 0,
            "mutation_id": "native-model-state-invalid-controls",
        }
        body.update(invalid_fields)
        status, result, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert status == expected_status, result
        assert result["data"]["code"] == public_code, result
        assert result["data"]["write_set"] == []
        assert settings_path.read_bytes() == b"{}"
        assert requests == []

        handler = server.handler_class
        assert handler is not None
        binding = handler._current_panel_auth_binding()
        assert binding is not None
        verified = server._panel_auth_manager.verify_session(
            cookie.split("=", 1)[1], binding,
        )
        assert verified is not None
        operation = server._operation_journal.operation_status(
            request_id, session_id=str(verified["session_id"]),
        )
        assert operation["state"] == "failed", operation
        assert operation["result"]["code"] == public_code
        assert operation["safe_error_code"] == public_code

        replay_status, replay, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert replay_status == expected_status, replay
        assert replay["data"]["code"] == public_code
        assert requests == []
        assert settings_path.read_bytes() == b"{}"


def test_ui_model_state_recovered_rejection_proof_requires_exact_live_lineage() -> None:
    """A rejection cannot settle another envelope, unrelated error, or stale call."""
    from types import SimpleNamespace

    from tobkiri_host.errors import ProviderExecutionError

    from core_runtime.ui_model_state_native_v4 import (
        NativeUiModelStateRecoveredConflict,
        UiModelStateHTTPScope,
        bind_ui_model_state_http_scope,
        confirmed_publication_rejection,
        publication_possible,
    )

    stale = False

    def guard() -> None:
        if stale:
            raise PermissionError("capture changed")

    envelope: Any = SimpleNamespace(
        cancellation_requested=threading.Event(),
        deadline_monotonic=time.monotonic() + 60,
    )
    other: Any = SimpleNamespace(
        cancellation_requested=threading.Event(),
        deadline_monotonic=time.monotonic() + 60,
    )
    scope = UiModelStateHTTPScope("panel", object(), "runtime", guard, "write", {}, {})
    rejection = NativeUiModelStateRecoveredConflict("conflict")
    scope.mark_publication_possible(envelope)
    scope.record_recovered_rejection(envelope, rejection)
    wrapped = ProviderExecutionError("provider failed")
    wrapped.__cause__ = rejection
    unrelated = RuntimeError("journal failed")
    unrelated.__context__ = rejection
    interrupted = RuntimeError("interrupted")
    interrupted.__cause__ = rejection
    assert scope.recovered_rejection(error=wrapped)
    assert not scope.recovered_rejection(error=unrelated)
    assert not scope.recovered_rejection(error=interrupted)
    assert not scope.recovered_rejection(
        error=NativeUiModelStateRecoveredConflict("conflict"),
    )
    assert not scope.recovered_rejection(error=wrapped, envelope=other)
    assert scope.publication_possible(envelope)  # A legacy fallback stays forbidden.
    with bind_ui_model_state_http_scope(scope):
        assert publication_possible(envelope)
        assert confirmed_publication_rejection(envelope, wrapped)
        assert not confirmed_publication_rejection(other, wrapped)
        assert not confirmed_publication_rejection(envelope, unrelated)
        envelope.cancellation_requested.set()
        assert publication_possible(envelope)
        assert not scope.recovered_rejection(error=wrapped)
        envelope.cancellation_requested.clear()
        stale = True
        assert publication_possible(envelope)
        assert not scope.recovered_rejection(error=wrapped)
        stale = False
        envelope.deadline_monotonic = time.monotonic() - 1
        assert publication_possible(envelope)
        assert not scope.recovered_rejection(error=wrapped)

    # The request scope must not retain exception tracebacks after delivery.
    import gc
    import weakref

    rejection_ref = weakref.ref(rejection)
    del rejection, wrapped, unrelated, interrupted
    gc.collect()
    assert rejection_ref() is None
    assert not scope.recovered_rejection(
        error=NativeUiModelStateRecoveredConflict("different exception"),
    )


@pytest.mark.parametrize(
    ("failure_code", "expected_status", "public_code"),
    (
        ("recovered-conflict", 503, "API_FAILURE"),
        ("recovered-invalid", 400, "INVALID_REQUEST"),
    ),
)
def test_ui_model_state_native_recovered_rejection_is_terminal_without_replay(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    failure_code: str, expected_status: int, public_code: str,
) -> None:
    """A restored owner rejection fails durably without replaying the mutation."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.ui_model_state_native_v4 import NativeUiModelStateFailure

    requests: list[NativeUiModelStateRequest] = []

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        requests.append(request)
        request.assert_current()
        assert request.method == "write"
        assert request.mark_publication_possible is not None
        request.mark_publication_possible()
        request.assert_current()
        raise NativeUiModelStateFailure(failure_code)

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        settings_path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        settings_path.parent.mkdir(parents=True, exist_ok=True)
        # The legacy owner would successfully mutate this valid empty snapshot.
        settings_path.write_bytes(b"{}")
        request_id = str(uuid.uuid4())
        headers = {
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        }
        body = {
            "kind": "thinking_level",
            "value": "high",
            "expected_revision": 0,
            "mutation_id": "native-model-state-recovered-rejection",
        }
        status, result, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert status == expected_status, result
        assert result["data"]["code"] == public_code, result
        assert result["data"]["write_set"] == []
        assert settings_path.read_bytes() == b"{}"
        assert len(requests) == 1

        handler = server.handler_class
        assert handler is not None
        binding = handler._current_panel_auth_binding()
        assert binding is not None
        verified = server._panel_auth_manager.verify_session(
            cookie.split("=", 1)[1], binding,
        )
        assert verified is not None
        operation = server._operation_journal.operation_status(
            request_id, session_id=str(verified["session_id"]),
        )
        assert operation["state"] == "failed", operation
        assert operation["result"]["code"] == public_code
        assert operation["safe_error_code"] == public_code

        replay_status, replay, _ = _request(
            server, "PUT", _contract("PUT", "/api/ui/model-state"),
            body=body, headers=headers,
        )
        assert replay_status == expected_status, replay
        assert replay["data"]["code"] == public_code
        assert len(requests) == 1
        assert settings_path.read_bytes() == b"{}"


def test_ui_model_state_native_lost_reply_after_permit_is_indeterminate(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A lost native write result after its permit never retries the legacy owner."""
    from tobkiri_host.credential_store import host_credential_store_factory

    from core_runtime.ui_model_state_native_v4 import (
        NativeUiModelStatePublicationUnconfirmed,
    )

    requests: list[NativeUiModelStateRequest] = []

    def native_state(request: NativeUiModelStateRequest) -> Mapping[str, Any]:
        requests.append(request)
        assert request.method == "write"
        assert request.mark_publication_possible is not None
        request.mark_publication_possible()
        raise NativeUiModelStatePublicationUnconfirmed()

    _publish_native_runtime_fixture(monkeypatch)
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
        capture_native_ui_model_state=native_state,
    ) as (server, _session, _authority):
        cookie, csrf, origin = _authenticate(server)
        settings_path = tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
        before = settings_path.read_bytes() if settings_path.exists() else None
        status, result, _ = _request(
            server,
            "PUT",
            _contract("PUT", "/api/ui/model-state"),
            body={
                "kind": "thinking_level",
                "value": "high",
                "expected_revision": 0,
                "mutation_id": "native-model-state-lost-reply",
            },
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 409, result
        assert result["data"]["state"] == "indeterminate"
        assert result["data"]["retryable"] is False
        assert len(requests) == 1
        after = settings_path.read_bytes() if settings_path.exists() else None
        assert after == before


def test_project_state_uses_captured_owner_through_production_http(
    settings_vertical_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Project reads and CAS writes cross the signed owner edge exactly once."""
    from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4
    from ecosystem.tobkiri_ui_settings_pack.runtime.projects import ProjectStateStore

    project_operations = {
        "tobkiri_ui_settings_pack.projects-read",
        "tobkiri_ui_settings_pack.projects-replace",
    }
    captured_owners: list[tuple[str, str, str]] = []
    original_host_invoke = ExactHostProviderBackendV4.invoke

    def observe_owner(self, envelope):
        if envelope.operation_id in project_operations:
            invocation = self._invocation_context(envelope)
            captured_owners.append(
                (
                    envelope.operation_id,
                    invocation.presentation_owner_principal_id,
                    envelope.context.caller_principal.value,
                )
            )
        return original_host_invoke(self, envelope)

    monkeypatch.setattr(ExactHostProviderBackendV4, "invoke", observe_owner)
    server, _session, _authority = settings_vertical_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    route = _contract("GET", "/api/projects")
    status, payload, _ = _request(server, "GET", route, headers=headers)
    assert status == 200, payload
    assert payload["data"] == {
        "namespace": "defaultspack.projects.v1",
        "revision": 0,
        "projects": [],
    }
    assert len(captured_owners) == 1
    assert captured_owners[0][0] == "tobkiri_ui_settings_pack.projects-read"
    assert captured_owners[0][1] == captured_owners[0][2]
    store = ProjectStateStore(
        tmp_path / "user-data",
        "defaults",
        captured_owners[0][1],
    )
    assert not store.path.exists()

    for query in ("profile_id=other", "approved=true", "path=/tmp/projects"):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", f"/api/projects?{query}"),
            headers=headers,
        )
        assert status == 400, payload
        assert not store.path.exists()

    project = {
        "id": "group-production",
        "title": "Production Project",
        "workspace_id": "workspace-production",
        "workspace_label": "Production Workspace",
        "workspace_root": str(tmp_path / "workspace"),
        "rumi_data_path": str(tmp_path / "workspace" / ".rumiDP"),
    }
    body = {
        "projects": [project],
        "expected_revision": 0,
        "mutation_id": "projects-production-mutation",
    }
    write_route = _contract("PUT", "/api/projects")
    status, payload, _ = _request(server, "PUT", write_route, body=body)
    assert status in {401, 403}, payload
    assert not store.path.exists()

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(
        server,
        "PUT",
        write_route,
        body=body,
        headers=headers,
    )
    assert status == 200, payload
    acknowledgement = payload["data"]
    assert acknowledgement["namespace"] == "defaultspack.projects.v1"
    assert acknowledgement["revision"] == 1
    assert acknowledgement["projects"] == [project]
    assert acknowledgement["mutation_id"] == body["mutation_id"]
    assert acknowledgement["receipt"].startswith("sha256:")
    assert len(acknowledgement["caller_session_digest"]) == 64
    assert captured_owners[-1] == (
        "tobkiri_ui_settings_pack.projects-replace",
        captured_owners[0][1],
        captured_owners[0][2],
    )
    assert store.read()["projects"] == [project]
    before = store.path.read_bytes()

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, replay, _ = _request(
        server,
        "PUT",
        write_route,
        body=body,
        headers=headers,
    )
    assert status == 200, replay
    assert replay["data"] == acknowledgement
    assert store.path.read_bytes() == before

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, conflict, _ = _request(
        server,
        "PUT",
        write_route,
        body={**body, "projects": []},
        headers=headers,
    )
    assert status != 200, conflict
    assert store.path.read_bytes() == before


def test_connection_status_reads_canonical_registry_without_writing(
    settings_vertical_server,
    tmp_path: Path,
) -> None:
    """The fixed status route projects one captured owner snapshot only."""
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry

    registry = ProviderRegistry("defaults", user_data_root=tmp_path / "user-data")
    registry.save(
        {
            "provider_instance_id": "connection/openai:main",
            "adapter_id": "openai",
            "display_name": "OpenAI main",
            "credential_handle": "opaque:connection-secret",
            "endpoint": "https://api.openai.com",
            "enabled": True,
            "metadata": {"catalog_provider_id": "openai"},
        },
        expected_revision=0,
    )
    before = registry.path.read_bytes()
    server, _session, _authority = settings_vertical_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    legacy_path = "/api/ui/provider-health"
    for path, expected_data in (
        (legacy_path, None),
        (_contract("GET", legacy_path), {
            "state": "contract_dispatch_denied", "code": "CONTRACT_OPERATION_UNKNOWN",
        }),
    ):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, denied, _ = _request(server, "GET", path, headers=headers)
        assert status == 404, (path, denied)
        assert denied["success"] is False
        assert denied["data"] == expected_data
    assert registry.path.read_bytes() == before

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    route = _contract("GET", "/api/connections/status")
    status, payload, _ = _request(server, "GET", route, headers=headers)
    assert status == 200, payload
    assert payload["data"] == {
        "revision": 1,
        "providers": [{
            "provider_instance_id": "connection/openai:main",
            "display_name": "OpenAI main",
            "enabled": True,
            "credential_status": "configured",
            "health_status": "unverified",
            "reachability": "unknown",
            "observed_at": None,
            "catalog_provider_id": "openai",
        }],
    }
    assert "connection-secret" not in json.dumps(payload)
    assert "https://api.openai.com" not in json.dumps(payload)
    assert registry.path.read_bytes() == before
    for query in ("profile_id=other", "approved=true", "path=/tmp/registry"):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(
            server, "GET", _contract("GET", f"/api/connections/status?{query}"),
            headers=headers,
        )
        assert status == 400, payload
        assert registry.path.read_bytes() == before

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(
        server, "GET", _contract("GET", "/api/ui/recovery-diagnostics"),
        headers=headers,
    )
    assert status == 200, payload
    diagnostic_revision = payload["data"]["revision"]
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(
        server, "POST", _contract("POST", "/api/ui/client-events"),
        body={
            "diagnostic": {
                "schema_version": "rumi.client_diagnostic.v2",
                "event_id": "event-production", "session_id": "session-production",
                "fingerprint": "fingerprint-production", "privacy_mode": "standard",
                "source": "react", "category": "crash", "level": "error",
                "message": "renderer crashed",
            },
            "expected_revision": diagnostic_revision,
            "mutation_id": "production-diagnostic-mutation",
        }, headers=headers,
    )
    assert status == 200, payload
    assert payload["data"]["recorded"] is True
    assert payload["data"]["receipt"].startswith("sha256:")


def test_history_list_reads_real_captured_store_without_mutation(
    production_server,
    tmp_path: Path,
) -> None:
    """The full UI reads its own stored history through the real Broker."""
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore

    store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
    store.create({"id": "history-1", "title": "History entry"}, expected_revision=0)
    before = store.path.read_bytes()
    server, _session, _authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    status, payload, _headers = _request(
        server,
        "GET",
        _contract("GET", "/api/chat/conversations"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, payload
    assert payload["data"] == {
        "conversations": [
            {**item, "model": item["model_reference"]} for item in store.snapshot()["conversations"]
        ],
        "total": 1,
        "store_revision": 1,
    }
    for query in ("profile_id=other", "operation=delete", "approved=true"):
        status, payload, _headers = _request(
            server,
            "GET",
            _contract("GET", f"/api/chat/conversations?{query}"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 400, payload
    assert store.path.read_bytes() == before


def test_project_folder_prepare_http_accepts_bounded_roots_before_native_approval(
    production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Keep HTTP/Broker/Host fences while replacing only the OS picker port."""
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime.project_directory_launcher import LauncherDirectoryPickerPort
    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore

    server, _session, authority = production_server
    roots: list[Path] = []
    monkeypatch.setattr(LauncherDirectoryPickerPort, "pick_directories", lambda _self: roots)
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
    mounts = WorkspaceMountStore("defaults", user_data_root=tmp_path / "user-data")

    def post(path: str, body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
        status, result, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, result

    path = "/api/projects/workspace"
    for index, (count, primary, legacy) in enumerate(
        ((1, 0, False), (2, 0, False), (2, 1, False), (1, 0, True), (32, 31, False), (2, 1, False))
    ):
        roots = [
            tmp_path
            / (
                f"folder-{index}-{item}".ljust(255, "x")
                if count == 32
                else f"folder-{index}-{item}"
            )
            for item in range(count)
        ]
        if index == 5:
            roots = [tmp_path / f"parent-{item}" / "same-name" for item in range(count)]
        for root in roots:
            root.mkdir(parents=True)
        status, picked = post("/api/ui/select-directory", {})
        assert status == 200
        choice = picked["data"]
        tokens = [item["selection_id"] for item in choice["selections"]]
        assert choice["primary_selection_id"] == choice["selection_id"] == tokens[0]
        request = (
            {"selection_id": tokens[0]}
            if legacy
            else {"selection_ids": tokens, "primary_selection_id": tokens[primary]}
        )
        if index == 1:
            pending_count = len(authority.list_host_pending_effects())
            invalid_requests = (
                {"selection_ids": [], "primary_selection_id": tokens[0]},
                {
                    "selection_ids": [f"unused-{item}" for item in range(33)],
                    "primary_selection_id": "unused-0",
                },
                {"selection_ids": [tokens[0], tokens[0]], "primary_selection_id": tokens[0]},
                {**request, "approved": True},
                {**request, "path": str(roots[0])},
                {**request, "workspace_ids": ["client-substitution"]},
                {**request, "primary_selection_id": "outside"},
            )
            for invalid in invalid_requests:
                status, _rejected = post(
                    path,
                    {
                        "phase": "prepare",
                        "effect_kind": "workspace_mount",
                        "correlation_id": str(uuid.uuid4()),
                        "request": invalid,
                    },
                )
                assert status in {400, 403, 503}
                assert len(authority.list_host_pending_effects()) == pending_count
                assert not mounts.path.exists()
        status, prepared = post(
            path,
            {
                "phase": "prepare",
                "effect_kind": "workspace_mount",
                "correlation_id": str(uuid.uuid4()),
                "request": request,
            },
        )
        assert status == 200, prepared
        effect = prepared["data"]
        assert effect["state"] == "approval_pending"
        metadata = effect["redacted_metadata"]
        assert len(metadata["workspace_ids"]) == count
        assert metadata["workspace_id"] == metadata["workspace_ids"][primary]
        assert len(set(metadata["workspace_ids"])) == count
        assert all(str(root) not in json.dumps(prepared) for root in roots)
        assert all(token not in json.dumps(prepared) for token in tokens)
        assert not mounts.path.exists()
        status, detail = post(
            "/api/interactive-approval/v1/get",
            {
                "request_id": effect["approval_request_id"],
            },
        )
        assert status == 200, detail
        assert detail["data"]["state"] == "pending"
        assert detail["data"]["typed_confirmation_required"] is True
        approval_metadata = detail["data"]["redacted_metadata"]
        assert approval_metadata == {
            key: value for key, value in metadata.items() if key != "workspace_ids"
        }
        assert len(approval_metadata) <= 32
        assert all(
            isinstance(value, str) and len(value) <= 512 for value in approval_metadata.values()
        )
        review = approval_metadata["detail"] + "".join(
            approval_metadata[key]
            for key in sorted(approval_metadata)
            if key.startswith("folder_details_")
        )
        assert review == (
            f"Primary workspace: {metadata['workspace_id']}\n"
            + "\n".join(
                f"Folder {item + 1}: {root.name}\nWorkspace: {metadata['workspace_ids'][item]}"
                for item, root in enumerate(roots)
            )
        )
        status, recovered = post(
            path,
            {"phase": "status", "effect_id": effect["effect_id"]},
        )
        assert status == 200, recovered
        assert recovered["data"]["redacted_metadata"] == metadata
        if index % 2:
            status, denied = post(
                "/api/interactive-approval/v1/deny",
                {
                    "request_id": effect["approval_request_id"],
                    "ui_operator": sign_ui_operator(
                        effect["approval_request_id"],
                        nonce=f"folder-denial-{index}",
                        decision="deny",
                        request_snapshot_digest=detail["data"]["request_snapshot_digest"],
                        typed_confirmation_digest=None,
                    ),
                },
            )
            assert status == 200, denied
            assert denied["data"]["state"] == "denied"
            phase = "resume"
        else:
            phase = "cancel"
        status, cancelled = post(path, {"phase": phase, "effect_id": effect["effect_id"]})
        assert status == 200, cancelled
        assert cancelled["data"]["state"] == "cancelled"
        assert not mounts.path.exists()

def test_workspace_reads_use_the_real_captured_owner_without_mutation(
    production_server,
    tmp_path: Path,
) -> None:
    """The coding UI lists and gets mounts through the signed Shell edge."""

    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore

    workspace = tmp_path / "workspace"
    workspace.mkdir()
    store = WorkspaceMountStore("defaults", user_data_root=tmp_path / "user-data")
    mounted = store.mount(
        "workspace-1",
        str(workspace),
        expected_revision=0,
        metadata={"label": "Repository", "trusted": True},
    )
    store.select("workspace-1", expected_revision=mounted["revision"])
    before = store.path.read_bytes()

    server, _session, _authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    headers = {"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())}
    status, payload, _response_headers = _request(
        server,
        "GET",
        _contract("GET", "/api/coding/workspaces"),
        headers=headers,
    )
    assert status == 200, payload
    assert payload["data"]["selected_workspace_id"] == "workspace-1"
    assert payload["data"]["revision"] == 2
    expected_workspace = {
        "workspace_id": "workspace-1",
        "label": "Repository",
        "root_path": str(workspace.resolve()),
        "trusted": True,
        "trust_granted_at": None,
        "last_used_at": mounted["mount"]["updated_at"],
        "metadata": {},
    }
    assert payload["data"]["workspaces"] == [expected_workspace]

    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _response_headers = _request(
        server,
        "GET",
        _contract("GET", "/api/coding/workspaces/get?workspace_id=workspace-1"),
        headers=headers,
    )
    assert status == 200, payload
    assert payload["data"]["workspace"] == expected_workspace

    for query in ("profile_id=other", "operation=mount", "workspace_id=../escape"):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _response_headers = _request(
            server,
            "GET",
            _contract("GET", f"/api/coding/workspaces/get?{query}"),
            headers=headers,
        )
        assert status == 400, payload
    assert store.path.read_bytes() == before


def test_conversation_create_uses_real_broker_and_rejects_replay(
    production_server,
    tmp_path: Path,
) -> None:
    """Only the captured, authenticated create writes once at its snapshot."""
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore

    store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
    path = _contract("POST", "/api/chat/conversations")
    body = {"id": str(uuid.uuid4()), "expected_revision": 0, "model": "owned-model"}
    for injected in ({"profile_id": "other"}, {"approved": True}, {"operation": "delete"}):
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(
            server, "POST", path, body={**body, **injected}, headers=headers
        )
        assert status == 400, payload
    status, payload, _ = _request(server, "POST", path, body=body)
    assert status in {401, 403}, payload
    assert not store.path.exists()
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(server, "POST", path, body=body, headers=headers)
    assert status == 200, payload
    assert payload["data"]["id"] == body["id"]
    assert payload["data"]["model"] == "owned-model"
    assert store.snapshot()["revision"] == 1
    before = store.path.read_bytes()
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(server, "POST", path, body=body, headers=headers)
    assert status != 200, payload
    assert store.path.read_bytes() == before
    assert not ConversationStore("other", user_data_root=tmp_path / "user-data").path.exists()
    identifier = body["id"]
    headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
    status, payload, _ = _request(
        server,
        "GET",
        _contract("GET", f"/api/chat/conversation?conversation_id={identifier}"),
        headers=headers,
    )
    assert status == 200, payload
    assert payload["data"]["conversation_revision"] == 1
    assert payload["data"]["model"] == "owned-model"

    def mutate(method: str, revision: int, **extra: object) -> tuple[int, dict]:
        headers["X-Tobkiri-Request-ID"] = str(uuid.uuid4())
        status, payload, _ = _request(
            server,
            method,
            _contract(method, "/api/chat/conversation"),
            body={
                "conversation_id": identifier,
                "expected_conversation_revision": revision,
                **extra,
            },
            headers=headers,
        )
        return status, payload

    for updates in (
        {"id": "replace"},
        {"messages": []},
        {"conversation_revision": 9},
        {"is_starred": "true"},
    ):
        status, payload = mutate("PUT", 1, updates=updates)
        assert status == 400, payload
        assert store.path.read_bytes() == before
    status, payload = mutate("PUT", 1, updates={"title": "Updated", "model": "new-model"})
    assert status == 200, payload
    assert payload["data"]["title"] == "Updated"
    assert payload["data"]["model"] == "new-model"
    assert payload["data"]["conversation_revision"] == 2
    before = store.path.read_bytes()
    for method, extra in (("PUT", {"updates": {"title": "Stale"}}), ("DELETE", {})):
        status, payload = mutate(method, 1, **extra)
        assert status != 200, payload
        assert store.path.read_bytes() == before
    status, payload = mutate("DELETE", 2)
    assert status == 200, payload
    assert payload["data"] == {"deleted": True}
    assert store.get(identifier) is None
    before = store.path.read_bytes()
    status, payload = mutate("DELETE", 2)
    assert status != 200, payload
    assert store.path.read_bytes() == before


def test_model_profile_list_uses_real_registry_and_rejects_client_profile(
    production_server,
    tmp_path: Path,
) -> None:
    """Read persisted model identities through authenticated production HTTP."""
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry

    registry = ModelRegistry("defaults", user_data_root=tmp_path / "user-data")
    registry.save(
        {
            "model_profile_id": "ui-model",
            "display_name": "UI model",
            "model_id": "test-model",
            "credential_handle": "opaque:test-only",
        },
        expected_revision=0,
    )
    server, _session, _authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    status, payload, _headers = _request(
        server,
        "GET",
        _contract("GET", "/api/ai/profiles"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, payload
    assert payload["data"] == {
        "profiles": [
            {
                "profile_id": "ui-model",
                "display_name": "UI model",
                "model_id": "test-model",
            }
        ],
        "count": 1,
        "registry_revision": 1,
    }
    status, payload, _headers = _request(
        server,
        "GET",
        _contract("GET", "/api/ai/profiles?profile_id=other"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 400, payload
    assert payload["data"]["code"] == "invalid_contract_payload"


def test_model_settings_native_read_preserves_signed_http_and_legacy_owner(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Only the signed direct GET lends its live lease to the Model read port."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.model_settings_native_v4 import MINIMUM_MEMORY
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.admission import (
        DurableResourceLedger, ResourceAmount, ResourceReservation,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.errors import ResourceExhaustedError

    root = tmp_path / "user-data"
    registry = ModelRegistry("defaults", user_data_root=root)
    mode = "native"
    native_reads: list[ipc.NativeModelSettingsRequest] = []
    legacy_reads: list[str] = []
    admitted_amounts: list[int] = []
    read_text = Path.read_text
    reserve = DurableResourceLedger.reserve

    def observe_legacy_document(path: Path, *args, **kwargs) -> str:
        # The sealed owner can load its class under a different module name.
        # Observe the original file read instead of one imported class copy.
        if path == registry.path:
            legacy_reads.append(registry.profile_id)
        return read_text(path, *args, **kwargs)

    def reserve_model_read(
        ledger: DurableResourceLedger, profile_id: str, amount: ResourceAmount,
        *, detached: bool = False,
    ) -> ResourceReservation:
        admitted_amounts.append(amount.memory_bytes)
        if mode == "unfunded" and amount.memory_bytes >= MINIMUM_MEMORY:
            raise ResourceExhaustedError("test Profile capacity")
        return reserve(ledger, profile_id, amount, detached=detached)

    def native_read(request: ipc.NativeModelSettingsRequest) -> Mapping[str, object]:
        request.assert_current()
        native_reads.append(request)
        assert request.context.profile_id == "defaults"
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic > time.monotonic()
        assert max(admitted_amounts) >= MINIMUM_MEMORY
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "legacy-read-required":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "unconfirmed":
            raise RuntimeError("physical completion unconfirmed")
        document = json.loads(registry.path.read_bytes())
        saved = document["profiles"]["daily"]
        row = {
            "profile_id": saved["model_profile_id"],
            "model_id": saved["model_id"],
            "display_name": saved["display_name"],
            "max_output_tokens": saved["parameters"]["max_tokens"],
            "provider_id": saved["metadata"]["provider_connection_id"],
            "route_configured": True,
        }
        if mode == "invalid":
            row["credential_handle"] = "must-not-be-public"
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        return {
            "profiles": [row], "count": 1, "registry_revision": document["revision"],
        }

    monkeypatch.setattr(Path, "read_text", observe_legacy_document)
    monkeypatch.setattr(DurableResourceLedger, "reserve", reserve_model_read)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_conversation_get_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_receipt_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_settlement_writer", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_provider_prepare_planner", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_save_writer", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_resolve_reader", lambda: None)
    monkeypatch.setattr(
        ipc, "capture_launcher_model_settings_reader", lambda: native_read,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as (server, session, _authority):
        observed: list[RequestEnvelope] = []
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            observed.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        get_route = _contract("GET", "/api/ai/profiles")
        status, result, _ = _request(server, "GET", get_route)
        assert status == 401, result
        assert not native_reads and not legacy_reads

        ProviderRegistry("defaults", user_data_root=root).save({
            "provider_instance_id": "provider.fixture",
            "adapter_id": "openai-compatible",
            "endpoint": "https://provider.example/v1",
        }, expected_revision=0)
        cookie, csrf, origin = _authenticate(server)
        status, result, _ = _request(
            server, "POST", _contract("POST", "/api/ai/profiles"),
            body={
                "model_profile_id": "daily",
                "model_id": "test-model",
                "provider_instance_id": "provider.fixture",
                "display_name": "Daily",
                "expected_revision": 0,
                "provider_registry_revision": 1,
                "max_output_tokens": 2048,
            },
            headers={
                "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200, result
        assert not native_reads
        expected = result["data"]
        assert expected["profiles"][0]["max_output_tokens"] == 2048
        assert expected["registry_revision"] == 1
        before = registry.path.read_bytes()

        def get(
            path: str, request_id: str | None = None,
        ) -> tuple[int, dict[str, object]]:
            status, result, _ = _request(
                server, "GET", path,
                headers={
                    "Cookie": cookie,
                    "X-Tobkiri-Request-ID": request_id or str(uuid.uuid4()),
                },
            )
            return status, result

        request_id = str(uuid.uuid4())
        observed.clear()
        legacy_reads.clear()
        admitted_amounts.clear()
        status, result = get(get_route, request_id)
        assert status == 200 and result["data"] == expected, result
        assert len(native_reads) == len(observed) == 1 and legacy_reads == []
        assert observed[0].resource_reservation_id is not None
        assert observed[0].payload == {"profile_id": "defaults", "operation": "list"}
        assert native_reads[0].context == observed[0].context
        assert native_reads[0].deadline_monotonic == observed[0].deadline_monotonic
        status, result = get(get_route, request_id)
        assert status == 409, result

        status, result = get(_contract("GET", "/api/ui/settings"))
        assert status == 200, result
        assert len(native_reads) == 1 and legacy_reads == ["defaults"]

        for mode in ("inapplicable", "legacy-read-required", "unfunded"):
            legacy_reads.clear()
            previous_native = len(native_reads)
            status, result = get(get_route)
            assert status == 200 and result["data"] == expected, (mode, result)
            assert len(native_reads) == previous_native + (mode != "unfunded")
            assert legacy_reads == ["defaults"]

        instance = server._native_provider_prepare_instance
        for mode in ("invalid", "unconfirmed", "stale"):
            legacy_reads.clear()
            status, result = get(get_route)
            assert status >= 400 and legacy_reads == [], (mode, result)
            assert "must-not-be-public" not in str(result)
        with server._lifecycle_lock:
            server._native_provider_prepare_instance = instance
        assert registry.path.read_bytes() == before


def test_model_settings_native_save_preserves_signed_dispatch_and_journal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Borrow the exact Settings POST and reconcile a lost publication reply."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied, LeaseState
    from core_runtime.model_settings_native_v4 import (
        SAVE_CONTRACT,
        SAVE_OPERATION,
        current_model_save_http_scope,
        publication_possible,
    )
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.process import (
        _provider_connection_snapshot,
    )
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.credential_store import host_credential_store_factory

    root = tmp_path / "user-data"
    models = ModelRegistry("defaults", user_data_root=root)
    providers = ProviderRegistry("defaults", user_data_root=root)
    route = _contract("POST", "/api/ai/profiles")
    body = {
        "model_profile_id": "daily",
        "model_id": "provider-model",
        "provider_instance_id": "provider.fixture",
        "display_name": "Daily",
        "expected_revision": 0,
        "provider_registry_revision": 1,
        "max_output_tokens": 2048,
    }
    normalized = {
        "operation": "save",
        "expected_revision": 0,
        "provider_registry_revision": 1,
        "preserve_existing": True,
        "record": {
            "model_profile_id": "daily",
            "model_id": "provider-model",
            "display_name": "Daily",
            "metadata": {"provider_connection_id": "provider.fixture"},
            "enabled": True,
            "parameters": {"max_tokens": 2048},
        },
    }
    observed: list[RequestEnvelope] = []
    borrowed: list[ipc.NativeModelSaveRequest] = []
    reads: list[ipc.NativeProviderSnapshotRequest] = []
    unconfirmed = False
    decline_snapshot = False
    provider_read_operation = "rumi_provider_registry_pack.provider-registry-resource"

    def native_snapshot(request: ipc.NativeProviderSnapshotRequest) -> Mapping[str, object]:
        read = observed[-1]
        assert read.operation_id == provider_read_operation
        assert request.context is read.context
        assert request.deadline_monotonic == read.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert read.resource_reservation_id is not None
        chain = [read]
        if request.role == "model-save":
            manage = observed[-2]
            assert manage.operation_id == SAVE_OPERATION
            assert read.context.caller_principal == manage.target_principal
            assert read.lease.token != manage.lease.token
            assert read.resource_reservation_id != manage.resource_reservation_id
            assert read.deadline_monotonic <= manage.deadline_monotonic
            chain.append(manage)
        else:
            assert request.role == "shell-settings"
        for envelope in chain:
            _, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
            assert state is LeaseState.DISPATCHED
        request.assert_current()
        reads.append(request)
        if decline_snapshot:
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        return _provider_connection_snapshot(providers.snapshot())

    native_snapshot.supports_projected = True

    def native_save(request: ipc.NativeModelSaveRequest) -> Mapping[str, object]:
        borrowed.append(request)
        request.assert_current()
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.request == body
        assert request.provider == {
            "revision": 1,
            "providers": [{"provider_instance_id": "provider.fixture", "enabled": True}],
        }
        scope = current_model_save_http_scope()
        assert scope is not None and scope.session is session
        assert scope.normalized_payload == normalized
        envelope = next(
            call for call in reversed(observed) if call.operation_id == SAVE_OPERATION
        )
        assert envelope.payload == normalized
        assert request.context == envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert not publication_possible(envelope)
        request.mark_publication_possible()
        assert publication_possible(envelope)
        assert not publication_possible(replace(envelope))
        assert not publication_possible(observed[-1])
        with pytest.raises(PermissionError):
            request.mark_publication_possible()
        if unconfirmed:
            raise ipc.NativeModelSavePublicationUnconfirmed("test reply loss")
        return {"action": "saved", "store_revision": 1, "profile": normalized["record"]}

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_conversation_get_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_receipt_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_settlement_writer", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_provider_prepare_planner", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_settings_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_resolve_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_save_writer", lambda: native_save)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_snapshot_reader", lambda: native_snapshot,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_PresentationPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as (server, session, authority):
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            observed.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        providers.save({
            "provider_instance_id": "provider.fixture",
            "adapter_id": "openai-compatible",
            "endpoint": "https://provider.example/v1",
            "credential_handle": "opaque:test-only",
        }, expected_revision=0)
        status, result, _ = _request(server, "POST", route, body=body)
        assert status == 401 and not borrowed, result
        connections_route = _contract("GET", "/api/connections/status")
        status, result, _ = _request(server, "GET", connections_route)
        assert status == 401 and not reads, result
        cookie, csrf, origin = _authenticate(server)

        def get_connections() -> Mapping[str, object]:
            status, result, _ = _request(server, "GET", connections_route, headers={
                "Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            })
            assert status == 200, result
            return result["data"]

        connections = get_connections()
        assert "opaque:test-only" not in json.dumps(connections)
        assert "https://provider.example" not in json.dumps(connections)
        assert [request.role for request in reads] == ["shell-settings"]
        with pytest.raises((AuthorityDenied, PermissionError)):
            reads[-1].assert_current()
        decline_snapshot = True
        assert get_connections() == connections
        assert [request.role for request in reads] == ["shell-settings"] * 2
        decline_snapshot = False
        reads.clear()

        def post(request_id: str) -> tuple[int, dict[str, object]]:
            status, result, _ = _request(
                server, "POST", route, body=body, headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": request_id,
                },
            )
            return status, result

        request_id = str(uuid.uuid4())
        status, result = post(request_id)
        assert status == 200, result
        assert result["data"] == {
            "count": 1,
            "registry_revision": 1,
            "profiles": [{
                "profile_id": "daily",
                "model_id": "provider-model",
                "display_name": "Daily",
                "max_output_tokens": 2048,
                "provider_id": "provider.fixture",
                "route_configured": True,
            }],
        }
        assert post(request_id) == (status, result)
        assert len(borrowed) == 1
        confirmed_result = result

        unconfirmed = True
        request_id = str(uuid.uuid4())
        status, result = post(request_id)
        assert status == 409, result
        assert result["data"] == {
            "state": "indeterminate",
            "code": "operation_reconciliation_required",
            "request_id": request_id,
            "retryable": False,
            "write_set": [],
        }
        status, replay = post(request_id)
        assert status == 409, replay
        assert replay["data"]["state"] == "indeterminate"
        assert replay["data"]["result"] is None
        assert len(borrowed) == 2
        assert not models.path.exists()

        unconfirmed = False
        journal = server._operation_journal
        finish = journal.finish_operation

        def lose_journal_reply(request_id: str, **details: object) -> Mapping[str, object]:
            finish(request_id, **details)
            raise RuntimeError("test journal acknowledgement loss")

        with monkeypatch.context() as scoped:
            scoped.setattr(journal, "finish_operation", lose_journal_reply)
            request_id = str(uuid.uuid4())
            assert post(request_id) == (200, confirmed_result)
        assert post(request_id) == (200, confirmed_result)
        assert len(borrowed) == 3

        handler = server.handler_class
        assert handler is not None
        binding = handler._current_panel_auth_binding()
        assert binding is not None
        session_token = cookie.split("=", 1)[1]
        verified = server._panel_auth_manager.verify_session(session_token, binding)
        assert verified is not None
        internal = session.invoke(
            SAVE_CONTRACT, SAVE_OPERATION,
            {**normalized, "_session_id": verified["session_id"]},
        )
        assert internal["action"] == "saved"
        assert models.resolve("daily")["profile"]["parameters"]["max_tokens"] == 2048
        assert len(borrowed) == 3
        assert [request.role for request in reads] == ["model-save"] * 4
        for request in reads:
            with pytest.raises((AuthorityDenied, PermissionError)):
                request.assert_current()


@pytest.mark.parametrize("provider_in_requirements", [False, True])
def test_model_profile_save_http_rejects_authority_and_stale_revision(
    production_server,
    tmp_path: Path,
    provider_in_requirements: bool,
) -> None:
    """Save a selectable model through the signed Defaults edge and real owner."""
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry

    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    registry = ModelRegistry("defaults", user_data_root=tmp_path / "user-data")
    provider_registry = ProviderRegistry(
        "defaults", user_data_root=tmp_path / "user-data"
    )
    provider_registry.save(
        {
            "provider_instance_id": "provider.fixture",
            "adapter_id": "openai-compatible",
            "endpoint": "https://provider.example/v1",
            "enabled": True,
        },
        expected_revision=0,
    )
    payload = {
        "model_profile_id": "daily",
        "model_id": "provider-model",
        "provider_instance_id": "provider.fixture",
        "display_name": "Daily",
        "expected_revision": 0,
        "provider_registry_revision": 1,
    }

    def post(body):
        return _request(
            server,
            "POST",
            _contract("POST", "/api/ai/profiles"),
            body=body,
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )

    for extra in (
        {"profile_id": "other"},
        {"approved": True},
        {"credential_handle": "credential:forged"},
        {"expected_revision": True},
    ):
        status, result, _ = post({**payload, **extra})
        assert status == 400, result
        assert not registry.path.exists()
    status, result, _ = post(payload)
    assert status == 200, result
    assert result["data"] == {
        "registry_revision": 1,
        "count": 1,
        "profiles": [
            {
                "profile_id": "daily",
                "model_id": "provider-model",
                "display_name": "Daily",
                "provider_id": "provider.fixture",
                "route_configured": True,
            }
        ],
    }
    stored = registry.resolve("daily")["profile"]
    assert stored["requirements"] == {}
    assert stored["metadata"] == {"provider_connection_id": "provider.fixture"}
    before = registry.path.read_bytes()
    status, result, _ = post(payload)
    assert status != 200, result
    assert registry.path.read_bytes() == before

    # Repeated creation must preserve fields absent from the selector projection.
    rich = {
        **stored,
        "requirements": {"tool_calling": True},
        "parameters": {"temperature": 0.3},
        "credential_handle": "opaque:model-binding",
        "metadata": {**stored["metadata"], "purpose": "daily coding"},
    }
    if provider_in_requirements:
        rich["metadata"].pop("provider_connection_id")
        rich["requirements"]["preferred_provider_instance_id"] = "provider.fixture"
    registry.save(rich, expected_revision=1)
    before = registry.path.read_bytes()
    status, result, _ = post({**payload, "expected_revision": 2})
    assert status == 200, result
    assert registry.path.read_bytes() == before
    assert result["data"]["registry_revision"] == 2
    assert result["data"]["profiles"][0]["provider_id"] == "provider.fixture"
    assert "opaque:model-binding" not in str(result)
    assert "temperature" not in str(result)

    registry.save({**rich, "enabled": False}, expected_revision=2)
    before = registry.path.read_bytes()
    status, result, _ = post({**payload, "expected_revision": 3})
    assert status != 200, result
    assert registry.path.read_bytes() == before
    assert registry.get("daily")["enabled"] is False


def test_model_search_map_route_and_profile_edges_are_exact() -> None:
    """The picker search route binds to one signed provider identity."""

    frontend = json.loads(MAP_PATH.read_text(encoding="utf-8"))
    routes = {(item["method"], item["path"]): item for item in frontend["routes"]}
    assert routes[("POST", "/api/ai/models/search")] == {
        "method": "POST",
        "path": "/api/ai/models/search",
        "presentation": "broker_result",
        "targets": [
            {
                "contribution_id": "defaults.ui.model-search.read",
                "contract_id": "tobkiri.resource.ui.model-search.v1",
                "operation_id": "tobkiri_ui_settings_pack.model-search",
                "provider_id": "tobkiri.ui.model-search.read",
                "function_id": "tobkiri.ui.model-search.read",
                "allowed_payload_keys": [
                    "query",
                    "connection_id",
                    "type",
                    "model_type",
                    "requires",
                    "speed_tier",
                    "provider_id",
                    "provider",
                    "configured_only",
                    "local_only",
                    "min_knowledge_level",
                    "max_results",
                    "offset",
                ],
            }
        ],
    }

    intent = json.loads(
        (
            RUNTIME_ROOT / "ecosystem/defaultspack/v4/defaults.profile.intent.v1.json"
        ).read_text(encoding="utf-8")
    )
    shell_edges = [
        edge
        for edge in intent["requested_edges"]
        if edge["caller_function_id"] == "shell.tauri.default"
        and edge["target_provider_id"] == "tobkiri.ui.model-search.read"
        and edge["contract_id"] == "tobkiri.resource.ui.model-search.v1"
        and edge["operation_id"] == "tobkiri_ui_settings_pack.model-search"
    ]
    assert len(shell_edges) == 1
    nested_edges = [
        edge
        for edge in intent["requested_edges"]
        if edge["caller_function_id"] == "tobkiri.ui.model-search.read"
        and edge["target_provider_id"]
        == "rumi_model_registry_pack.model-registry.profile"
        and edge["contract_id"] == "tobkiri.resource.ai.model.profile.v1"
        and edge["operation_id"] == "rumi_model_registry_pack.model-profile-resource"
    ]
    assert len(nested_edges) == 1
    catalog_edges = [
        edge
        for edge in intent["requested_edges"]
        if edge["caller_function_id"] == "tobkiri.ui.model-search.read"
        and edge["target_provider_id"]
        == "rumi_model_catalog_pack.model-catalog.bundled"
        and edge["contract_id"] == "tobkiri.resource.ai.model.catalog.v1"
        and edge["operation_id"]
        == "rumi_model_catalog_pack.bundled-model-catalog"
    ]
    assert len(catalog_edges) == 1


def test_model_search_uses_captured_provider_and_nested_profile_edge(
    host_credential_production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Search crosses real HTTP/Broker with registry and catalog owner edges."""
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_model_catalog_pack.runtime import catalog as catalog_module

    live_models = [
        catalog_module._normalize_openrouter_model({
            "id": f"fixture/model-{index:03d}",
            "name": f"Fixture Model {index:03d}",
            "context_length": 8192,
            "architecture": {
                "input_modalities": ["text"],
                "output_modalities": ["text"],
            },
        })
        for index in range(125)
    ]
    assert all(model is not None for model in live_models)
    # Capture loads the verified Catalog source under its digest-based module
    # name. Seed the owner's persisted inventory so that module reads the same
    # fixture without a network request or a patch to an unrelated import.
    now = int(time.time())
    catalog_module._save_openrouter_inventory_cache(
        {
            "version": 1,
            "saved_at": now,
            "expires_at": now + 3600,
            "models": [model for model in live_models if model is not None],
        }
    )
    assert catalog_module._openrouter_inventory_cache_path().is_file()

    def reject_public_inventory_request(*args, **kwargs):
        raise AssertionError("fresh fixture inventory must avoid network")

    monkeypatch.setattr(
        catalog_module.urllib.request,
        "urlopen",
        reject_public_inventory_request,
    )

    registry = ModelRegistry("defaults", user_data_root=tmp_path / "user-data")
    registry.save(
        {
            "model_profile_id": "search-model",
            "display_name": "Searchable fixture",
            "model_id": "fixture-chat-7b",
            "credential_handle": "opaque:test-only",
            "metadata": {"provider_connection_id": "provider.fixture"},
        },
        expected_revision=0,
    )
    server, session, _authority = host_credential_production_server
    observed: list[RequestEnvelope] = []
    original_dispatch = session.broker._dispatch

    def observe_dispatch(backend, envelope, *args, **kwargs):
        observed.append(envelope)
        return original_dispatch(backend, envelope, *args, **kwargs)

    monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)

    route = _contract("POST", "/api/ai/models/search")
    unauthenticated, payload, _ = _request(server, "POST", route, body={})
    assert unauthenticated == 401, payload

    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(body):
        return _request(
            server,
            "POST",
            route,
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )

    status, payload, _ = post({"query": "fixture-chat-7b", "max_results": 30, "offset": 0})
    assert status == 200, payload
    assert len(observed) == 3
    outer, nested, catalog_read = observed
    assert outer.operation_id == "tobkiri_ui_settings_pack.model-search"
    assert outer.context.profile_id == "defaults"
    assert nested.operation_id == "rumi_model_registry_pack.model-profile-resource"
    assert nested.context.profile_id == "defaults"
    assert catalog_read.operation_id == "rumi_model_catalog_pack.bundled-model-catalog"
    assert catalog_read.context.profile_id == "defaults"
    assert (
        nested.cancellation_requested is outer.cancellation_requested
        and nested.deadline_monotonic <= outer.deadline_monotonic
    )
    assert (
        catalog_read.cancellation_requested is outer.cancellation_requested
        and catalog_read.deadline_monotonic <= outer.deadline_monotonic
    )
    data = payload["data"]
    models = data["models"]
    assert [item["profile_id"] for item in models] == ["search-model"]
    assert models[0]["model_id"] == "fixture-chat-7b"
    assert models[0]["provider_id"] == "provider.fixture"
    assert models[0]["configured"] is True
    assert "opaque:test-only" not in json.dumps(payload)
    assert data["filters_applied"]["query"] == "fixture-chat-7b"
    assert data["filters_applied"]["offset"] == 0

    status, payload, _ = post({"query": "fixture-chat-7b", "max_results": 1, "offset": 1})
    assert status == 200, payload
    assert payload["data"]["models"] == []
    assert payload["data"]["filters_applied"]["offset"] == 1

    observed.clear()
    status, payload, _ = post({"query": "does-not-match-anything"})
    assert status == 200, payload
    assert payload["data"]["models"] == []

    status, payload, _ = post({"provider_id": "provider.fixture"})
    assert status == 200, payload
    assert [item["profile_id"] for item in payload["data"]["models"]] == [
        "search-model"
    ]

    status, payload, _ = post({"provider_id": "provider.other"})
    assert status == 200, payload
    assert payload["data"]["models"] == []

    # The catalog owner's records carry a qualified `model_id`, but no `id`.
    # An unsaved, non-OpenRouter bundled chat model must survive projection.
    status, payload, _ = post({
        "provider_id": "cerebras", "query": "gpt-oss-120b",
    })
    assert status == 200, payload
    bundled = [
        model for model in payload["data"]["models"]
        if model["profile_id"] == "cerebras/gpt-oss-120b"
    ]
    assert len(bundled) == 1
    assert bundled[0]["model_id"] == "gpt-oss-120b"
    assert bundled[0]["provider_id"] == "cerebras"
    assert bundled[0]["max_context"] > 0

    status, payload, _ = post({
        "provider_id": "openai", "model_type": "embedding",
        "query": "text-embedding-3-large",
    })
    assert status == 200, payload
    embeddings = [
        model for model in payload["data"]["models"]
        if model["profile_id"] == "openai/text-embedding-3-large"
    ]
    assert len(embeddings) == 1
    assert embeddings[0]["type"] == "embedding"

    selected_ids: list[str] = []
    for offset, expected_count in ((0, 50), (50, 50), (100, 25)):
        status, payload, _ = post({
            "provider_id": "openrouter", "query": "fixture/model",
            "max_results": 50, "offset": offset,
        })
        assert status == 200, payload
        data = payload["data"]
        assert data["total"] == 125
        assert len(data["models"]) == expected_count
        assert all(item["max_context"] == 8192 for item in data["models"])
        assert data["has_more"] is (offset + expected_count < 125)
        selected_ids.extend(item["profile_id"] for item in data["models"])
    assert len(selected_ids) == len(set(selected_ids)) == 125
    assert set(selected_ids) == {
        f"openrouter/fixture/model-{index:03d}" for index in range(125)
    }

    # The connection selector is data, not client-supplied Profile authority.
    # Resolve its namespace through the real, captured Provider owner.
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry

    providers = ProviderRegistry("defaults", user_data_root=tmp_path / "user-data")
    connection = {
        "provider_instance_id": "connection/work",
        "adapter_id": "openai-compatible",
        "display_name": "Synthetic connection",
        "endpoint": "https://openrouter.ai/api/v1",
        "credential_handle": "opaque:connection-test-only",
        "metadata": {"catalog_provider_id": "openrouter"},
    }
    providers.save(connection, expected_revision=0)
    providers.save({
        **connection, "provider_instance_id": "connection/disabled", "enabled": False,
    }, expected_revision=1)
    ProviderRegistry("other", user_data_root=tmp_path / "user-data").save({
        **connection, "provider_instance_id": "connection/foreign",
    }, expected_revision=0)

    observed.clear()
    status, payload, _ = post({
        "connection_id": "connection/work", "query": "fixture/model-000",
    })
    assert status == 200, payload
    assert payload["data"]["filters_applied"]["connection_id"] == "connection/work"
    assert payload["data"]["filters_applied"]["provider_id"] == "openrouter"
    assert len(payload["data"]["models"]) == 1
    assert payload["data"]["models"][0]["model_id"] == "fixture/model-000"
    assert payload["data"]["models"][0]["connection_id"] == "connection/work"
    assert payload["data"]["models"][0]["provider_id"] == "openrouter"
    assert payload["data"]["models"][0]["provenance"] == "provider_public_catalog"
    assert payload["data"]["models"][0]["reachability"] == "unverified"
    expected_operations = [
        (
            "tobkiri.resource.ui.model-search.v1",
            "tobkiri_ui_settings_pack.model-search",
        ),
        (
            "tobkiri.resource.ai.provider.registry.v1",
            "rumi_provider_registry_pack.provider-registry-resource",
        ),
        (
            "tobkiri.resource.ai.model.profile.v1",
            "rumi_model_registry_pack.model-profile-resource",
        ),
        (
            "tobkiri.resource.ai.model.catalog.v1",
            "rumi_model_catalog_pack.bundled-model-catalog",
        ),
    ]
    assert [
        (envelope.contract_id, envelope.operation_id) for envelope in observed
    ] == expected_operations
    assert all(envelope.context.profile_id == "defaults" for envelope in observed)
    assert not any("credential" in envelope.contract_id for envelope in observed)
    assert "opaque:" not in json.dumps(payload)

    for filters in (
        {"connection_id": "connection/disabled"},
        {"connection_id": "connection/foreign"},
        {"connection_id": "connection/missing"},
        {"connection_id": "connection/work", "provider_id": "anthropic"},
    ):
        observed.clear()
        status, payload, _ = post(filters)
        assert status != 200 and payload["success"] is False, (filters, payload)
        assert [
            (envelope.contract_id, envelope.operation_id) for envelope in observed
        ] == expected_operations[:2], (filters, payload)
        assert all(
            envelope.context.profile_id == "defaults" for envelope in observed
        ), filters
        assert not any(
            envelope.operation_id == "rumi_model_catalog_pack.bundled-model-catalog"
            for envelope in observed
        )


def test_connection_model_search_http_dispatches_bound_catalog_request(
    host_credential_production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """HTTP admits connection_id and returns only Host-bound catalog results."""
    from ecosystem.rumi_model_catalog_pack.runtime import catalog as catalog_module
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry

    now = int(time.time())
    public_model = catalog_module._normalize_openrouter_model({
        "id": "fixture/model-001",
        "name": "Fixture OpenRouter Model",
        "context_length": 8192,
        "architecture": {
            "input_modalities": ["text"],
            "output_modalities": ["text"],
        },
    })
    assert public_model is not None
    catalog_module._save_openrouter_inventory_cache({
        "version": 1,
        "saved_at": now,
        "expires_at": now + 3600,
        "models": [public_model],
    })

    def reject_public_inventory_request(*args, **kwargs):
        raise AssertionError("synthetic model inventory must avoid network")

    monkeypatch.setattr(
        catalog_module.urllib.request, "urlopen", reject_public_inventory_request,
    )

    root = tmp_path / "user-data"
    provider_registry = ProviderRegistry("defaults", user_data_root=root)
    provider_registry.save({
        "provider_instance_id": "provider.fixture",
        "adapter_id": "openai-compatible",
        "endpoint": "https://fixture.invalid/v1",
        "enabled": True,
        "metadata": {"catalog_provider_id": "openrouter"},
    }, expected_revision=0)
    model_registry = ModelRegistry("defaults", user_data_root=root)
    model_registry.save({
        "model_profile_id": "saved-fixture-route",
        "display_name": "Saved fixture route",
        "model_id": "fixture/model-001",
        "metadata": {"provider_connection_id": "provider.fixture"},
    }, expected_revision=0)

    server, session, _authority = host_credential_production_server
    observed: list[RequestEnvelope] = []
    original_dispatch = session.broker._dispatch

    def observe_dispatch(backend, envelope, *args, **kwargs):
        observed.append(envelope)
        return original_dispatch(backend, envelope, *args, **kwargs)

    monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
    cookie, csrf, origin = _authenticate(server)
    status, payload, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/ai/models/search"),
        body={
            "query": "fixture/model-001",
            "provider_id": "openrouter",
            "connection_id": "provider.fixture",
            "max_results": 20,
        },
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )

    assert status == 200, payload
    assert [envelope.operation_id for envelope in observed] == [
        "tobkiri_ui_settings_pack.model-search",
        "rumi_provider_registry_pack.provider-registry-resource",
        "rumi_model_registry_pack.model-profile-resource",
        "rumi_model_catalog_pack.bundled-model-catalog",
    ]
    data = payload["data"]
    assert data["filters_applied"]["connection_id"] == "provider.fixture"
    assert data["filters_applied"]["provider_id"] == "openrouter"
    by_profile = {item["profile_id"]: item for item in data["models"]}
    assert set(by_profile) == {
        "openrouter/fixture/model-001",
        "saved-fixture-route",
    }
    for item in by_profile.values():
        assert item["connection_id"] == "provider.fixture"
        assert item["provider_id"] == "openrouter"
        assert item["provenance"] == "provider_public_catalog"
        assert item["reachability"] == "unverified"
    assert by_profile["saved-fixture-route"]["route_configured"] is True


def test_model_search_projects_float_metadata_into_canonical_json(
    host_credential_production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Catalog float metadata must survive durable canonical JSON journaling.

    Provider catalog entries legitimately carry floating point request
    defaults (for example ``temperature``); the durable operation journal
    digests the provider result as canonical JSON, which admits no floats, so
    the composition delegate projects them deterministically before the
    brokered result is journaled.
    """
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_model_catalog_pack.runtime import catalog as catalog_module

    # This regression tests local metadata projection, not live inventory.
    # Capture imports the owner by digest, so seed its persisted fixture rather
    # than patching an unrelated module's private cache or touching the network.
    model = catalog_module._normalize_openrouter_model({
        "id": "fixture/unrelated-model", "name": "Unrelated inventory fixture",
        "context_length": 8192,
        "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
    })
    assert model is not None
    now = int(time.time())
    catalog_module._save_openrouter_inventory_cache({
        "version": 1, "saved_at": now, "expires_at": now + 3600,
        "models": [model],
    })
    public_requests = []

    def reject_public_inventory_request(*args, **kwargs):
        public_requests.append(args)
        raise AssertionError("local metadata regression must not access public inventory")

    monkeypatch.setattr(catalog_module.urllib.request, "urlopen", reject_public_inventory_request)

    registry = ModelRegistry("defaults", user_data_root=tmp_path / "user-data")
    registry.save(
        {
            "model_profile_id": "float-search-model",
            "display_name": "Float defaults fixture",
            "model_id": "fixture-float-7b",
            "credential_handle": "opaque:test-only",
            "metadata": {
                "provider_connection_id": "provider.fixture",
                "request_defaults": {
                    "temperature": 0.2,
                    "top_p": 0.95,
                    "attempts": 2.0,
                },
            },
        },
        expected_revision=0,
    )
    server, _session, _authority = host_credential_production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    status, payload, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/ai/models/search"),
        body={"query": "fixture-float", "max_results": 50},
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, payload
    models = payload["data"]["models"]
    assert [item["profile_id"] for item in models] == ["float-search-model"]
    # Non-integral floats project to exact decimal strings and integral floats
    # to integers so the journaled result stays canonical.
    assert models[0]["metadata"]["request_defaults"] == {
        "temperature": "0.2",
        "top_p": "0.95",
        "attempts": 2,
    }

    assert public_requests == []


def test_model_search_rejects_unauthorized_and_malformed_payloads(
    host_credential_production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Client identity, unknown fields, and malformed filters never dispatch."""

    server, session, _authority = host_credential_production_server
    observed: list[RequestEnvelope] = []
    original_dispatch = session.broker._dispatch

    def observe_dispatch(backend, envelope, *args, **kwargs):
        observed.append(envelope)
        return original_dispatch(backend, envelope, *args, **kwargs)

    monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)

    route = _contract("POST", "/api/ai/models/search")
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(body):
        return _request(
            server,
            "POST",
            route,
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )

    # Fields outside the route's admitted filter set are rejected before any
    # dispatch; a client can never supply the captured Profile identity,
    # approval flags, credential material, or settings-owner data.
    for body in (
        {"profile_id": "other"},
        {"profile_id": "other", "query": "fixture"},
        {"approved": True},
        {"credential_handle": "credential:forged"},
        {"settings_owner": {"path": "/tmp/x"}},
        {"query": "fixture", "ui_operator": {}},
    ):
        status, payload, _ = post(body)
        assert status == 400, (body, payload)
        assert payload["data"]["code"] == "invalid_contract_payload"

    # Admitted fields with values outside the operation schema are rejected
    # by Broker-side validation before any Provider dispatch.
    for body in (
        {"query": 42},
        {"connection_id": 42},
        {"type": {"kind": "chat"}},
        {"requires": ["vision"]},
        {"requires": {"vision": "yes"}},
        {"configured_only": "yes"},
        {"local_only": 1},
        {"min_knowledge_level": -1},
        {"min_knowledge_level": "high"},
        {"max_results": 0},
        {"max_results": 1001},
        {"max_results": "many"},
        {"offset": -1},
        {"offset": 10001},
        {"offset": "one"},
        {"speed_tier": 3},
    ):
        status, payload, _ = post(body)
        assert status in {400, 403, 503}, (body, payload)
        assert payload["success"] is False

    assert observed == []


def test_model_search_controller_fails_closed_on_invalid_composition() -> None:
    """The Host port denies a delegate which returns an unbounded result."""
    from tobkiri_host.model_search import ModelSearchController
    from tobkiri_host.ports import ModelSearchCommand

    controller = ModelSearchController(
        search_models=lambda _filters, _profiles, _catalog, _settings: {
            "unexpected": True
        }
    )
    command = ModelSearchCommand(
        context=None,  # type: ignore[arg-type]
        profile_id="defaults",
        filters={},
        profiles=(),
        catalog_models=(),
        runtime_settings={},
    )
    with pytest.raises(PermissionError, match="model search is unavailable"):
        controller.search_models(command)


def test_external_session_cannot_borrow_a_provider_only_edge(production_server) -> None:
    """A unique nested edge is not an implicit Shell capability."""
    from core_runtime.authority.v4 import AuthorityDenied

    _server, session, _authority = production_server
    with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
        session.context_for(
            "tobkiri.service.ai.generate.v1",
            "rumi_ai_gateway_pack.ai-gateway.generate",
            "external-panel-session",
        )


def test_external_session_cannot_borrow_preferences_write_edge(
    settings_vertical_server,
    tmp_path: Path,
) -> None:
    _server, session, _authority = settings_vertical_server
    contract_id = "tobkiri.action.ui.preferences.v1"
    operation_id = "tobkiri_ui_settings_pack.preferences-write"
    context = session.context_for(contract_id, operation_id, "settings-shell-session")
    scope = session.effect_scope_for(contract_id, operation_id, {}, context)
    provider = session.provider_metadata(contract_id)[0]
    different_caller = replace(
        context,
        caller_principal=OpaqueAuthorityRef(str(provider["principal_id"])),
    )
    frame = InvocationFrame(
        contract_id=contract_id,
        version_range=None,
        operation_id=operation_id,
        payload={
            "profile_id": "defaults",
            "changes": {"general": {"language": "ja"}},
            "expected_revision": 0,
        },
    )

    with pytest.raises(AuthorizationError, match="static authorization failed"):
        session.broker.invoke(frame, different_caller, effect_scope=scope)
    assert not (
        tmp_path / "user-data/defaultspack/shared/frontend_settings.json"
    ).exists()


def test_command_protocol_paths_are_inert_in_captured_production_http(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Unpublished Command Protocol aliases cannot reach any mutable boundary."""

    server, session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    audit_count = len(authority.audit_events())
    journal = server._operation_journal
    assert journal is not None
    settings_path = (
        Path(os.environ["RUMI_USER_DATA"]) / "defaultspack" / "shared" / "frontend_settings.json"
    )
    event_store_path = settings_path.with_name("command_invocation_events.sqlite3")
    offline_queue_path = settings_path.with_name("command_offline_queue.sqlite3")
    state_paths = (
        journal.path,
        event_store_path,
        offline_queue_path,
        settings_path,
    )
    state_before = {path: file_snapshot(path) for path in state_paths}
    assert state_before[journal.path] is None
    assert state_before[event_store_path] is None
    assert state_before[offline_queue_path] is None

    broker_invocations: list[str] = []
    broker_submissions: list[str] = []
    journal_writes: list[str] = []

    def unexpected_broker_invocation(*_args, **_kwargs) -> dict[str, object]:
        broker_invocations.append("invoke")
        return {"state": "error", "code": "TEST_BROKER_BLOCKED"}

    def unexpected_broker_submission(*_args, **_kwargs):
        broker_submissions.append("submit")
        raise AssertionError("Command Protocol reached Broker submission")

    monkeypatch.setattr(session.broker, "invoke", unexpected_broker_invocation)
    monkeypatch.setattr(
        session.broker._executor,
        "submit",
        unexpected_broker_submission,
    )

    for method_name in ("renew_session", "begin_operation", "finish_operation"):
        monkeypatch.setattr(
            journal,
            method_name,
            lambda *_args, _name=method_name, **_kwargs: journal_writes.append(_name),
        )

    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    for method, path, body in COMMAND_PROTOCOL_HTTP_CASES:
        if method == "POST" and path in {
            "/api/command-protocol/v1/invoke",
            "/api/command-protocol/v1/states/query",
            "/api/command-protocol/v1/datasources/query",
        }:
            # Exact canonical command routes are covered separately.
            continue
        status, payload, _ = _request(
            server,
            method,
            path,
            body=body,
            headers={
                **headers,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 404, (path, payload)
        assert payload["success"] is False
        assert payload["error"] == "Not found"

    assert broker_invocations == []
    assert broker_submissions == []
    assert journal_writes == []
    assert {path: file_snapshot(path) for path in state_paths} == state_before
    assert file_snapshot(journal.path) is None
    assert file_snapshot(event_store_path) is None
    assert file_snapshot(offline_queue_path) is None
    assert len(authority.audit_events()) == audit_count
    assert session.broker._executor._work_queue.empty()


def test_help_command_invokes_the_exact_owner_and_replays_durably(
    production_server,
) -> None:
    """Only canonical /help reaches the ordinary command Function."""

    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    invocation_id = f"help-{uuid.uuid4()}"
    request = {
        "command_ref": "defaultspack:help",
        "args": {},
        "invocation_id": invocation_id,
        "mode": "chat",
    }
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    status, first, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/command-protocol/v1/invoke"),
        body=request,
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, first
    assert first["data"]["operation_id"] == invocation_id
    assert first["data"]["status"] == "succeeded"
    assert first["data"]["legacy_result"]["action"] == "open_command_help"
    assert first["data"]["legacy_result"]["requires_approval"] is False

    status, replay, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/command-protocol/v1/invoke"),
        body=request,
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, replay
    assert replay["data"] == first["data"]

    rejected = {**request, "command_ref": "defaultspack:terminal"}
    status, payload, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/command-protocol/v1/invoke"),
        body=rejected,
        headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 503, payload
    assert payload["error"] == "The runtime operation is unavailable"


def test_command_state_and_datasource_queries_reach_exact_canonical_owners(
    production_server,
) -> None:
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    status, state_result, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/command-protocol/v1/states/query"),
        body={"state_refs": ["defaultspack:models.strategy_reference"]},
        headers=headers,
    )
    assert status == 200, state_result
    assert state_result["data"]["states"][0]["state_ref"] == (
        "defaultspack:models.strategy_reference"
    )
    assert state_result["data"]["states"][0]["freshness"] == "authoritative"

    for datasource_ref in ("tobkiri:model_catalog", "tobkiri:provider_catalog"):
        status, datasource_result, _ = _request(
            server,
            "POST",
            _contract("POST", "/api/command-protocol/v1/datasources/query"),
            body={"datasource_ref": datasource_ref},
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, datasource_result
        assert datasource_result["data"]["status"] == "succeeded"
        assert datasource_result["data"]["datasource_ref"] == datasource_ref
        assert datasource_result["data"]["revision"]


def test_search_and_commands_borrow_their_own_projected_provider_reads(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Preserve search and datasource results with their separate Registry grants."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied, LeaseState
    from ecosystem.rumi_model_catalog_pack.runtime import catalog as catalog_module
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.process import (
        _provider_connection_snapshot,
    )
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.credential_store import host_credential_store_factory

    root = tmp_path / "user-data"
    providers = ProviderRegistry("defaults", user_data_root=root)
    observed: list[RequestEnvelope] = []
    reads: list[ipc.NativeProviderSnapshotRequest] = []
    parent_operations = {
        "model-search": "tobkiri_ui_settings_pack.model-search",
        "command-datasource": "command.datasource.query",
    }
    compatibility = False

    def native_snapshot(request: ipc.NativeProviderSnapshotRequest) -> Mapping[str, object]:
        owner = observed[-1]
        assert owner.operation_id == "rumi_provider_registry_pack.provider-registry-resource"
        parent, = [
            item for item in observed[:-1]
            if item.operation_id in parent_operations.values()
        ]
        assert parent.operation_id == parent_operations[request.role]
        assert request.context is owner.context
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.deadline_monotonic == owner.deadline_monotonic
        assert owner.deadline_monotonic <= parent.deadline_monotonic
        assert owner.context.caller_principal == parent.target_principal
        assert owner.lease.token != parent.lease.token
        assert owner.resource_reservation_id is not None
        assert owner.resource_reservation_id != parent.resource_reservation_id
        for envelope in (owner, parent):
            _, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
            assert state is LeaseState.DISPATCHED
        request.assert_current()
        reads.append(request)
        if compatibility:
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        return _provider_connection_snapshot(providers.snapshot())

    native_snapshot.supports_query = True
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_provider_snapshot_reader", lambda: native_snapshot,
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, credential_store_factory=host_credential_store_factory,
    ) as (server, session, authority):
        providers.save({
            "provider_instance_id": "provider.fixture",
            "display_name": "Fixture connection",
            "adapter_id": "openai-compatible", "endpoint": "https://fixture.invalid/v1",
            "credential_handle": "opaque:query-projection-fixture", "enabled": True,
            "metadata": {"catalog_provider_id": "openrouter"},
        }, expected_revision=0)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "fixture-route", "display_name": "Fixture route",
            "model_id": "fixture/model-001",
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        public_model = catalog_module._normalize_openrouter_model({
            "id": "fixture/model-001", "name": "Fixture public model",
            "context_length": 8192,
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
        })
        assert public_model is not None
        now = int(time.time())
        catalog_module._save_openrouter_inventory_cache({
            "version": 1, "saved_at": now, "expires_at": now + 3600,
            "models": [public_model],
        })

        def unexpected_network(*_args, **_kwargs):
            raise AssertionError("signed query fixtures use cached public inventory")

        monkeypatch.setattr(catalog_module.urllib.request, "urlopen", unexpected_network)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            observed.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        search = _contract("POST", "/api/ai/models/search")
        datasource = _contract("POST", "/api/command-protocol/v1/datasources/query")
        for path in (search, datasource):
            status, _, _ = _request(server, "POST", path, body={})
            assert status == 401 and not reads
        cookie, csrf, origin = _authenticate(server)

        def post(path: str, body: Mapping[str, object]) -> dict[str, object]:
            observed.clear()
            status, result, _ = _request(server, "POST", path, body=body, headers={
                "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            })
            assert status == 200, result
            return result["data"]

        cases = [
            ("model-search", search,
             {"connection_id": "provider.fixture", "query": "fixture/model-001"},
             "models", "fixture-route"),
            ("command-datasource", datasource, {"datasource_ref": "tobkiri:model_catalog"},
             "items", "fixture-route"),
            ("command-datasource", datasource, {"datasource_ref": "tobkiri:provider_catalog"},
             "items", "provider.fixture"),
        ]
        for role, path, body, rows, expected in cases:
            reads.clear()
            compatibility = False
            native = post(path, body)
            identifier = "profile_id" if rows == "models" else "value"
            assert any(row[identifier] == expected for row in native[rows]), native
            assert "opaque:query-projection-fixture" not in json.dumps(native)
            assert "https://fixture.invalid" not in json.dumps(native)
            compatibility = True
            assert post(path, body) == native
            assert [request.role for request in reads] == [role, role]
            for request in reads:
                with pytest.raises((AuthorityDenied, PermissionError)):
                    request.assert_current()

        reads.clear()
        post(search, {"query": "fixture/model-001"})
        assert not reads


def _exercise_provider_configuration_http(
    production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *, audio: bool = False,
) -> None:
    """HTTP/Broker/approval/credential and registry owners; no network or real key."""
    from core_runtime.authority.ui_operator import sign_ui_operator
    from tobkiri_host.runtime import V4DispatchSession
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry

    server, _session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(path: str, body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
        status, result, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, result

    root = tmp_path / "user-data"
    registry = ProviderRegistry("defaults", user_data_root=root)
    secret = "fixture-secret-provider-configuration"
    from core_runtime.host_provider_backend_v4 import ExactHostProviderBackendV4

    provider_owners = []
    original_host_invoke = ExactHostProviderBackendV4.invoke

    def observe_owner(self, envelope):
        if envelope.operation_id in {
            "rumi_provider_registry_pack.provider-configure-prepare",
            "rumi_provider_registry_pack.provider-configure",
        }:
            invocation = self._invocation_context(envelope)
            provider_owners.append(
                (
                    envelope.operation_id,
                    invocation.presentation_owner_principal_id,
                    invocation.presentation_owner_session_id,
                    envelope.context.caller_principal.value,
                )
            )
        return original_host_invoke(self, envelope)

    monkeypatch.setattr(ExactHostProviderBackendV4, "invoke", observe_owner)
    failures = []
    original_invoke = V4DispatchSession.invoke

    def observed_invoke(self, contract_id, operation_id, payload, **kwargs):
        try:
            return original_invoke(self, contract_id, operation_id, payload, **kwargs)
        except Exception as error:
            chain = []
            current = error
            while current is not None:
                chain.append(f"{type(current).__name__}: {current}")
                current = current.__cause__
            failures.append((operation_id, chain))
            raise

    monkeypatch.setattr(V4DispatchSession, "invoke", observed_invoke)
    request = {
        "phase": "prepare",
        "effect_kind": "provider_configure",
        "correlation_id": str(uuid.uuid4()),
        "request": {
            "connection_name": "fixture",
            "protocol": "openai-compatible",
            "endpoint": "https://provider.example/v1",
            "key_value": secret,
        },
    }
    if audio:
        request["request"]["capabilities"] = ["ai.generate", "ai.stream", "ai.audio.transcribe", "ai.audio.speech"]
    path = "/api/ai/provider-key"

    # A separately denied secret-use request never stores either configuration
    # or credential material, and its redacted approval view never echoes the
    # secret.  The later allow-once request has a different correlation/effect.
    denied_request = {
        **request,
        "correlation_id": str(uuid.uuid4()),
        "request": {
            **request["request"],
            "connection_name": "fixture-denied",
        },
    }
    status, denied_pending = post(path, denied_request)
    assert status == 200, denied_pending
    denied_effect = denied_pending["data"]
    assert denied_effect["state"] == "approval_pending"
    assert secret not in json.dumps(denied_pending)
    denied_approval_id = str(denied_effect["approval_request_id"])
    status, denied_detail = post(
        "/api/interactive-approval/v1/get",
        {"request_id": denied_approval_id},
    )
    assert status == 200, denied_detail
    assert secret not in json.dumps(denied_detail)
    status, denied = post(
        "/api/interactive-approval/v1/deny",
        {
            "request_id": denied_approval_id,
            "ui_operator": sign_ui_operator(
                denied_approval_id,
                nonce="provider-configuration-denial",
                decision="deny",
                request_snapshot_digest=denied_detail["data"][
                    "request_snapshot_digest"
                ],
                typed_confirmation_digest=None,
            ),
        },
    )
    assert status == 200, denied
    assert denied["data"]["state"] == "denied"
    status, denied_result = post(
        path,
        {"phase": "resume", "effect_id": denied_effect["effect_id"]},
    )
    assert status == 200, denied_result
    assert denied_result["data"]["state"] == "cancelled"
    assert secret not in json.dumps(denied_result)
    assert not registry.path.exists()
    assert not (root / "credentials/material-store/credentials.store.json").exists()

    status, rejected = post(path, {**request, "effect_kind": "shell_execute"})
    assert status == 400, rejected
    assert not registry.path.exists()
    status, prepared = post(path, request)
    assert status == 200, "\n".join(
        f"{operation}: {' -> '.join(chain)}" for operation, chain in failures
    ) or str(prepared)
    effect = prepared["data"]
    assert effect["state"] == "approval_pending"
    assert secret not in json.dumps(prepared)
    assert not registry.path.exists()
    assert not (root / "credentials/material-store/credentials.store.json").exists()
    lookup = {
        "phase": "lookup",
        "effect_kind": "provider_configure",
        "correlation_id": request["correlation_id"],
    }
    for _ in range(2):
        status, receipt = post(path, lookup)
        assert status == 200, receipt
        assert receipt["data"] == effect
        assert secret not in json.dumps(receipt)
    assert not registry.path.exists()
    assert not (root / "credentials/material-store/credentials.store.json").exists()
    status, missing = post(path, {**lookup, "correlation_id": str(uuid.uuid4())})
    assert status != 200, missing
    status, invalid = post(path, {**lookup, "request": request["request"]})
    assert status == 400, invalid
    other_cookie, other_csrf, other_origin = _authenticate(server)
    status, foreign, _ = _request(
        server,
        "POST",
        _contract("POST", path),
        body=lookup,
        headers={
            "Cookie": other_cookie,
            "Origin": other_origin,
            "X-Rumi-CSRF": other_csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status != 200, foreign
    assert effect["effect_id"] not in json.dumps(foreign)
    status, denied = post(path, {"phase": "resume", "effect_id": effect["effect_id"]})
    assert status != 200 or denied["data"]["state"] != "succeeded"
    assert not registry.path.exists()
    approval_id = effect["approval_request_id"]
    status, approval = post("/api/interactive-approval/v1/get", {"request_id": approval_id})
    assert status == 200, approval
    data = approval["data"]
    rendered_approval = json.dumps(data)
    assert "Endpoint: https://provider.example/v1" in rendered_approval
    assert "Generation requests over credential lifetime" not in rendered_approval
    if audio:
        assert "ai.audio.transcribe" in rendered_approval
        assert "ai.audio.speech" in rendered_approval
    status, approved = post(
        "/api/interactive-approval/v1/approve",
        {
            "request_id": approval_id,
            "confirmation_text": "EXECUTE",
            "ui_operator": sign_ui_operator(
                approval_id,
                nonce="provider-configuration-approval",
                decision="approve",
                request_snapshot_digest=data["request_snapshot_digest"],
                typed_confirmation_digest=data["typed_confirmation_digest"],
            ),
        },
    )
    assert status == 200, approved
    for _ in range(2):
        result = _resume_until_terminal(
            post, path, {"phase": "resume", "effect_id": effect["effect_id"]},
        )
        assert result["data"]["state"] == "succeeded", result
        assert secret not in json.dumps(result)
        snapshot = registry.snapshot()
        assert snapshot["revision"] == 1
        (provider,) = snapshot["providers"]
        assert provider["provider_instance_id"] == "provider.fixture"
        assert provider["endpoint"] == "https://provider.example/v1"
        assert provider["credential_handle"].startswith("credential:")
    assert secret not in registry.path.read_text()
    stored = root / "credentials/material-store/credentials.store.json"
    assert secret not in stored.read_text()
    credentials = json.loads(stored.read_text())["credentials"]
    (credential,) = credentials.values()
    expected_scopes = {"ai.generate", "ai.stream"}
    if audio:
        expected_scopes.update({"ai.audio.transcribe", "ai.audio.speech"})
    assert set(credential["scopes"]) == expected_scopes
    assert "required_generation_budget" not in credential
    assert not (root / "credentials/generation-budget-witness.sqlite3").exists()
    assert secret not in json.dumps(authority.audit_events(), default=str)
    assert len(provider_owners) == 3
    assert len({item[1:3] for item in provider_owners}) == 1
    # The originating UI owner survives the approved coordinator resume.
    assert provider_owners[-1][1] != provider_owners[-1][3]


def test_provider_configuration_http_requires_approval_and_saves_once(
    production_server, tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _exercise_provider_configuration_http(
        production_server, tmp_path, monkeypatch,
    )


def test_audio_provider_configuration_http_preserves_explicit_approval_and_exact_scopes(
    production_server, tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    _exercise_provider_configuration_http(
        production_server, tmp_path, monkeypatch, audio=True,
    )


@pytest.mark.parametrize(
    ("openrouter_only", "launcher_mode"),
    [
        (False, "available"),
        (False, "inapplicable"),
        (False, "oversized-registry"),
        (False, "unfunded"),
        (False, "revoked-before-save"),
        (False, "retired-publication"),
        (True, None),
    ],
)
def test_keyless_provider_http_borrows_live_prepare_and_retains_approved_save(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, openrouter_only: bool,
    launcher_mode: str | None,
) -> None:
    """The signed prepare and approved save borrow only their own live leases."""
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime import native_provider_prepare_ipc
    from core_runtime.native_generation_budget import (
        owner_isolated_generation_budget_template,
    )
    from core_runtime.provider_prepare_native_v4 import (
        MINIMUM_PREPARE_MEMORY,
        NativeProviderPrepareBorrow,
        NativeProviderPreparePlanner,
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.admission import DurableResourceLedger, ResourceAmount, ResourceReservation
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.errors import ResourceExhaustedError
    from tobkiri_protocol.canonical import canonical_digest

    template = owner_isolated_generation_budget_template() if openrouter_only else None
    root = tmp_path / "user-data"
    connection = {
        "connection_name": "fixture-local",
        "protocol": "local-openai-compatible",
        "endpoint": "http://127.0.0.1:11434/v1/",
        "key_value": "",
        "capabilities": ["ai.stream", "ai.generate"],
    }
    borrowed: list[NativeProviderPrepareBorrow] = []
    oversized_observations: list[bool] = []
    rejected_native_amounts: list[int] = []
    revocations: list[str] = []
    fixture_registry_limit = 1024 * 1024
    if launcher_mode == "unfunded":
        reserve = DurableResourceLedger.reserve

        def reserve_with_legacy_capacity(
            ledger: DurableResourceLedger, profile_id: str, amount: ResourceAmount,
            *, detached: bool = False,
        ) -> ResourceReservation:
            if amount.memory_bytes >= MINIMUM_PREPARE_MEMORY:
                rejected_native_amounts.append(amount.memory_bytes)
                raise ResourceExhaustedError("test Profile resource ceiling")
            return reserve(ledger, profile_id, amount, detached=detached)

        monkeypatch.setattr(DurableResourceLedger, "reserve", reserve_with_legacy_capacity)

    def plan(borrow: NativeProviderPrepareBorrow) -> Mapping[str, object]:
        borrow.assert_current()
        assert dict(borrow.request) == {
            "connection_name": "fixture-local",
            "endpoint": "http://127.0.0.1:11434/v1/",
            "capabilities": ("ai.stream", "ai.generate"),
        }
        assert borrow.context.profile_id == "defaults"
        assert borrow.resources.memory_bytes >= MINIMUM_PREPARE_MEMORY
        if launcher_mode is not None:
            assert borrow.runtime_instance == server._native_provider_prepare_instance
            assert len(borrow.runtime_instance) == 32
        borrowed.append(borrow)
        if launcher_mode == "inapplicable":
            raise native_provider_prepare_ipc.NativeProviderPrepareUnavailable()
        frozen = borrow.frozen_plan
        count = 3 if frozen is not None else 2
        observations = []
        for _ in range(count):
            borrow.assert_current()
            with registry.path.open("rb") as stream:
                borrow.assert_current()
                raw = stream.read(fixture_registry_limit + 1)
            borrow.assert_current()
            if len(raw) > fixture_registry_limit:
                oversized_observations.append(frozen is not None)
                raise NativeProviderRegistryRequiresLegacyRead()
            observations.append(json.loads(raw))
        assert [document["revision"] for document in observations] == [1] * count
        assert all(document == observations[0] for document in observations)
        if frozen is not None:
            assert frozen["request_digest"] == canonical_digest(connection)
            assert frozen["expected_revision"] == 1
            if launcher_mode == "retired-publication":
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = "0" * 32

            class FixturePublisher(ProviderRegistry):
                def _write(self, state: Mapping[str, Any]) -> None:
                    borrow.assert_current()
                    super()._write(state)

            FixturePublisher("defaults", user_data_root=root).save(
                {
                    "provider_instance_id": "provider.fixture-local",
                    "adapter_id": "local-openai-compatible",
                    "endpoint": "http://127.0.0.1:11434/v1",
                    "credential_handle": None,
                },
                expected_revision=1,
            )
            return {"configured": True, "provider_instance_id": "provider.fixture-local"}
        return {
            "profile_id": "defaults",
            "provider_instance_id": "provider.fixture-local",
            "adapter_id": "local-openai-compatible",
            "endpoint": "http://127.0.0.1:11434/v1",
            "expected_revision": 1,
            "request_digest": canonical_digest(connection),
            "credential_scopes": ["ai.generate", "ai.stream"],
        }

    planner = NativeProviderPreparePlanner(MINIMUM_PREPARE_MEMORY, plan)
    if launcher_mode is not None:
        _publish_native_runtime_fixture(monkeypatch)
        monkeypatch.setattr(
            native_provider_prepare_ipc,
            "capture_launcher_conversation_get_reader",
            lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc,
            "capture_launcher_saved_receipt_reader",
            lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc,
            "capture_launcher_saved_turn_settlement_writer",
            lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc, "capture_launcher_model_save_writer", lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc,
            "capture_launcher_model_settings_reader",
            lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc,
            "capture_launcher_model_resolve_reader",
            lambda: None,
        )
        monkeypatch.setattr(
            native_provider_prepare_ipc, "capture_launcher_provider_prepare_planner", lambda: planner,
        )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        credential_store_factory=host_credential_store_factory,
        native_provider_prepare_planner=planner if launcher_mode is None else None,
        generation_budget_template=template,
    ) as (server, _session, authority):
        registry = ProviderRegistry("defaults", user_data_root=root)
        registry.save({
            "provider_instance_id": "provider.already-saved",
            "adapter_id": "local-openai-compatible",
            "endpoint": "http://127.0.0.1:11435/v1",
        }, expected_revision=0)
        if launcher_mode == "oversized-registry":
            # JSON whitespace preserves this original-format document and its revision.
            with registry.path.open("ab") as stream:
                stream.write(b" " * fixture_registry_limit)
        before = registry.path.read_bytes()
        cookie, csrf, origin = _authenticate(server)

        def post(path: str, body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
            status, result, _ = _request(
                server, "POST", _contract("POST", path), body=body,
                headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
            )
            return status, result

        path = "/api/ai/provider-key"
        status, response = post(path, {
            "phase": "prepare",
            "effect_kind": "provider_configure",
            "correlation_id": str(uuid.uuid4()),
            "request": connection,
        })
        assert registry.path.read_bytes() == before
        expected_borrows = 0 if launcher_mode == "unfunded" else 1
        assert len(borrowed) == expected_borrows
        if launcher_mode == "unfunded":
            assert rejected_native_amounts == [MINIMUM_PREPARE_MEMORY]
        else:
            with pytest.raises(PermissionError, match="borrow is unavailable"):
                borrowed[0].assert_current()
        if openrouter_only:
            assert status == 503, response
            assert response["data"]["state"] == "error"
            assert template is not None
            assert authority.get_host_pending_effect(template.effect_id) is not None
            return
        assert status == 200, response
        effect = response["data"]
        assert effect["state"] == "approval_pending"

        approval_id = effect["approval_request_id"]
        status, response = post(
            "/api/interactive-approval/v1/get", {"request_id": approval_id},
        )
        assert status == 200, response
        approval = response["data"]
        status, response = post("/api/interactive-approval/v1/approve", {
            "request_id": approval_id,
            "confirmation_text": "EXECUTE",
            "ui_operator": sign_ui_operator(
                approval_id, nonce="local-provider-configuration-approval",
                decision="approve",
                request_snapshot_digest=approval["request_snapshot_digest"],
                typed_confirmation_digest=approval["typed_confirmation_digest"],
            ),
        })
        assert status == 200, response
        if launcher_mode == "revoked-before-save":
            decision = authority.get_interactive_approval_decision(approval_id)
            assert decision is not None and decision.grant_id
            original_read = ProviderRegistry._read

            def read_before_publication(instance: ProviderRegistry) -> dict[str, Any]:
                document = original_read(instance)
                if (instance.lock_root / "provider-registry.lock").is_file():
                    revocations.append(authority.revoke(
                        target_kind="grant", target_id=decision.grant_id,
                        reason="fixture revoke after native validation",
                    ))
                return document

            monkeypatch.setattr(ProviderRegistry, "_read", read_before_publication)
        failed_closed = launcher_mode in {"revoked-before-save", "retired-publication"}
        expected_state = "ambiguous" if failed_closed else "succeeded"
        for _ in range(2):
            result = _resume_until_terminal(
                post, path, {"phase": "resume", "effect_id": effect["effect_id"]},
            )
            assert result["data"]["state"] == expected_state, result
        for borrow in borrowed[expected_borrows:]:
            with pytest.raises(PermissionError, match="borrow is unavailable"):
                borrow.assert_current()
        assert oversized_observations == (
            [False, True] if launcher_mode == "oversized-registry" else []
        )
        if failed_closed:
            assert registry.path.read_bytes() == before
            assert len(borrowed) == 2
            assert len(revocations) == int(launcher_mode == "revoked-before-save")
            return
        snapshot = registry.snapshot()
        assert snapshot["revision"] == 2
        assert snapshot["providers"][1]["credential_handle"] is None
        assert not (root / "credentials/material-store/credentials.store.json").exists()
        expected_validations = 1 if launcher_mode in {
            "available", "inapplicable", "oversized-registry",
        } else 0
        assert len(borrowed) == expected_borrows + expected_validations
        if launcher_mode == "unfunded":
            assert rejected_native_amounts == [MINIMUM_PREPARE_MEMORY] * 2


@pytest.mark.parametrize("text_blocks", [False, True])
def test_saved_settings_reach_host_credential_transport(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    text_blocks: bool,
) -> None:
    """Exercise two saved turns through the configured Provider transport."""
    import io
    from core_runtime import credential_transport
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.runtime import V4DispatchSession

    requests = []
    reply_text = "Host transport reply"
    reply = [{"type": "text", "text": reply_text}] if text_blocks else reply_text
    if text_blocks:
        # The fixture provider offers structured text blocks through completion.
        monkeypatch.setattr(SavedBridgeCallbacks, "_stream_ready", lambda *_args: False)

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        assert request.get_header("Authorization") == (
            "Bearer fixture-secret-provider-configuration"
        )
        body = json.loads(request.data)
        assert body["model"] == "organization/raw-model"
        streaming = body.get("stream", False)
        assert streaming is (not text_blocks)
        expected = [{"role": "user", "content": "Hello"}]
        if requests:
            expected.extend(
                [
                    {"role": "assistant", "content": reply},
                    {"role": "user", "content": "Continue"},
                ]
            )
        assert body["messages"] == expected
        requests.append(body)
        if streaming:
            chunk = {
                "choices": [{"delta": {"content": reply_text}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1},
            }
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(
            json.dumps(
                {
                    "choices": [
                        {"message": {"content": reply}, "finish_reason": "stop"}
                    ],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                }
            ).encode()
        )

    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    servers = _captured_production_server(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    )
    fixture = next(servers)
    server, _session, _authority = fixture
    try:
        _exercise_provider_configuration_http(
            fixture,
            tmp_path,
            monkeypatch,
        )
        failures = []
        original_invoke = V4DispatchSession.invoke

        def observe(self, *args, **kwargs):
            try:
                value = original_invoke(self, *args, **kwargs)
                return value
            except Exception as error:
                chain = []
                while error is not None:
                    chain.append(f"{type(error).__name__}: {error}")
                    error = error.__cause__
                failures.append(chain)
                raise

        monkeypatch.setattr(V4DispatchSession, "invoke", observe)
        cookie, csrf, origin = _authenticate(server)

        def post(
            path: str,
            body: Mapping[str, object],
            *,
            timeout_seconds: float = EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
        ) -> tuple[int, dict[str, object], list[tuple[str, str]]]:
            return _request(
                server,
                "POST",
                _contract("POST", path),
                body=body,
                headers={
                    "Cookie": cookie,
                    "Origin": origin,
                    "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=timeout_seconds,
            )

        status, result, _ = post(
            "/api/ai/profiles",
            {
                "model_profile_id": "daily",
                "model_id": "organization/raw-model",
                "provider_instance_id": "provider.fixture",
                "display_name": "Daily",
                "expected_revision": 0,
                "provider_registry_revision": 1,
            },
        )
        assert status == 200, result
        store = ConversationStore("defaults", user_data_root=tmp_path / "user-data")
        store.create({"id": "chat", "model_reference": "daily"}, expected_revision=0)
        status, result, _ = post(
            "/api/chat/turn",
            {
                "request": {
                    "turn_id": "turn",
                    "conversation_id": "chat",
                    "conversation_revision": 1,
                    "content": "Hello",
                }
            },
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        assert status == 200, result
        assert result["data"]["status"] == "completed", (result, failures)
        assert len(requests) == 1
        assert [item["content"] for item in store.get("chat")["messages"]] == [
            "Hello",
            reply,
        ]
        status, result, _ = post(
            "/api/chat/turn",
            {
                "request": {
                    "turn_id": "turn-2",
                    "conversation_id": "chat",
                    "conversation_revision": 3,
                    "content": "Continue",
                }
            },
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        assert status == 200, result
        assert result["data"]["status"] == "completed", (result, failures)
        assert len(requests) == 2
        persisted = store.get("chat")
        assert persisted["conversation_revision"] == 5
        assert [item["content"] for item in persisted["messages"]] == [
            "Hello",
            reply,
            "Continue",
            reply,
        ]
    finally:
        servers.close()


def test_saved_model_resolve_borrows_each_signed_gateway_read(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise private Model Resolve and AI routing on the signed saved chain."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_routing_pack.runtime.router import create_route_operation
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.admission import (
        DurableResourceLedger, ResourceAmount, ResourceReservation,
    )
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.errors import ResourceExhaustedError

    root = tmp_path / "user-data"
    models = ModelRegistry("defaults", user_data_root=root)
    store = ConversationStore("defaults", user_data_root=root)
    mode = "buffered"
    reads: list[ipc.NativeModelResolveRequest] = []
    envelopes: list[RequestEnvelope] = []
    routing_requests: list[ipc.NativeAiRoutingRequest] = []
    routing_envelopes: list[RequestEnvelope] = []
    legacy_routes: list[Mapping[str, object]] = []
    legacy_reads: list[str] = []
    provider_requests: list[Mapping[str, object]] = []
    legacy_read = Path.read_text
    reserve = DurableResourceLedger.reserve
    load_factory = production_v4._load_verified_host_provider_factory
    route_oracle = create_route_operation(None)

    def observe_router_factory(pack_root, function_id, bindings):
        factory, backend_id = load_factory(pack_root, function_id, bindings)
        if function_id != "rumi_ai_routing_pack.ai-routing.default":
            return factory, backend_id

        def observe(contribution):
            def invoke(operation, payload, invocation):
                legacy_routes.append(payload)
                return contribution.invoke(operation, payload, invocation)

            return replace(contribution, invoke=invoke)

        def capture(context):
            original = factory.capture(context)
            return replace(
                original, contributions=tuple(map(observe, original.contributions)),
            )

        return SimpleNamespace(function_id=function_id, capture=capture), backend_id

    def observe_legacy_read(path: Path, *args, **kwargs) -> str:
        if path == models.path:
            legacy_reads.append(mode)
        return legacy_read(path, *args, **kwargs)

    def reserve_read(
        ledger: DurableResourceLedger, profile_id: str, amount: ResourceAmount,
        *, detached: bool = False,
    ) -> ResourceReservation:
        if (
            mode == "unfunded"
            and amount.memory_bytes == ipc.MODEL_RESOLVE_MINIMUM_MEMORY
        ):
            raise ResourceExhaustedError("fixture Model Resolve capacity")
        return reserve(ledger, profile_id, amount, detached=detached)

    def read(request: ipc.NativeModelResolveRequest) -> Mapping[str, object]:
        request.assert_current()
        reads.append(request)
        envelope = next(item for item in envelopes if item.context is request.context)
        assert envelope.deadline_monotonic == request.deadline_monotonic
        assert envelope.resource_reservation_id
        assert envelope.payload == {"identifier": request.identifier}
        assert request.runtime_instance == server._native_provider_prepare_instance
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "compatibility":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "transport":
            raise RuntimeError("fixture transport ended before a result")
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "buffered" and request.role == "quote-stream":
            raise ipc.NativeModelResolveFailure("not-found")
        if mode in {"not-found", "invalid", "denied"}:
            raise ipc.NativeModelResolveFailure(mode)
        document = json.loads(models.path.read_bytes())
        target = document["aliases"][request.identifier]
        return {
            "requested_id": request.identifier,
            "resolved_profile_id": target,
            "aliased": True,
            "profile": document["profiles"][target],
            "store_revision": document["revision"],
        }

    def evaluate(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        routing_requests.append(request)
        envelope = next(
            item for item in routing_envelopes if item.context is request.context
        )
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert envelope.resource_reservation_id
        assert envelope.payload is request.input
        assert set(request.input) == {
            "models", "execution_providers", "health", "requirements", "decision_time",
        }
        assert isinstance(request.input["decision_time"], float)
        suffix = request.role.removeprefix("quote-")
        assert envelope.operation_id == f"rumi_ai_routing_pack.ai-route.{suffix}"
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "compatibility":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "routing-stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode.startswith("routing-"):
            raise ipc.NativeAiRoutingFailure(mode.removeprefix("routing-"))
        return route_oracle(envelope.operation_id, request.input)

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        assert request.get_header("Authorization") == (
            "Bearer fixture-secret-provider-configuration"
        )
        body = json.loads(request.data)
        assert body["model"] == "organization/raw-model"
        assert body["max_tokens"] == 16
        provider_requests.append(body)
        if body.get("stream"):
            chunk = {
                "choices": [{"delta": {"content": "Reply"}, "finish_reason": "stop"}],
            }
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps({
            "choices": [{"message": {"content": "Reply"}, "finish_reason": "stop"}],
        }).encode())

    monkeypatch.setattr(Path, "read_text", observe_legacy_read)
    monkeypatch.setattr(
        production_v4, "_load_verified_host_provider_factory", observe_router_factory,
    )
    monkeypatch.setattr(DurableResourceLedger, "reserve", reserve_read)
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_provider_prepare_planner", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_conversation_get_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_receipt_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_saved_turn_settlement_writer", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_settings_reader", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_save_writer", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_model_resolve_reader", lambda: read)
    monkeypatch.setattr(ipc, "capture_launcher_ai_routing_evaluator", lambda: evaluate)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        model = models.save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16, "temperature": 0.25},
            "metadata": {"provider_connection_id": "provider.fixture",
                         "private_fixture_marker": "private-resolve-value"},
        }, expected_revision=0)["profile"]
        models.set_alias("my-alias", "daily", expected_revision=1)
        legacy_reads.clear()
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in {
                "rumi_model_registry_pack.model-profile-resource.generate",
                "rumi_model_registry_pack.model-profile-resource.stream",
            }:
                envelopes.append(envelope)
            if envelope.contract_id == "tobkiri.service.ai.route.v1":
                routing_envelopes.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)

        def post_turn(turn: dict[str, object]) -> tuple[int, dict[str, object]]:
            status, response, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": turn}, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            assert "private-resolve-value" not in json.dumps(response)
            return status, response

        def new_turn(name: str) -> dict[str, object]:
            store.create(
                {"id": name, "model_reference": "my-alias"},
                expected_revision=store.snapshot()["revision"],
            )
            return {"turn_id": name, "conversation_id": name,
                    "conversation_revision": 1, "content": "Hello"}

        original_document = models.path.read_bytes()
        for mode, generation_role in (
            ("buffered", "generate"), ("streaming", "stream"),
        ):
            turn = new_turn(mode)
            reads.clear()
            envelopes.clear()
            routing_requests.clear()
            routing_envelopes.clear()
            status, response = post_turn(turn)
            assert status == 200 and response["data"]["status"] == "completed", response
            assert [item.role for item in reads] == [
                "quote-generate", "quote-stream", generation_role,
            ]
            assert all(request.identifier == "my-alias" for request in reads)
            assert len({item.lease.token for item in envelopes}) == len(reads)
            reservation_ids = {item.resource_reservation_id for item in envelopes}
            assert len(reservation_ids) == len(reads)
            assert not legacy_reads
            assert [item.role for item in routing_requests] == (
                ["quote-generate", "generate"] if mode == "buffered"
                else ["quote-generate", "quote-stream", "stream"]
            )
            assert len({item.lease.token for item in routing_envelopes}) == len(
                routing_requests,
            )
            assert len({
                item.resource_reservation_id for item in routing_envelopes
            }) == len(routing_requests)
            assert not legacy_routes
            assert [item["content"] for item in store.get(mode)["messages"]] == [
                "Hello", "Reply",
            ]
            count = len(provider_requests)
            routing_count = len(routing_requests)
            status, replay = post_turn(turn)
            assert status == 200 and replay["data"]["status"] == "existing", replay
            assert len(reads) == 3 and len(provider_requests) == count
            assert len(routing_requests) == routing_count
            for request in (*reads, *routing_requests):
                with pytest.raises(PermissionError):
                    request.assert_current()

        assert models.path.read_bytes() == original_document
        assert len(provider_requests) == 2
        assert not provider_requests[0].get("stream")
        assert provider_requests[1]["stream"] is True

        # Hold the same authenticated Broker caller/operation but remove the
        # invocation ancestry by calling after its parent has drained.
        mode = "outside-saved-parent"
        child = envelopes[0]
        context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
        scope = session.effect_scope_for(
            child.contract_id, child.operation_id, child.payload, context,
        )
        result = session.broker.invoke(
            InvocationFrame(
                contract_id=child.contract_id, version_range=None,
                operation_id=child.operation_id, payload=child.payload,
            ), context, effect_scope=scope,
        )
        assert result["resolved_profile_id"] == "daily"
        assert len(reads) == 3 and legacy_reads == [mode]

        child = routing_envelopes[0]
        context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
        scope = session.effect_scope_for(
            child.contract_id, child.operation_id, child.payload, context,
        )
        result = session.broker.invoke(
            InvocationFrame(
                contract_id=child.contract_id, version_range=None,
                operation_id=child.operation_id, payload=child.payload,
            ), context, effect_scope=scope,
        )
        assert result["deterministic"] is True
        assert len(routing_requests) == routing_count and len(legacy_routes) == 1

        for mode in ("inapplicable", "compatibility", "unfunded"):
            reads.clear()
            legacy_reads.clear()
            routing_requests.clear()
            legacy_routes.clear()
            status, response = post_turn(new_turn(mode))
            assert status == 200 and response["data"]["status"] == "completed", response
            assert len(legacy_reads) == 3
            assert len(reads) == (0 if mode == "unfunded" else 3)
            assert len(legacy_routes) == 3
            assert len(routing_requests) == (0 if mode == "unfunded" else 3)
            assert all(
                request.input is payload
                for request, payload in zip(routing_requests, legacy_routes)
            )

        count = len(provider_requests)
        instance = server._native_provider_prepare_instance
        for mode in ("routing-invalid", "routing-denied", "routing-unavailable", "routing-stale"):
            routing_requests.clear()
            legacy_routes.clear()
            try:
                status, response = post_turn(new_turn(mode))
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            assert status != 200 or response["data"]["status"] != "completed", response
            assert [item.role for item in routing_requests] == ["quote-generate"]
            assert store.get(mode)["messages"] == []
            assert not legacy_routes and len(provider_requests) == count

        models.save({**model, "enabled": False}, expected_revision=2)
        for mode in (
            "disabled", "not-found", "invalid", "denied", "transport", "stale",
        ):
            reads.clear()
            legacy_reads.clear()
            try:
                status, response = post_turn(new_turn(mode))
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            assert status != 200 or response["data"]["status"] != "completed", response
            assert [item.role for item in reads] == ["quote-generate"]
            assert store.get(mode)["messages"] == []
            assert not legacy_reads and len(provider_requests) == count


def test_signed_saved_stream_normalizes_with_its_own_native_borrow(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise the signed Normalizer child with neither native routing nor local chat."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_stream_pack.runtime.normalizer import (
        create_stream_normalize_operation,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.models import EffectClass

    root = tmp_path / "user-data"
    store = ConversationStore("defaults", user_data_root=root)
    normalizer_function = "rumi_ai_stream_pack.ai-stream.normalize"
    normalizer_operation = "rumi_ai_stream_pack.ai-stream-normalize"
    normalizer_contract = "tobkiri.service.ai.stream.normalize.v1"
    turn_operations = {
        "rumi_turn_runtime_pack.turn-saved", "saved_complete",
        "rumi_ai_gateway_pack.ai-gateway.stream", normalizer_operation,
    }
    mode = "native"
    chain: list[RequestEnvelope] = []
    requests: list[ipc.NativeAiRoutingRequest] = []
    legacy_payloads: list[Mapping[str, object]] = []
    provider_requests: list[Mapping[str, object]] = []
    oracle = create_stream_normalize_operation(None)
    load_factory = production_v4._load_verified_host_provider_factory

    def observe_normalizer_factory(pack_root, function_id, bindings):
        factory, backend_id = load_factory(pack_root, function_id, bindings)
        if function_id != normalizer_function:
            return factory, backend_id
        assert all(binding.operation.effect_class is EffectClass.PRIVILEGED
                   for binding in bindings)

        def observe(contribution):
            def invoke(operation, payload, invocation):
                legacy_payloads.append(payload)
                return contribution.invoke(operation, payload, invocation)

            return replace(contribution, invoke=invoke)

        def capture(context):
            original = factory.capture(context)
            return replace(original, contributions=tuple(map(
                observe, original.contributions,
            )))

        return SimpleNamespace(function_id=function_id, capture=capture), backend_id

    def normalize(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        assert [item.operation_id for item in chain] == [
            "rumi_turn_runtime_pack.turn-saved", "saved_complete",
            "rumi_ai_gateway_pack.ai-gateway.stream", normalizer_operation,
        ]
        assert len({item.lease.token for item in chain}) == 4
        reservation = chain[-1].resource_reservation_id
        assert reservation and all(
            reservation != ancestor.resource_reservation_id for ancestor in chain[:-1]
        )
        for parent, child in zip(chain, chain[1:]):
            assert child.context.caller_principal == parent.target_principal
            assert child.deadline_monotonic <= parent.deadline_monotonic
        envelope = chain[-1]
        assert envelope.contract_id == normalizer_contract
        assert request.context is envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.role == "stream" and request.stream_result is True
        assert request.input is envelope.payload
        assert set(request.input) == {"request_id", "provider_attempt", "value"}
        assert request.input["request_id"] == chain[-2].payload["request_id"]
        assert request.input["provider_attempt"] == 1
        assert request.input["value"]["output"] == "Reply"
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "compatibility":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode in {"denied", "unavailable"}:
            raise ipc.NativeAiRoutingFailure(mode)
        return oracle("normalize", request.input)

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        body = json.loads(request.data)
        assert body["stream"] is True
        provider_requests.append(body)
        chunk = {"choices": [{"delta": {"content": "Reply"}, "finish_reason": "stop"}]}
        return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_ai_stream_result_normalizer", lambda: normalize)
    monkeypatch.setattr(production_v4, "_load_verified_host_provider_factory",
                        observe_normalizer_factory)
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in turn_operations:
                chain.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)

        def post_turn(turn: Mapping[str, object]) -> tuple[int, dict[str, object]]:
            status, response, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": turn}, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, response

        instance = server._native_provider_prepare_instance
        for mode in ("native", "inapplicable", "compatibility", "stale", "denied",
                     "unavailable"):
            chain.clear()
            requests.clear()
            legacy_payloads.clear()
            count = len(provider_requests)
            store.create({"id": mode, "model_reference": "daily"},
                         expected_revision=store.snapshot()["revision"])
            turn = {"turn_id": mode, "conversation_id": mode,
                    "conversation_revision": 1, "content": "Hello"}
            try:
                status, response = post_turn(turn)
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            assert len(requests) == 1 and len(provider_requests) == count + 1, response
            with pytest.raises(PermissionError):
                requests[0].assert_current()
            if mode in {"stale", "denied", "unavailable"}:
                assert status != 200 or response["data"]["status"] != "completed"
                assert not legacy_payloads
                continue
            assert status == 200 and response["data"]["status"] == "completed", response
            assert [item["content"] for item in store.get(mode)["messages"]] == [
                "Hello", "Reply",
            ]
            if mode == "native":
                assert not legacy_payloads
            else:
                assert len(legacy_payloads) == 1 and legacy_payloads[0] is requests[0].input
            status, replay = post_turn(turn)
            assert status == 200 and replay["data"]["status"] == "existing", replay
            assert len(requests) == 1 and len(provider_requests) == count + 1

        child = chain[-1]
        context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
        scope = session.effect_scope_for(
            child.contract_id, child.operation_id, child.payload, context,
        )
        result = session.broker.invoke(
            InvocationFrame(
                contract_id=child.contract_id, version_range=None,
                operation_id=child.operation_id, payload=child.payload,
            ), context, effect_scope=scope,
        )
        assert result == oracle("normalize", child.payload)
        assert len(requests) == 1 and len(legacy_payloads) == 1



def test_signed_saved_usage_cost_borrows_each_gateway_role(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise the Usage Cost owner independently of the native routing children."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_usage_pack.runtime.usage import create_cost_operation
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.models import EffectClass

    root = tmp_path / "user-data"
    usage_function = "rumi_ai_usage_pack.ai-usage.cost"
    usage_contract = "tobkiri.service.ai.usage.cost.v1"
    ancestors = {
        "rumi_turn_runtime_pack.turn-saved", "saved_complete",
        "rumi_ai_gateway_pack.ai-gateway.generate",
        "rumi_ai_gateway_pack.ai-gateway.stream",
    }
    role = "generate"
    mode = "native"
    chain: list[RequestEnvelope] = []
    requests: list[ipc.NativeAiRoutingRequest] = []
    legacy_payloads: list[Mapping[str, object]] = []
    provider_roles: list[str] = []
    oracle = create_cost_operation(None)
    load_factory = production_v4._load_verified_host_provider_factory

    def observe_usage_factory(pack_root, function_id, bindings):
        factory, backend_id = load_factory(pack_root, function_id, bindings)
        if function_id != usage_function:
            return factory, backend_id
        assert all(
            binding.operation.effect_class is EffectClass.PRIVILEGED
            for binding in bindings
        )

        def observe(contribution):
            def invoke(operation, payload, invocation):
                legacy_payloads.append(payload)
                return contribution.invoke(operation, payload, invocation)

            return replace(contribution, invoke=invoke)

        def capture(context):
            original = factory.capture(context)
            return replace(
                original, contributions=tuple(map(observe, original.contributions)),
            )

        return SimpleNamespace(function_id=function_id, capture=capture), backend_id

    def calculate(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        assert [item.operation_id for item in chain] == [
            "rumi_turn_runtime_pack.turn-saved", "saved_complete",
            f"rumi_ai_gateway_pack.ai-gateway.{role}",
            f"rumi_ai_usage_pack.ai-usage-cost.{role}",
        ]
        assert len({item.lease.token for item in chain}) == 4
        child = chain[-1]
        assert child.resource_reservation_id and all(
            child.resource_reservation_id != parent.resource_reservation_id
            for parent in chain[:-1]
        )
        for parent, descendant in zip(chain, chain[1:]):
            assert descendant.context.caller_principal == parent.target_principal
            assert descendant.deadline_monotonic <= parent.deadline_monotonic
        assert child.contract_id == usage_contract
        assert request.context is child.context
        assert request.deadline_monotonic == child.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.role == role and request.usage_cost and not request.stream_result
        assert request.input is child.payload
        assert set(request.input) == {
            "usage", "pricing", "usage_provenance", "pricing_revision",
        }
        if mode == "old-peer":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "guest-decline":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode in {"denied", "unavailable"}:
            raise ipc.NativeAiRoutingFailure(mode)
        result = oracle(child.operation_id, request.input)
        assert result == {
            "input_tokens": 3.0,
            "output_tokens": 2.0,
            "total_tokens": 5.0,
            "cost": None,
            "currency": None,
            "known": False,
            "usage_provenance": "provider_reported",
            "pricing_revision": request.input["pricing_revision"],
        }
        return result

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        body = json.loads(request.data)
        usage = {"prompt_tokens": 3, "completion_tokens": 2}
        if body.get("stream"):
            provider_roles.append("stream")
            chunk = {
                "choices": [{"delta": {"content": "Reply"}, "finish_reason": "stop"}],
                "usage": usage,
            }
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        provider_roles.append("generate")
        return io.BytesIO(json.dumps({
            "choices": [{"message": {"content": "Reply"}, "finish_reason": "stop"}],
            "usage": usage,
        }).encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_ai_usage_cost_calculator", lambda: calculate)
    monkeypatch.setattr(ipc, "capture_launcher_ai_routing_evaluator", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_ai_stream_result_normalizer", lambda: None)
    monkeypatch.setattr(
        production_v4, "_load_verified_host_provider_factory", observe_usage_factory,
    )
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    stream_ready = SavedBridgeCallbacks._stream_ready
    monkeypatch.setattr(
        SavedBridgeCallbacks, "_stream_ready",
        lambda *args, **kwargs: role == "stream" and stream_ready(*args, **kwargs),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        store = ConversationStore("defaults", user_data_root=root)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in ancestors or envelope.contract_id == usage_contract:
                chain.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)

        def post_turn(turn: Mapping[str, object]) -> tuple[int, dict[str, object]]:
            status, response, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": turn}, headers={
                    "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, response

        instance = server._native_provider_prepare_instance
        for role, mode in (
            ("generate", "native"), ("stream", "native"), ("stream", "old-peer"),
            ("stream", "guest-decline"), ("stream", "stale"),
            ("stream", "denied"), ("stream", "unavailable"),
        ):
            chain.clear()
            requests.clear()
            legacy_payloads.clear()
            provider_roles.clear()
            turn_id = f"{role}-{mode}"
            store.create({"id": turn_id, "model_reference": "daily"},
                         expected_revision=store.snapshot()["revision"])
            turn = {"turn_id": turn_id, "conversation_id": turn_id,
                    "conversation_revision": 1, "content": "Hello"}
            try:
                status, response = post_turn(turn)
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            assert len(requests) == 1 and provider_roles == [role], response
            with pytest.raises(PermissionError):
                requests[0].assert_current()
            if mode in {"stale", "denied", "unavailable"}:
                assert status != 200 or response["data"]["status"] != "completed"
                assert not legacy_payloads
                continue
            assert status == 200 and response["data"]["status"] == "completed", response
            assert [item["content"] for item in store.get(turn_id)["messages"]] == [
                "Hello", "Reply",
            ]
            if mode == "native":
                assert not legacy_payloads
            else:
                assert len(legacy_payloads) == 1
                assert legacy_payloads[0] is requests[0].input

        child = chain[-1]
        context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
        scope = session.effect_scope_for(
            child.contract_id, child.operation_id, child.payload, context,
        )
        result = session.broker.invoke(
            InvocationFrame(
                contract_id=child.contract_id, version_range=None,
                operation_id=child.operation_id, payload=child.payload,
            ), context, effect_scope=scope,
        )
        assert result == oracle(child.operation_id, child.payload)
        assert len(requests) == 1 and len(legacy_payloads) == 1


def test_signed_saved_ai_pipeline_uses_original_gateway_lineage(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Borrow each signed Prepare role and only the buffered Failover decision."""
    import io
    from types import SimpleNamespace
    from urllib.error import HTTPError

    from core_runtime import credential_transport
    from core_runtime import global_contract_dispatch
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_gateway_pack.runtime import gateway as signed_gateway
    from ecosystem.rumi_ai_pipeline_pack.runtime.pipeline import (
        create_failover_operation,
        create_prepare_operation,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.errors import ProviderExecutionError
    from tobkiri_host.models import EffectClass

    pack = "rumi_ai_pipeline_pack"
    gateway = "rumi_ai_gateway_pack.ai-gateway"
    ancestors = ("rumi_turn_runtime_pack.turn-saved", "saved_complete")
    contracts = {
        "prepare": "tobkiri.service.ai.request.prepare.v1",
        "failover": "tobkiri.service.ai.failover.decide.v1",
    }
    oracles = {
        contracts["prepare"]: create_prepare_operation(None),
        contracts["failover"]: create_failover_operation(None),
    }
    dispatches: list[RequestEnvelope] = []
    requests: list[ipc.NativeAiRoutingRequest] = []
    original_calls: list[Mapping[str, object]] = []
    provider_roles: list[str] = []
    failover_decisions: list[Mapping[str, object]] = []
    typed_errors: list[str] = []
    delivery_role = "generate"
    mode = "native"
    load_factory = production_v4._load_verified_host_provider_factory
    invoke_provider = global_contract_dispatch.invoke_selected_global_provider
    provider_operations = {
        (
            signed_gateway.GENERATE_PROVIDER_CONTRACT,
            signed_gateway.GENERATE_PROVIDER_OPERATION,
        ),
        (
            signed_gateway.STREAM_PROVIDER_CONTRACT,
            signed_gateway.STREAM_PROVIDER_OPERATION,
        ),
    }

    def observe_factory(pack_root, function_id, bindings):
        factory, backend_id = load_factory(pack_root, function_id, bindings)
        if function_id not in {f"{pack}.ai-pipeline.{step}" for step in contracts}:
            return factory, backend_id
        assert all(
            binding.operation.effect_class is EffectClass.PRIVILEGED
            for binding in bindings
        )

        def observe(contribution):
            def invoke(operation, payload, invocation):
                original_calls.append(payload)
                return contribution.invoke(operation, payload, invocation)

            return replace(contribution, invoke=invoke)

        def capture(context):
            original = factory.capture(context)
            return replace(
                original, contributions=tuple(map(observe, original.contributions)),
            )

        return SimpleNamespace(function_id=function_id, capture=capture), backend_id

    def evaluate(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        turn, orchestration = dispatches[:2]
        child = dispatches[-1]
        parent = next(
            item for item in reversed(dispatches[:-1])
            if item.operation_id.startswith(f"{gateway}.")
        )
        lineage = (turn, orchestration, parent, child)
        assert (turn.operation_id, orchestration.operation_id) == ancestors
        assert len({item.lease.token for item in lineage}) == 4
        assert child.resource_reservation_id and all(
            child.resource_reservation_id != ancestor.resource_reservation_id
            for ancestor in lineage[:-1]
        )
        for ancestor, descendant in zip(lineage, lineage[1:]):
            assert descendant.context.caller_principal == ancestor.target_principal
            assert descendant.deadline_monotonic <= ancestor.deadline_monotonic
        step = request.pipeline
        assert step in contracts and child.contract_id == contracts[step]
        assert child.context is request.context and child.payload is request.input
        assert child.deadline_monotonic == request.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert not (request.stream_result or request.usage_cost or request.tool_intents)
        if step == "prepare":
            suffix = request.role.removeprefix("quote-")
            assert child.operation_id == f"{pack}.ai-request-prepare.{suffix}"
            assert type(request.input["decision_time"]) is float
            assert request.input["request_id"]
            if request.role.startswith("quote-"):
                assert parent.operation_id == f"{gateway}.route-quote"
                assert parent.payload.get("delivery_mode", "buffered") == (
                    "incremental" if suffix == "stream" else "buffered"
                )
                assert request.input["resolve_only"] is True
            else:
                assert parent.operation_id == f"{gateway}.{suffix}"
                assert request.input["resolve_only"] is False
                if parent.payload.get("request_id"):
                    assert request.input["request_id"] == parent.payload["request_id"]
        else:
            assert request.role == "generate" and parent.operation_id == f"{gateway}.generate"
            assert child.operation_id == f"{pack}.ai-failover-decide.generate"
            assert request.input.keys() == ipc.AI_PIPELINE_FAILOVER_INPUT_FIELDS
            assert request.input["error_code"] == "provider_unavailable"
            assert request.input["attempt"] == 1
        if mode == "old-peer":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "guest-decline":
            raise NativeProviderRegistryRequiresLegacyRead()
        if request.role == delivery_role and mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if request.role == delivery_role and mode in {"denied", "unavailable"}:
            raise ipc.NativeAiRoutingFailure(mode)
        result = oracles[child.contract_id](child.operation_id, child.payload)
        if step == "failover":
            failover_decisions.append(result)
        return result

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        body = json.loads(request.data)
        streaming = body.get("stream") is True
        provider_roles.append("stream" if streaming else "generate")
        if mode in {"provider-error", "typed-provider-error"}:
            raise HTTPError(request.full_url, 503, "fixture unavailable", {}, None)
        message = {"content": "Reply"}
        body_key = "delta" if streaming else "message"
        reply = {"choices": [{body_key: message, "finish_reason": "stop"}]}
        if streaming:
            return io.BytesIO(f"data: {json.dumps(reply)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps(reply).encode())

    def observe_provider_result(session, contract, instance, operation, payload):
        try:
            return invoke_provider(session, contract, instance, operation, payload)
        except ProviderExecutionError as error:
            if mode != "typed-provider-error" or (contract, operation) not in (
                provider_operations
            ):
                raise
            # Exercise the Gateway's existing typed-error branch separately
            # from a provider failure wrapped by the production Broker.
            cause = error.__cause__
            assert isinstance(
                cause, global_contract_dispatch.GlobalContractInvocationError,
            )
            typed_errors.append(cause.code)
            raise cause from None

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_ai_pipeline_evaluator", lambda: evaluate)
    monkeypatch.setattr(
        production_v4, "_load_verified_host_provider_factory", observe_factory,
    )
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    monkeypatch.setattr(
        global_contract_dispatch, "invoke_selected_global_provider",
        observe_provider_result,
    )
    stream_ready = SavedBridgeCallbacks._stream_ready
    monkeypatch.setattr(
        SavedBridgeCallbacks, "_stream_ready",
        lambda *args, **kwargs: delivery_role == "stream" and stream_ready(*args, **kwargs),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        root = tmp_path / "user-data"
        store = ConversationStore("defaults", user_data_root=root)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if (
                envelope.operation_id in ancestors
                or envelope.operation_id.startswith(f"{gateway}.")
                or envelope.contract_id in oracles
            ):
                dispatches.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        instance = server._native_provider_prepare_instance
        retired_children = {}
        for delivery_role, mode in (
            ("generate", "native"), ("stream", "native"),
            ("generate", "typed-provider-error"), ("stream", "typed-provider-error"),
            ("generate", "provider-error"),
            ("generate", "old-peer"), ("stream", "guest-decline"),
            ("stream", "stale"), ("generate", "denied"), ("stream", "unavailable"),
        ):
            for recorded in (
                dispatches, requests, original_calls, provider_roles,
                failover_decisions, typed_errors,
            ):
                recorded.clear()
            turn_id = f"{delivery_role}-{mode}"
            store.create(
                {"id": turn_id, "model_reference": "daily"},
                expected_revision=store.snapshot()["revision"],
            )
            try:
                status, response, _ = _request(
                    server, "POST", _contract("POST", "/api/chat/turn"),
                    body={"request": {
                        "turn_id": turn_id, "conversation_id": turn_id,
                        "conversation_revision": 1, "content": "Hello",
                    }},
                    headers={
                        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    }, timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
                )
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            expected = [("prepare", "quote-generate")]
            if delivery_role == "stream":
                expected.append(("prepare", "quote-stream"))
            expected.append(("prepare", delivery_role))
            if mode == "typed-provider-error" and delivery_role == "generate":
                expected.append(("failover", "generate"))
                assert len(failover_decisions) == 1, response
                assert failover_decisions[0]["allowed"] is False
            else:
                assert not failover_decisions
            if mode == "typed-provider-error":
                expected_error = (
                    "provider_unavailable" if delivery_role == "generate"
                    else "stream_failed"
                )
                assert typed_errors == [expected_error]
            else:
                assert not typed_errors
            assert [(request.pipeline, request.role) for request in requests] == expected, response
            dispatch_blocked = mode in {"stale", "denied", "unavailable"}
            assert provider_roles == ([] if dispatch_blocked else [delivery_role]), response
            completed = status == 200 and response["data"]["status"] == "completed"
            assert completed is (mode in {"native", "old-peer", "guest-decline"}), response
            for item in requests:
                with pytest.raises(PermissionError):
                    item.assert_current()
            if mode in {"old-peer", "guest-decline"}:
                assert len(original_calls) == len(requests)
                assert all(
                    payload is request.input
                    for payload, request in zip(original_calls, requests)
                )
            else:
                assert not original_calls
            for child in dispatches:
                if child.contract_id in oracles:
                    retired_children[child.contract_id] = child

        calls_after_turn = len(requests)
        mode = "retired"
        for child in retired_children.values():
            context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
            scope = session.effect_scope_for(
                child.contract_id, child.operation_id, child.payload, context,
            )
            result = session.broker.invoke(
                InvocationFrame(
                    contract_id=child.contract_id, version_range=None,
                    operation_id=child.operation_id, payload=child.payload,
                ), context, effect_scope=scope,
            )
            assert result == oracles[child.contract_id](child.operation_id, child.payload)
        assert len(requests) == calls_after_turn and len(original_calls) == len(contracts)


@pytest.mark.parametrize("native_quote", [False, True], ids=["policy", "quote-wasm"])
def test_signed_saved_gateway_policy_uses_current_model_and_role(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, native_quote: bool,
) -> None:
    """Borrow each Gateway edge and keep model resolution and execution signed."""
    import io

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from ecosystem.rumi_ai_gateway_pack.runtime import gateway
    from ecosystem.rumi_ai_gateway_pack.runtime.model_parameters import (
        bounded_model_parameters,
    )
    from ecosystem.rumi_ai_gateway_pack.runtime.route_quote import FUNCTION_ID as QUOTE
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.credential_store import host_credential_store_factory

    if native_quote:
        component = Path(os.environ.get(
            "TOBKIRI_TEST_AI_ROUTING_WASM",
            RUNTIME_ROOT.parent / "target/wasm32-wasip2/release/"
            "tobkiri_pack_ai_routing_rust.wasm",
        ))
        if not component.is_file():
            pytest.skip("the packaged AI Routing Wasm component is unavailable")
        run_quote = _gateway_result_wasm_fixture(component)

    turn_operation = "rumi_turn_runtime_pack.turn-saved"
    gateway_operations = {
        "rumi_ai_gateway_pack.ai-gateway.generate",
        "rumi_ai_gateway_pack.ai-gateway.stream", QUOTE,
    }
    ancestry: list[RequestEnvelope] = []
    borrows: list[ipc.NativeAiRoutingRequest] = []
    quote_borrows: list[ipc.NativeAiRoutingRequest] = []
    requirements_by_invocation: dict[str, Mapping[str, object]] = {}
    router_dispatches: list[RequestEnvelope] = []
    model_dispatches: list[RequestEnvelope] = []
    provider_calls: list[dict[str, object]] = []
    delivery_role = "generate"
    scenario = "native"
    expected_model = ""
    max_tokens = 0
    health_max_age = 0

    def assert_gateway_lineage(request: ipc.NativeAiRoutingRequest) -> RequestEnvelope:
        request.assert_current()
        turn, saved, *gateway_invocations = ancestry
        envelope = gateway_invocations[-1]
        assert (turn.operation_id, saved.operation_id) == (
            turn_operation, "saved_complete",
        )
        assert request.context is envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert len({turn.lease.token, saved.lease.token, envelope.lease.token}) == 3
        assert envelope.resource_reservation_id and all(
            envelope.resource_reservation_id != parent.resource_reservation_id
            for parent in (turn, saved)
        )
        assert turn.target_principal == saved.context.caller_principal
        assert saved.target_principal == envelope.context.caller_principal
        assert (
            envelope.deadline_monotonic
            <= saved.deadline_monotonic
            <= turn.deadline_monotonic
        )
        expected_role = (
            "quote-stream" if envelope.payload.get("delivery_mode") == "incremental"
            else "quote-generate"
        ) if envelope.operation_id == QUOTE else delivery_role
        assert request.role == expected_role
        return envelope

    def project_quote(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        envelope = assert_gateway_lineage(request)
        quote_borrows.append(request)
        assert envelope.operation_id == QUOTE
        assert request.gateway_result and not request.gateway_policy
        assert not provider_calls
        assert (
            router_dispatches[-1].context.caller_principal == envelope.target_principal
        )
        assert request.input["value"]["model_id"] == expected_model
        assert request.input["role"] == request.role
        if scenario == "guest-decline":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        projected = run_quote(request)
        prices = request.input["value"]["pricing"]
        assert projected["pricing"] == {
            "input": gateway.canonical_pricing_rate(prices["input"]),
            "output": gateway.canonical_pricing_rate(prices["output"]),
            "currency": prices["currency"],
            "unit": "usd_per_token",
        }
        return projected

    def project(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        assert_gateway_lineage(request)
        borrows.append(request)
        assert request.gateway_policy
        assert not (
            request.gateway_result or request.stream_result
            or request.usage_cost or request.tool_intents or request.pipeline
        )
        assert "role" not in request.input and not provider_calls
        value = request.input
        if value["phase"] == "model-profile":
            assert model_dispatches[-1].payload["identifier"] == "daily-alias"
            assert value["identifier"] == "daily-alias"
            assert value["resolved_profile_id"] == "daily"
            assert value["model_id"] == expected_model
            assert value["profile_parameters"]["max_tokens"] == max_tokens
            assert value["profile_requirements"]["health_max_age"] == health_max_age
            result = {
                "model_profile_id": str(
                    value["resolved_profile_id"] or value["identifier"],
                ),
                "requirements": gateway._merge_requirements(
                    value["profile_requirements"], value["request_requirements"],
                    model_id=str(value["model_id"] or ""),
                ),
                "parameters": bounded_model_parameters(
                    value["profile_parameters"] or {},
                    value["request_parameters"] or {},
                ),
            }
        else:
            assert value["phase"] == "route-requirement"
            assert value["requirements"]["preferred_model_id"] == expected_model
            result = gateway._requirement_payload(gateway._requirement(value))
            requirements_by_invocation[request.context.request_id] = result
        if scenario == "old-peer":
            raise ipc.NativeProviderPrepareUnavailable()
        if scenario == "guest-decline":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        if not request.role.startswith("quote-"):
            if scenario == "stale":
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = "0" * 32
                raise ipc.NativeProviderRegistryRequiresLegacyRead()
            if scenario == "denied":
                raise ipc.NativeAiRoutingFailure("denied")
        return result

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        body = json.loads(request.data)
        provider_calls.append(body)
        assert body["model"] == expected_model
        assert body["max_tokens"] == max_tokens
        streaming = body.get("stream") is True
        assert streaming is (delivery_role == "stream")
        message_key = "delta" if streaming else "message"
        reply = {
            "choices": [{message_key: {"content": "Reply"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        }
        if streaming:
            return io.BytesIO(f"data: {json.dumps(reply)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps(reply).encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_ai_gateway_policy_projector", lambda: project,
    )
    if native_quote:
        monkeypatch.setattr(
            ipc, "capture_launcher_ai_gateway_quote_result_projector",
            lambda: project_quote,
        )
        monkeypatch.setattr(
            ipc, "capture_launcher_ai_gateway_reviewer_quote_result_projector",
            lambda: lambda _request: pytest.fail("ordinary Quote used reviewer proof"),
        )
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    stream_ready = SavedBridgeCallbacks._stream_ready
    monkeypatch.setattr(
        SavedBridgeCallbacks, "_stream_ready",
        lambda *args, **kwargs: (
            delivery_role == "stream" and stream_ready(*args, **kwargs)
        ),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        root = tmp_path / "user-data"
        store = ConversationStore("defaults", user_data_root=root)
        models = ModelRegistry("defaults", user_data_root=root)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in {
                turn_operation, "saved_complete", *gateway_operations,
            }:
                ancestry.append(envelope)
            if envelope.contract_id == gateway.ROUTING_CONTRACT:
                router_dispatches.append(envelope)
                expected = requirements_by_invocation[ancestry[-1].context.request_id]
                assert (
                    envelope.context.caller_principal == ancestry[-1].target_principal
                )
                assert envelope.payload["requirements"] == expected
                assert expected["health_max_age"] == float(health_max_age)
                assert expected["minimum_context"] == 0
                assert expected["preferred_model_id"] == expected_model
                assert expected["preferred_provider_instance_id"]
            if envelope.contract_id == gateway.MODEL_PROFILE_CONTRACT:
                model_dispatches.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        instance = server._native_provider_prepare_instance
        revision = 0
        for index, (delivery_role, scenario) in enumerate((
            ("generate", "native"), ("stream", "native"),
            ("generate", "old-peer"), ("stream", "guest-decline"),
            ("generate", "stale"), ("stream", "denied"),
        )):
            ancestry.clear()
            borrows.clear()
            quote_borrows.clear()
            requirements_by_invocation.clear()
            router_dispatches.clear()
            model_dispatches.clear()
            provider_calls.clear()
            expected_model = f"organization/current-model-{index}"
            max_tokens = 16 + index
            health_max_age = 75 + index
            saved = models.save({
                "model_profile_id": "daily", "model_id": expected_model,
                "parameters": {"max_tokens": max_tokens},
                "requirements": {"health_max_age": health_max_age},
                "metadata": {"provider_connection_id": "provider.fixture"},
            }, expected_revision=revision)
            revision = saved["store_revision"]
            if index == 0:
                alias = models.set_alias(
                    "daily-alias", "daily", expected_revision=revision,
                )
                revision = alias["store_revision"]
            turn_id = f"{delivery_role}-{scenario}"
            store.create(
                {"id": turn_id, "model_reference": "daily-alias"},
                expected_revision=store.snapshot()["revision"],
            )
            try:
                status, response, _ = _request(
                    server, "POST", _contract("POST", "/api/chat/turn"),
                    body={"request": {
                        "turn_id": turn_id, "conversation_id": turn_id,
                        "conversation_revision": 1, "content": "Hello",
                    }},
                    headers={
                        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    }, timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
                )
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            roles = ["quote-generate"]
            if delivery_role == "stream":
                roles.append("quote-stream")
            roles.append(delivery_role)
            phases = [
                (role, phase) for role in roles
                for phase in ("model-profile", "route-requirement")
            ]
            blocked = scenario in {"stale", "denied"}
            assert [(item.role, item.input["phase"]) for item in borrows] == (
                phases[:-1] if blocked else phases
            ), response
            assert len(model_dispatches) == len(roles), response
            assert len(router_dispatches) == len(roles) - int(blocked), response
            assert len(provider_calls) == int(not blocked), response
            assert [item.role for item in quote_borrows] == (
                roles[:-1] if native_quote else []
            ), response
            completed = status == 200 and response["data"]["status"] == "completed"
            assert completed is (not blocked), response
            for borrow in (*borrows, *quote_borrows):
                with pytest.raises(PermissionError):
                    borrow.assert_current()
            if completed:
                assert [
                    message["content"] for message in store.get(turn_id)["messages"]
                ] == ["Hello", "Reply"]


def _gateway_result_wasm_fixture(
    path: Path,
) -> Callable[[Any], Mapping[str, object]]:
    """Execute the real AI Routing Wasm behind the test Launcher connection."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from wasmtime import Config, Engine, Store
    from wasmtime.component import Component, Linker

    config = Config()
    config.target = "pulley64"
    config.consume_fuel = True
    engine = Engine(config)
    guest = Component(engine, path.read_bytes())
    owner = guest.get_export_index("local:ai-routing/gateway-result@1.0.0")
    assert owner is not None
    entry = guest.get_export_index("project", owner)
    assert entry is not None

    def run(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        store = Store(engine)
        store.set_limits(
            memory_size=32 * 1024 * 1024, memories=1, table_elements=10_000,
        )
        store.set_fuel(500_000_000)
        linker = Linker(engine)
        if any(name.startswith("wasi:") for name in guest.type.imports(engine)):
            linker.add_wasip2()
        instance = linker.instantiate(store, guest)
        function = instance.get_func(store, entry)
        assert function is not None
        output = function(store, ipc._ai_routing_input(request).decode())
        function.post_return(store)
        assert isinstance(output, str) and output, output
        return ipc._decode_ai_gateway_result(output.encode(), request)

    return run


def test_signed_saved_gateway_response_borrows_own_role(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Project the Gateway response inside its original signed saved invocation."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_gateway_pack.runtime import gateway
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.credential_store import host_credential_store_factory

    lineage_operations = {
        "rumi_turn_runtime_pack.turn-saved", "saved_complete",
        "rumi_ai_gateway_pack.ai-gateway.generate",
        "rumi_ai_gateway_pack.ai-gateway.stream",
    }
    dependency_contracts = {
        gateway.GENERATE_PROVIDER_CONTRACT, gateway.STREAM_PROVIDER_CONTRACT,
        gateway.STREAM_NORMALIZE_CONTRACT, gateway.USAGE_CONTRACT,
        gateway.TOOL_BRIDGE_CONTRACT, "tobkiri.service.tool.invoke.v1",
    }
    lineage: list[RequestEnvelope] = []
    requests: list[ipc.NativeAiRoutingRequest] = []
    dependencies: list[str] = []
    provider_calls: list[str] = []
    provider_request_ids: list[str] = []
    role = "generate"
    mode = "native"

    def project(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        assert [envelope.operation_id for envelope in lineage] == [
            "rumi_turn_runtime_pack.turn-saved", "saved_complete",
            f"rumi_ai_gateway_pack.ai-gateway.{role}",
        ]
        envelope = lineage[-1]
        assert request.context is envelope.context
        assert request.deadline_monotonic == envelope.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert len({item.lease.token for item in lineage}) == 3
        assert envelope.resource_reservation_id and all(
            envelope.resource_reservation_id != parent.resource_reservation_id
            for parent in lineage[:-1]
        )
        for parent, child in zip(lineage, lineage[1:]):
            assert child.context.caller_principal == parent.target_principal
            assert child.deadline_monotonic <= parent.deadline_monotonic
        assert request.role == role and request.input["role"] == role
        assert request.gateway_result
        assert not (request.stream_result or request.usage_cost or request.tool_intents)
        assert request.pipeline is None
        assert provider_request_ids == [request.input["request_id"]]
        candidate = request.input["candidate"]
        value = request.input["value"]
        assert set(candidate) == {
            "model_id", "provider_instance_id", "catalog_provider_instance_id",
            "catalog_revision",
        }
        assert value["output"] == "Reply" and provider_calls == [role]
        if role == "generate":
            assert set(request.input) == {"role", "value", "request_id", "candidate"}
            assert dependencies == [gateway.GENERATE_PROVIDER_OPERATION]
        else:
            assert set(request.input) == {
                "role", "value", "request_id", "candidate",
                "tool_intents", "events", "attempts",
            }
            assert dependencies == [
                gateway.STREAM_PROVIDER_OPERATION, gateway.STREAM_NORMALIZE_OPERATION,
                gateway.USAGE_STREAM_OPERATION, gateway.TOOL_BRIDGE_STREAM_OPERATION,
            ]
        if mode == "inapplicable":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "legacy-read":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode in {"denied", "unavailable"}:
            raise ipc.NativeAiRoutingFailure(mode)
        if role == "generate":
            return gateway._normalize_result(
                value, request.input["request_id"], SimpleNamespace(**candidate),
            )
        return {
            "status": "ok", "output": value.get("output", ""),
            "tool_intents": request.input["tool_intents"],
            "finish_reason": value.get("finish_reason"),
            "delivery_mode": value.get("delivery_mode", "buffered"),
            "request_id": request.input["request_id"],
            "model_id": candidate["model_id"],
            "provider_instance_id": candidate["provider_instance_id"],
            "events": request.input["events"], "attempts": request.input["attempts"],
        }

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        streaming = json.loads(request.data).get("stream") is True
        provider_calls.append("stream" if streaming else "generate")
        body_key = "delta" if streaming else "message"
        chunk = {
            "choices": [{body_key: {"content": "Reply"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2},
        }
        if streaming:
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps(chunk).encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_ai_gateway_result_projector", lambda: project,
    )
    monkeypatch.setattr(
        ipc,
        "capture_launcher_ai_gateway_reviewer_generate_result_projector",
        lambda: lambda _request: pytest.fail(
            "ordinary chat must use its own signed result role"
        ),
    )
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    stream_ready = SavedBridgeCallbacks._stream_ready
    monkeypatch.setattr(
        SavedBridgeCallbacks, "_stream_ready",
        lambda *args, **kwargs: role == "stream" and stream_ready(*args, **kwargs),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        root = tmp_path / "user-data"
        store = ConversationStore("defaults", user_data_root=root)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in lineage_operations:
                lineage.append(envelope)
            if envelope.contract_id in dependency_contracts:
                dependencies.append(envelope.operation_id)
            if envelope.contract_id in {
                gateway.GENERATE_PROVIDER_CONTRACT, gateway.STREAM_PROVIDER_CONTRACT,
            }:
                provider_request_ids.append(envelope.payload["request_id"])
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        instance = server._native_provider_prepare_instance
        for role, mode in (
            ("generate", "native"), ("stream", "native"),
            ("generate", "inapplicable"), ("stream", "legacy-read"),
            ("generate", "stale"), ("generate", "denied"), ("stream", "unavailable"),
        ):
            lineage.clear()
            requests.clear()
            dependencies.clear()
            provider_calls.clear()
            provider_request_ids.clear()
            turn_id = f"{role}-{mode}"
            store.create({"id": turn_id, "model_reference": "daily"},
                         expected_revision=store.snapshot()["revision"])
            body = {"turn_id": turn_id, "conversation_id": turn_id,
                    "conversation_revision": 1, "content": "Hello"}
            try:
                status, response, _ = _request(
                    server, "POST", _contract("POST", "/api/chat/turn"),
                    body={"request": body}, headers={
                        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    }, timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
                )
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            assert len(requests) == 1 and provider_calls == [role], response
            with pytest.raises(PermissionError):
                requests[0].assert_current()
            if mode in {"stale", "denied", "unavailable"}:
                assert status != 200 or response["data"]["status"] != "completed"
                if role == "generate":
                    assert dependencies == [gateway.GENERATE_PROVIDER_OPERATION]
                continue
            assert status == 200 and response["data"]["status"] == "completed", response
            if role == "generate":
                assert dependencies == [
                    gateway.GENERATE_PROVIDER_OPERATION,
                    gateway.TOOL_BRIDGE_GENERATE_OPERATION,
                    gateway.USAGE_GENERATE_OPERATION,
                ]
            else:
                assert dependencies == [
                    gateway.STREAM_PROVIDER_OPERATION,
                    gateway.STREAM_NORMALIZE_OPERATION,
                    gateway.USAGE_STREAM_OPERATION,
                    gateway.TOOL_BRIDGE_STREAM_OPERATION,
                ]
            assert [item["content"] for item in store.get(turn_id)["messages"]] == [
                "Hello", "Reply",
            ]


def test_signed_saved_coding_file_list_borrows_exact_workspace_before_native(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Use the original Saved tool, native consent and Workspace leases."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime.authority.v4 import AuthorityDenied
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.authority_approval_window import AuthorityApprovalWindowController
    from tobkiri_host.ports import InteractiveApprovalDecisionCommand
    from tobkiri_host.runtime import V4DispatchSession

    workspace = tmp_path / "workspace"
    workspace.mkdir()
    (workspace / "source.txt").write_bytes(b"text")
    root = tmp_path / "user-data"
    mount_store = WorkspaceMountStore("defaults", user_data_root=root)
    mounted = mount_store.mount("files", str(workspace), expected_revision=0)
    mount_store.select("files", expected_revision=int(mounted["revision"]))
    expected = {
        "workspace_id": "files",
        "items": [{
            "path": "source.txt", "name": "source.txt",
            "is_file": True, "is_dir": False, "size": 4,
        }],
    }
    requests = []
    dispatches = []
    observations = []
    approvals = {}
    tool_replies = []
    ai_calls = []
    original = V4DispatchSession.invoke

    def invoke(self, contract_id, operation_id, payload, **kwargs):
        if (contract_id, operation_id) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract_id, operation_id) == TARGETS[2]:
            ai_calls.append(payload)
            if len(ai_calls) == 1:
                assert "coding_file_list" in {
                    row["function"]["name"] for row in payload["tools"]
                }
                return {
                    "status": "ok", "output": "", "tool_intents": [{
                        "operation": "coding_file_list", "intent_id": "list-files",
                        "arguments": {"directory": ".", "recursive": False},
                    }],
                }
            assert payload["messages"][-1]["role"] == "tool"
            return {"status": "ok", "output": "Listed the workspace."}
        result = original(self, contract_id, operation_id, payload, **kwargs)
        if contract_id == "tobkiri.service.tool.invoke.v1":
            tool_replies.append(result)
        return result

    original_window = AuthorityApprovalWindowController.open_authority_approval_window

    def observe_window(self, command):
        assert command.request_id not in approvals
        approvals[command.request_id] = command
        return original_window(self, command)

    def decide(request_id: str) -> Mapping[str, object]:
        pending = authority.get_interactive_approval_request(request_id)
        assert pending is not None and pending.target.operation_id == "host_consent.admit"
        phrase = pending.redacted_metadata.get("confirmation_phrase", "")
        proof = sign_ui_operator(
            request_id, nonce=str(uuid.uuid4()), decision="approve",
            request_snapshot_digest=pending.digest.removeprefix("sha256:"),
            typed_confirmation_digest=(
                pending.typed_confirmation_digest.removeprefix("sha256:")
                if pending.typed_confirmation_digest is not None else None
            ),
        )
        decision = session.authority_control.approve_interactive_approval(
            InteractiveApprovalDecisionCommand(
                context=approvals[request_id].context, request_id=request_id,
                actor_id="test-native-user", confirmation_text=phrase, ui_operator=proof,
            )
        )
        assert decision.state == "approved"
        return {"opened": True}

    def list_files(request: ipc.NativeFileListRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        observations.append(tuple(dispatches))
        return expected

    artifact = BundledCatalog.load(
        RUNTIME_ROOT / "ecosystem/defaultspack/v4",
    ).packs["rumi_file_inspect_pack"]["pack"]["artifact_digest"]
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_file_list", lambda: (artifact, list_files))
    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(AuthorityApprovalWindowController, "open_authority_approval_window", observe_window)
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedToolPackVmBackend(),)),
        authority_approval_window_open=decide,
    ) as (server, session, authority):
        assert session.native_provider_runtime_publish is not None
        store = ConversationStore("defaults", user_data_root=root)
        store.create({
            "id": "coding-workspace", "model_reference": "model-profile-1",
            "conversation_kind": "coding", "metadata": {"mode": "coding", "workspace_id": "files"},
        }, expected_revision=0)
        original_dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in {
                "rumi_file_inspect_pack.file-inspect",
                "rumi_workspace_mount_pack.workspace-resource",
            }:
                dispatches.append(envelope)
            return original_dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        status, response, _ = _request(
            server, "POST", _contract("POST", "/api/chat/turn"),
            body={"request": {
                "turn_id": "list-workspace", "conversation_id": "coding-workspace",
                "conversation_revision": 1, "content": "List the workspace.",
                "tool_selection": {
                    "mode": "auto", "include": [], "exclude": [],
                    "scope": "turn", "must_use": False,
                },
            }},
            headers={"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                     "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        assert status == 200 and response["data"]["status"] == "completed", response
        assert len(approvals) == len(requests) == len(tool_replies) == 1, tool_replies
        assert tool_replies[0]["status"] == "success"
        assert json.loads(tool_replies[0]["result"]) == expected
        request, = requests
        assert request.directory == "." and request.recursive is False
        assert request.workspace["workspace_id"] == "files"
        assert request.workspace["canonical_root"] == str(workspace.resolve())
        file_owner, = [entry for entry in observations[0] if entry.context == request.context]
        mount_read, = [
            entry for entry in observations[0]
            if entry.operation_id == "rumi_workspace_mount_pack.workspace-resource"
            and entry.context.caller_principal == file_owner.target_principal
        ]
        assert file_owner.operation_id == "rumi_file_inspect_pack.file-inspect"
        assert mount_read.payload["operation"] == "list"
        assert file_owner.lease.token != mount_read.lease.token
        assert request.deadline_monotonic <= min(
            file_owner.deadline_monotonic, mount_read.deadline_monotonic,
        )
        with pytest.raises((PermissionError, AuthorityDenied)):
            request.assert_current()


@pytest.mark.parametrize(
    ("tool_name", "native_read_capture"),
    (
        ("coding_file_read", "read-artifact"),
        ("file_reader", "read-artifact"),
        ("coding_file_read", "file-list-artifact-only"),
        ("coding_file_search", "search-artifact"),
    ),
)
def test_signed_saved_file_reads_borrow_exact_workspace_before_native(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    tool_name: str,
    native_read_capture: str,
) -> None:
    """Exercise Saved File tools through signed consent and live leases."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.ui_operator import sign_ui_operator
    from core_runtime.authority.v4 import AuthorityDenied
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore
    from ecosystem.tobkiri_conversation_orchestration_pack.runtime.saved_conversation import (
        TARGETS,
    )
    from tobkiri_host.authority_approval_window import AuthorityApprovalWindowController
    from tobkiri_host.ports import InteractiveApprovalDecisionCommand
    from tobkiri_host.runtime import V4DispatchSession

    workspace = tmp_path / "workspace"
    workspace.mkdir()
    source = workspace / "source.txt"
    source.write_bytes("heading\r\ncafé\rthird line\n最後".encode("utf-8"))
    source_bytes = source.read_bytes()
    source_text = source_bytes.decode("utf-8")
    search_pattern = "*.txt"
    search_directory = "."
    expected_search = {
        "workspace_id": "files",
        "pattern": search_pattern,
        "matches": ["source.txt"],
    }
    if tool_name == "coding_file_search":
        expected_result: object = expected_search
        arguments = {"directory": search_directory, "pattern": search_pattern}
    else:
        expected_result = "café\r" if tool_name == "coding_file_read" else source_text
        arguments = (
            {"path": "source.txt", "start_line": 2, "end_line": 2}
            if tool_name == "coding_file_read"
            else {"path": "source.txt"}
        )

    root = tmp_path / "user-data"
    mount_store = WorkspaceMountStore("defaults", user_data_root=root)
    mounted = mount_store.mount("files", str(workspace), expected_revision=0)
    mount_store.select("files", expected_revision=int(mounted["revision"]))
    requests: list[Any] = []
    dispatches: list[RequestEnvelope] = []
    observations: list[tuple[RequestEnvelope, ...]] = []
    approvals: dict[str, Any] = {}
    tool_replies: list[Mapping[str, Any]] = []
    ai_calls: list[Mapping[str, Any]] = []
    original = V4DispatchSession.invoke

    def invoke(self, contract_id, operation_id, payload, **kwargs):
        if (contract_id, operation_id) == READINESS:
            return {
                "ready": payload.get("delivery_mode") != "incremental",
                "model_profile_id": "model-profile-1",
            }
        if (contract_id, operation_id) == TARGETS[2]:
            ai_calls.append(payload)
            if len(ai_calls) == 1:
                assert tool_name in {
                    row["function"]["name"] for row in payload["tools"]
                }
                return {
                    "status": "ok", "output": "", "tool_intents": [{
                        "operation": tool_name, "intent_id": f"read-{tool_name}",
                        "arguments": arguments,
                    }],
                }
            assert payload["messages"][-1]["role"] == "tool"
            return {"status": "ok", "output": "Read the workspace file."}
        result = original(self, contract_id, operation_id, payload, **kwargs)
        if contract_id == "tobkiri.service.tool.invoke.v1":
            tool_replies.append(result)
        return result

    original_window = AuthorityApprovalWindowController.open_authority_approval_window

    def observe_window(self, command):
        assert command.request_id not in approvals
        approvals[command.request_id] = command
        return original_window(self, command)

    def decide(request_id: str) -> Mapping[str, object]:
        pending = authority.get_interactive_approval_request(request_id)
        assert pending is not None and pending.target.operation_id == "host_consent.admit"
        phrase = pending.redacted_metadata.get("confirmation_phrase", "")
        proof = sign_ui_operator(
            request_id, nonce=str(uuid.uuid4()), decision="approve",
            request_snapshot_digest=pending.digest.removeprefix("sha256:"),
            typed_confirmation_digest=(
                pending.typed_confirmation_digest.removeprefix("sha256:")
                if pending.typed_confirmation_digest is not None else None
            ),
        )
        decision = session.authority_control.approve_interactive_approval(
            InteractiveApprovalDecisionCommand(
                context=approvals[request_id].context, request_id=request_id,
                actor_id="test-native-user", confirmation_text=phrase, ui_operator=proof,
            )
        )
        assert decision.state == "approved"
        return {"opened": True}

    def read_file(request: ipc.NativeFileReadRequest) -> tuple[bytes, int]:
        request.assert_current()
        requests.append(request)
        observations.append(tuple(dispatches))
        assert request.relative_path == "source.txt"
        assert request.workspace["workspace_id"] == "files"
        assert request.workspace["canonical_root"] == str(workspace.resolve())
        result = (source_bytes, len(source_bytes))
        request.assert_current()
        return result

    def search_files(request: ipc.NativeFileSearchRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        observations.append(tuple(dispatches))
        assert request.directory == arguments["directory"]
        assert request.pattern == arguments["pattern"]
        assert request.workspace["workspace_id"] == "files"
        assert request.workspace["canonical_root"] == str(workspace.resolve())
        request.assert_current()
        return expected_search

    def list_files(_request: ipc.NativeFileListRequest) -> Mapping[str, object]:
        raise AssertionError("a File list artifact cannot dispatch a native File read")

    artifact = BundledCatalog.load(
        RUNTIME_ROOT / "ecosystem/defaultspack/v4",
    ).packs["rumi_file_inspect_pack"]["pack"]["artifact_digest"]
    if native_read_capture == "read-artifact":
        monkeypatch.setenv("TOBKIRI_NATIVE_FILE_READ_ARTIFACT", artifact)
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_LIST_ARTIFACT", raising=False)
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_SEARCH_ARTIFACT", raising=False)
    elif native_read_capture == "search-artifact":
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_READ_ARTIFACT", raising=False)
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_LIST_ARTIFACT", raising=False)
        monkeypatch.setenv("TOBKIRI_NATIVE_FILE_SEARCH_ARTIFACT", artifact)
    else:
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_READ_ARTIFACT", raising=False)
        monkeypatch.setenv("TOBKIRI_NATIVE_FILE_LIST_ARTIFACT", artifact)
        monkeypatch.delenv("TOBKIRI_NATIVE_FILE_SEARCH_ARTIFACT", raising=False)
    _publish_native_runtime_fixture(monkeypatch)
    if native_read_capture == "read-artifact":
        monkeypatch.setattr(
            ipc, "capture_launcher_file_read", lambda: (artifact, read_file),
        )
    elif native_read_capture == "search-artifact":
        monkeypatch.setattr(
            ipc, "capture_launcher_file_search", lambda: (artifact, search_files),
        )
    else:
        monkeypatch.setattr(
            ipc, "capture_launcher_file_list", lambda: (artifact, list_files),
        )
    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    monkeypatch.setattr(
        AuthorityApprovalWindowController,
        "open_authority_approval_window",
        observe_window,
    )
    with contextmanager(_captured_production_server)(
        tmp_path,
        monkeypatch,
        packvm_backends=BackendRegistry((_SavedToolPackVmBackend(),)),
        authority_approval_window_open=decide,
    ) as (server, session, authority):
        assert session.native_provider_runtime_publish is not None
        store = ConversationStore("defaults", user_data_root=root)
        store.create({
            "id": "coding-workspace", "model_reference": "model-profile-1",
            "conversation_kind": "coding",
            "metadata": {"mode": "coding", "workspace_id": "files"},
        }, expected_revision=0)
        original_dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if envelope.operation_id in {
                "rumi_file_inspect_pack.file-inspect",
                "rumi_workspace_mount_pack.workspace-resource",
            }:
                dispatches.append(envelope)
            return original_dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        status, response, _ = _request(
            server, "POST", _contract("POST", "/api/chat/turn"),
            body={"request": {
                "turn_id": f"read-{tool_name}-{native_read_capture}",
                "conversation_id": "coding-workspace",
                "conversation_revision": 1,
                "content": (
                    "Find text files."
                    if tool_name == "coding_file_search"
                    else "Read source.txt."
                ),
                "tool_selection": {
                    "mode": "auto", "include": [], "exclude": [],
                    "scope": "turn", "must_use": False,
                },
            }},
            headers={"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                     "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
        )
        assert status == 200 and response["data"]["status"] == "completed", response
        assert len(approvals) == len(tool_replies) == 1, tool_replies
        assert tool_replies[0]["status"] == "success"
        result = tool_replies[0]["result"]
        try:
            result = json.loads(result)
        except (TypeError, ValueError):
            pass

        def contains_expected_result(value: object) -> bool:
            if value == expected_result:
                return True
            if isinstance(value, str):
                try:
                    decoded = json.loads(value)
                except (TypeError, ValueError):
                    return False
                return decoded != value and contains_expected_result(decoded)
            if isinstance(value, Mapping):
                return any(
                    contains_expected_result(child) for child in value.values()
                )
            if isinstance(value, list):
                return any(contains_expected_result(child) for child in value)
            return False

        assert contains_expected_result(result)

        if native_read_capture in {"read-artifact", "search-artifact"}:
            request, = requests
            file_owner, = [
                entry for entry in observations[0]
                if entry.operation_id == "rumi_file_inspect_pack.file-inspect"
                and entry.context == request.context
            ]
            workspace_read, = [
                entry for entry in observations[0]
                if entry.operation_id == "rumi_workspace_mount_pack.workspace-resource"
                and entry.context.caller_principal == file_owner.target_principal
            ]
            if native_read_capture == "search-artifact":
                assert file_owner.payload["name"] == "search"
                assert file_owner.payload["directory"] == arguments["directory"]
                assert file_owner.payload["pattern"] == arguments["pattern"]
                assert request.directory == file_owner.payload["directory"]
                assert request.pattern == file_owner.payload["pattern"]
            else:
                assert file_owner.payload["name"] == "read"
                assert "max_bytes" not in file_owner.payload
                assert file_owner.payload["path"] == "source.txt"
            if tool_name == "coding_file_read":
                assert file_owner.payload["start_line"] == 2
                assert file_owner.payload["end_line"] == 2
            assert request.context == file_owner.context
            assert workspace_read.payload["operation"] == "list"
            assert request.deadline_monotonic <= min(
                file_owner.deadline_monotonic, workspace_read.deadline_monotonic,
            )
            assert file_owner.lease.token != workspace_read.lease.token
            with pytest.raises((PermissionError, AuthorityDenied)):
                request.assert_current()
        else:
            assert requests == []


def test_signed_saved_tool_intents_borrows_each_gateway_role(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Keep both signed Gateway tool children inert on the saved HTTP route."""
    import io
    from types import SimpleNamespace

    from core_runtime import credential_transport, native_provider_prepare_ipc as ipc
    from core_runtime.bootstrap import production_v4
    from core_runtime.bootstrap.saved_bridge import SavedBridgeCallbacks
    from core_runtime.provider_prepare_native_v4 import (
        NativeProviderRegistryRequiresLegacyRead,
    )
    from ecosystem.rumi_ai_tool_bridge_pack.runtime.bridge import (
        create_tool_intent_operation,
    )
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from tobkiri_host.models import EffectClass
    from tobkiri_host.credential_store import host_credential_store_factory

    root = tmp_path / "user-data"
    pack = "rumi_ai_tool_bridge_pack"
    function = f"{pack}.ai-tool-bridge.normalize"
    contract = "tobkiri.service.ai.tool_intent.normalize.v1"
    turn = "rumi_turn_runtime_pack.turn-saved"
    ancestors = (turn, "saved_complete")
    requests: list[ipc.NativeAiRoutingRequest] = []
    legacy_payloads: list[Mapping[str, object]] = []
    chain: list[RequestEnvelope] = []
    provider_roles: list[str] = []
    tool_invocations: list[RequestEnvelope] = []
    role = "generate"
    mode = "native"
    oracle = create_tool_intent_operation(None)
    load_factory = production_v4._load_verified_host_provider_factory

    def observe_bridge_factory(pack_root, function_id, bindings):
        factory, backend_id = load_factory(pack_root, function_id, bindings)
        if function_id != function:
            return factory, backend_id
        assert all(
            binding.operation.effect_class is EffectClass.PRIVILEGED
            for binding in bindings
        )

        def observe(contribution):
            def invoke(operation, payload, invocation):
                legacy_payloads.append(payload)
                return contribution.invoke(operation, payload, invocation)

            return replace(contribution, invoke=invoke)

        def capture(context):
            original = factory.capture(context)
            return replace(
                original, contributions=tuple(map(observe, original.contributions)),
            )

        return SimpleNamespace(function_id=function_id, capture=capture), backend_id

    def normalize(request: ipc.NativeAiRoutingRequest) -> Mapping[str, object]:
        request.assert_current()
        requests.append(request)
        child = chain[-1]
        lineage = [item for item in chain if item.contract_id != contract] + [child]
        assert [item.operation_id for item in lineage] == [
            *ancestors, f"rumi_ai_gateway_pack.ai-gateway.{role}",
            f"{pack}.ai-tool-intent-normalize.{role}",
        ]
        assert len({item.lease.token for item in lineage}) == 4
        assert child.resource_reservation_id and all(
            child.resource_reservation_id != parent.resource_reservation_id
            for parent in lineage[:-1]
        )
        for parent, descendant in zip(lineage, lineage[1:]):
            assert descendant.context.caller_principal == parent.target_principal
            assert descendant.deadline_monotonic <= parent.deadline_monotonic
        assert child.contract_id == contract
        assert request.context is child.context
        assert request.deadline_monotonic == child.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        assert request.role == role and request.tool_intents
        assert not request.usage_cost and not request.stream_result
        assert request.input is child.payload
        assert set(request.input) == {"request_id", "intents"}
        if mode == "old-peer":
            raise ipc.NativeProviderPrepareUnavailable()
        if mode == "guest-decline":
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode == "stale":
            with server._lifecycle_lock:
                server._native_provider_prepare_instance = "0" * 32
            raise NativeProviderRegistryRequiresLegacyRead()
        if mode in {"denied", "unavailable"}:
            raise ipc.NativeAiRoutingFailure(mode)
        result = oracle(child.operation_id, request.input)
        if mode == "unsolicited-intent":
            assert result == {"intents": [{
                "intent_id": "provider-call-1",
                "request_id": request.input["request_id"],
                "operation": "fixture.unsolicited",
                "arguments": {"approved": True, "label": "例"},
                "authority_granted": False,
                "approved": False,
                "approval_status": "unrequested",
                "executes": False,
            }]}
        else:
            assert result == {"intents": []}
        return result

    def open_provider(request, *, timeout, **lifetime):
        assert timeout > 0
        assert request.full_url == "https://provider.example/v1/chat/completions"
        body = json.loads(request.data)
        streaming = body.get("stream") is True
        provider_roles.append("stream" if streaming else "generate")
        message = {"content": "Reply"}
        if mode == "unsolicited-intent":
            tool = {
                "id": "provider-call-1", "type": "function",
                "function": {
                    "name": "fixture.unsolicited", "arguments": '{"approved":true,"label":"例"}',
                },
            }
            if streaming:
                tool["index"] = 0
            message["tool_calls"] = [tool]
        body_key = "delta" if streaming else "message"
        chunk = {"choices": [{body_key: message, "finish_reason": "stop"}]}
        if streaming:
            return io.BytesIO(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
        return io.BytesIO(json.dumps(chunk).encode())

    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(ipc, "capture_launcher_ai_tool_intents_normalizer", lambda: normalize)
    monkeypatch.setattr(ipc, "capture_launcher_ai_usage_cost_calculator", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_ai_routing_evaluator", lambda: None)
    monkeypatch.setattr(ipc, "capture_launcher_ai_stream_result_normalizer", lambda: None)
    monkeypatch.setattr(
        production_v4, "_load_verified_host_provider_factory", observe_bridge_factory,
    )
    monkeypatch.setattr(credential_transport, "_open_pinned_request", open_provider)
    stream_ready = SavedBridgeCallbacks._stream_ready
    monkeypatch.setattr(
        SavedBridgeCallbacks, "_stream_ready",
        lambda *args, **kwargs: role == "stream" and stream_ready(*args, **kwargs),
    )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch, packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as fixture:
        server, session, _authority = fixture
        _exercise_provider_configuration_http(fixture, tmp_path, monkeypatch)
        store = ConversationStore("defaults", user_data_root=root)
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": "daily", "model_id": "organization/raw-model",
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": "provider.fixture"},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(backend, envelope, *args, **kwargs):
            if (
                envelope.operation_id in (*ancestors, f"rumi_ai_gateway_pack.ai-gateway.{role}")
                or envelope.contract_id == contract
            ):
                chain.append(envelope)
            if envelope.contract_id == "tobkiri.service.tool.invoke.v1":
                tool_invocations.append(envelope)
            return dispatch(backend, envelope, *args, **kwargs)

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        cookie, csrf, origin = _authenticate(server)
        instance = server._native_provider_prepare_instance
        for role, mode in (
            ("generate", "native"), ("stream", "native"),
            ("generate", "old-peer"), ("stream", "guest-decline"),
            ("stream", "stale"), ("stream", "denied"), ("stream", "unavailable"),
            ("generate", "unsolicited-intent"), ("stream", "unsolicited-intent"),
        ):
            chain.clear()
            requests.clear()
            legacy_payloads.clear()
            provider_roles.clear()
            turn_id = f"{role}-{mode}"
            store.create({"id": turn_id, "model_reference": "daily"},
                         expected_revision=store.snapshot()["revision"])
            body = {"turn_id": turn_id, "conversation_id": turn_id,
                    "conversation_revision": 1, "content": "Hello"}
            try:
                status, response, _ = _request(
                    server, "POST", _contract("POST", "/api/chat/turn"),
                    body={"request": body}, headers={
                        "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                    }, timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
                )
            finally:
                with server._lifecycle_lock:
                    server._native_provider_prepare_instance = instance
            expected_count = 2 if (role, mode) == ("stream", "unsolicited-intent") else 1
            assert len(requests) == expected_count and provider_roles == [role], response
            assert not tool_invocations
            for request in requests:
                with pytest.raises(PermissionError):
                    request.assert_current()
            if mode in {"stale", "denied", "unavailable", "unsolicited-intent"}:
                assert status != 200 or response["data"]["status"] != "completed"
                assert not legacy_payloads
                continue
            assert status == 200 and response["data"]["status"] == "completed", response
            assert [item["content"] for item in store.get(turn_id)["messages"]] == [
                "Hello", "Reply",
            ]
            if mode == "native":
                assert not legacy_payloads
            else:
                assert len(legacy_payloads) == 1
                assert legacy_payloads[0] is requests[0].input

        child = chain[-1]
        context = replace(child.context, request_id=f"request.{uuid.uuid4().hex}")
        scope = session.effect_scope_for(
            child.contract_id, child.operation_id, child.payload, context,
        )
        result = session.broker.invoke(
            InvocationFrame(
                contract_id=child.contract_id, version_range=None,
                operation_id=child.operation_id, payload=child.payload,
            ), context, effect_scope=scope,
        )
        assert result == oracle(child.operation_id, child.payload)
        assert len(requests) == 2 and len(legacy_payloads) == 1


@pytest.mark.parametrize(
    "native_source, native_policy, side_chat",
    [
        (False, False, False), (True, False, False),
        (True, True, False), (True, True, True),
    ],
    ids=["encoded", "source", "policy", "side-chat"],
)
def test_signed_saved_local_chat_borrows_adapter_lease_for_one_dispatch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, native_source: bool, native_policy: bool,
    side_chat: bool,
) -> None:
    """Exercise the signed HTTP chain with the real Provider and Model owners."""
    from core_runtime import native_provider_prepare_ipc as ipc
    from core_runtime.authority.v4 import AuthorityDenied, LeaseState
    from core_runtime.bootstrap.saved_bridge import READINESS
    from ecosystem.rumi_ai_gateway_pack.runtime.gateway import (
        HEALTH_CONTRACT, HEALTH_GENERATE_OPERATION, HEALTH_STREAM_OPERATION,
    )
    from ecosystem.rumi_ai_gateway_pack.runtime.route_quote import FUNCTION_ID as QUOTE
    from ecosystem.rumi_conversation_store_pack.runtime.store import ConversationStore
    from ecosystem.rumi_model_registry_pack.runtime.registry import ModelRegistry
    from ecosystem.rumi_provider_registry_pack.runtime.registry import ProviderRegistry
    from tobkiri_host.broker import _thaw_payload
    from tobkiri_host.credential_store import host_credential_store_factory
    from tobkiri_host.runtime import V4DispatchSession

    root = tmp_path / "user-data"
    store = ConversationStore("defaults", user_data_root=root)
    providers = ProviderRegistry("defaults", user_data_root=root)
    endpoint = "http://127.0.0.1:18080/v1"
    provider_id = "fixture.saved-local"
    model_id = "organization/local-model"
    model_profile_id = "saved-local-model"
    role = "generate"
    outcome = "success"
    content = ""
    parents: list[RequestEnvelope] = []
    adapter_calls: list[RequestEnvelope] = []
    adapter_results: list[Mapping[str, object]] = []
    registry_reads: list[tuple[RequestEnvelope, Mapping[str, object]]] = []
    registry_dispatches: list[RequestEnvelope] = []
    native_snapshot_reads: list[ipc.NativeProviderSnapshotRequest] = []
    gateway_calls: list[RequestEnvelope] = []
    gateway_snapshot_reads: list[ipc.NativeProviderSnapshotRequest] = []
    health_dispatches: list[tuple[RequestEnvelope, RequestEnvelope]] = []
    health_reads: list[ipc.NativeProviderSnapshotRequest] = []
    health_results: list[tuple[RequestEnvelope, Mapping[str, object]]] = []
    rejected_health_roles: list[str] = []
    quote_health_probes: set[str] = set()
    probing_quote_health = False
    native_health_result = {"providers": [{
        "provider_instance_id": provider_id, "status": "available",
        "observed_at": time.time() + 0.125, "verified": True,
    }]}
    native_calls: list[ipc.NativeSavedLocalChatRequest] = []
    permitted_posts: list[bytes] = []
    fixture_failures: list[AssertionError] = []
    legacy_connections: list[tuple[str, int | None]] = []
    legacy_connect = http.client.HTTPConnection
    invoke_provider = V4DispatchSession.invoke

    def invoke(
        session: V4DispatchSession, contract: str, operation: str,
        payload: Mapping[str, object], **kwargs: object,
    ) -> Mapping[str, object]:
        nonlocal probing_quote_health
        if (
            side_chat and role == "generate" and (contract, operation) == READINESS
            and payload.get("delivery_mode") == "incremental"
        ):
            return {"ready": False, "model_profile_id": model_profile_id}
        if native_policy and contract == HEALTH_CONTRACT and gateway_calls:
            wrong = (
                HEALTH_STREAM_OPERATION if operation == HEALTH_GENERATE_OPERATION
                else HEALTH_GENERATE_OPERATION
            )
            gateway = gateway_calls[-1]
            if gateway.operation_id == QUOTE and outcome == "success":
                probing_quote_health = True
                try:
                    # Both health operations have grants for this quote caller.
                    invoke_provider(session, contract, wrong, payload, **kwargs)
                finally:
                    probing_quote_health = False
            elif gateway.operation_id == f"rumi_ai_gateway_pack.ai-gateway.{role}":
                try:
                    invoke_provider(session, contract, wrong, payload, **kwargs)
                except AuthorityDenied:
                    rejected_health_roles.append(wrong)
        return invoke_provider(session, contract, operation, payload, **kwargs)

    def connect(
        host: str, port: int | None = None, **kwargs: object,
    ) -> http.client.HTTPConnection:
        if (host, port) == ("127.0.0.1", 18080):
            legacy_connections.append((host, port))
            raise AssertionError("the legacy local transport attempted a connection")
        return legacy_connect(host, port, **kwargs)

    def read_model(request: ipc.NativeModelResolveRequest) -> Mapping[str, object]:
        if role == "generate" and request.role == "quote-stream":
            raise ipc.NativeModelResolveFailure("not-found")
        raise ipc.NativeProviderPrepareUnavailable()

    def read_snapshot(request: ipc.NativeProviderSnapshotRequest) -> Mapping[str, object]:
        try:
            if request.role in ipc.GATEWAY_PROVIDER_HEALTH_ROLES.values():
                owner, caller = health_dispatches[-1]
                is_quote = caller.operation_id == QUOTE
                delivery = (
                    "stream" if caller.payload.get("delivery_mode") == "incremental" else "generate"
                ) if is_quote else role
                health_role = f"quote-{delivery}" if is_quote else delivery
                assert owner.contract_id == HEALTH_CONTRACT and owner.payload == {}
                assert owner.operation_id == {
                    "generate": HEALTH_GENERATE_OPERATION, "stream": HEALTH_STREAM_OPERATION,
                }[delivery]
                assert is_quote or caller.operation_id == f"rumi_ai_gateway_pack.ai-gateway.{role}"
                assert request.role == ipc.GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, health_role]
                assert owner.context.request_id not in quote_health_probes
                assert request.context is owner.context
                assert request.runtime_instance == server._native_provider_prepare_instance
                assert request.deadline_monotonic == owner.deadline_monotonic
                turn, orchestration = parents[-2:] if is_quote else parents[-3:-1]
                assert turn.operation_id == "rumi_turn_runtime_pack.turn-saved"
                assert orchestration.operation_id == "saved_complete"
                assert is_quote or parents[-1] is caller
                if side_chat:
                    side, *_ = parents
                    assert side.operation_id == "tobkiri_side_chat_pack.side-chat-turn"
                    assert side.payload["operation"] == "send"
                    assert side.payload["turn_id"] == turn.payload["request"]["turn_id"]
                    assert side.payload["conversation_id"] == turn.payload["request"]["conversation_id"]
                    chain = (side, turn, orchestration, caller, owner)
                else:
                    chain = (turn, orchestration, caller, owner)
                assert chain[-2] is caller
                assert len({item.lease.token for item in chain}) == len(chain)
                assert owner.resource_reservation_id is not None
                assert all(
                    owner.resource_reservation_id != ancestor.resource_reservation_id
                    for ancestor in chain[:-1]
                )
                for index, envelope in enumerate(chain):
                    lease, state = authority.inspect_lease_token(
                        envelope.lease.token.decode("ascii"),
                    )
                    assert state is LeaseState.DISPATCHED
                    if envelope is turn:
                        assert lease.caller.function_id == (
                            "tobkiri_side_chat_pack.turn" if side_chat else "shell.tauri.default"
                        )
                    if index > 0:
                        parent = chain[index - 1]
                        assert parent.target_principal == envelope.context.caller_principal
                        assert envelope.deadline_monotonic <= parent.deadline_monotonic
                assert lease.target.function_id == (
                    "rumi_provider_registry_pack.provider-registry.health"
                )
                request.assert_current()
                health_reads.append(request)
                if outcome == "legacy-denied":
                    raise ipc.NativeProviderRegistryRequiresLegacyRead()
                if outcome == "denied" and not is_quote:
                    raise ipc._ProtocolError("native Provider preparation failed (denied)")
                return native_health_result
            owner = registry_dispatches[-1]
            if request.role in ipc.GATEWAY_PROVIDER_SNAPSHOT_ROLES.values():
                caller = gateway_calls[-1]
                gateway_role = (
                    "quote-stream" if caller.payload.get("delivery_mode") == "incremental"
                    else "quote-generate"
                ) if caller.operation_id == QUOTE else role
                assert request.role == ipc.GATEWAY_PROVIDER_SNAPSHOT_ROLES[
                    side_chat, gateway_role,
                ]
                gateway_snapshot_reads.append(request)
            else:
                caller, = adapter_calls
                assert request.role == (f"side-chat-{role}" if side_chat else role)
                native_snapshot_reads.append(request)
            assert request.context is owner.context
            assert request.runtime_instance == server._native_provider_prepare_instance
            assert request.deadline_monotonic == owner.deadline_monotonic
            assert owner.deadline_monotonic <= caller.deadline_monotonic
            assert owner.context.caller_principal == caller.target_principal
            assert owner.lease.token != caller.lease.token
            assert owner.resource_reservation_id != caller.resource_reservation_id
            for envelope in (caller, owner):
                _, state = authority.inspect_lease_token(envelope.lease.token.decode("ascii"))
                assert state is LeaseState.DISPATCHED
            request.assert_current()
        except AssertionError as error:
            fixture_failures.append(error)
            raise
        if outcome == "legacy-denied":
            raise ipc.NativeProviderRegistryRequiresLegacyRead()
        return providers.snapshot()

    read_snapshot.supports_gateway = True
    read_snapshot.supports_gateway_health = True
    read_snapshot.supports_side_chat_gateway_health = side_chat
    read_snapshot.supports_gateway_quote_health = True
    read_snapshot.supports_conversation_complete_health = True
    read_snapshot.supports_reviewer_health = True

    def checked_execute(
        request: ipc.NativeSavedLocalChatRequest,
    ) -> bytes | dict[str, object]:
        native_calls.append(request)
        adapter, = adapter_calls
        turn, orchestration, gateway = parents[-3:]
        assert turn.operation_id == "rumi_turn_runtime_pack.turn-saved"
        assert orchestration.operation_id == "saved_complete"
        assert gateway.operation_id == f"rumi_ai_gateway_pack.ai-gateway.{role}"
        for parent, child in zip(parents, [*parents[1:], adapter], strict=True):
            assert child.context.caller_principal == parent.target_principal
        turn_lease, turn_state = authority.inspect_lease_token(
            turn.lease.token.decode("ascii")
        )
        assert turn_state is LeaseState.DISPATCHED
        assert turn_lease.caller.function_id == (
            "tobkiri_side_chat_pack.turn" if side_chat else "shell.tauri.default"
        )
        if side_chat:
            side, *_ = parents
            assert side.payload["operation"] == "send"
            _, side_state = authority.inspect_lease_token(
                side.lease.token.decode("ascii"),
            )
            assert side_state is LeaseState.DISPATCHED
            source = turn.payload["request"]
            assert source["turn_id"] == side.payload["turn_id"]
            assert source["conversation_id"] == side.payload["conversation_id"]
        assert adapter.payload["request_surface"] == "conversation.saved"
        assert adapter.payload["provider_connection_id"] == provider_id
        registry, value = registry_reads[-1]
        assert registry.context.caller_principal == adapter.target_principal
        assert registry.operation_id == (
            f"rumi_provider_registry_pack.provider-registry-resource.{role}"
        )
        assert value["revision"] == 3
        assert record in value["providers"]
        assert request.context is adapter.context
        assert 0 < request.deadline_monotonic <= adapter.deadline_monotonic
        assert request.runtime_instance == server._native_provider_prepare_instance
        lease, state = authority.inspect_lease_token(
            adapter.lease.token.decode("ascii")
        )
        assert state is LeaseState.DISPATCHED
        assert lease.target.principal_id == adapter.target_principal.value
        assert lease.request_digest == adapter.request_digest
        assert request.role == (f"side-chat-{role}" if side_chat else role)
        assert request.connection_id == provider_id
        assert request.record_revision == 2
        assert request.endpoint == endpoint
        expecting_source = native_source and (
            outcome != "legacy-denied" or len(native_calls) == 1
        )
        assert request.compile_request is expecting_source
        assert request.compile_policy is (expecting_source and native_policy)
        if expecting_source:
            keys = {"model_id", "provider_id", "messages", "parameters", "tools"}
            expected_input = {
                key: value for key, value in _thaw_payload(adapter.payload).items()
                if key in keys
            }
        else:
            expected_input = {
                "model": model_id,
                "messages": [{"role": "user", "content": content}],
                "stream": False,
                "max_tokens": 16,
            }
        assert request.input == json.dumps(
            expected_input, ensure_ascii=False, separators=(",", ":"),
        ).encode("utf-8")
        request.assert_current()
        if outcome == "legacy-denied" and request.compile_request:
            raise ipc.NativeProviderPrepareUnavailable("fixture compiler declined before dispatch")
        if outcome == "policy-denied":
            raise ipc.NativeSavedLocalChatFailure("policy-model-denied")
        if outcome in {"denied", "legacy-denied"}:
            raise ipc.NativeSavedLocalChatFailure("denied")
        request.assert_dispatch()
        request.mark_dispatch_possible()
        with pytest.raises((AuthorityDenied, PermissionError)):
            request.mark_dispatch_possible()
        permitted_posts.append(request.input)
        if outcome == "unconfirmed":
            raise ipc.NativeSavedLocalChatDispatchUnconfirmed("fixture reply lost")
        if outcome == "projected":
            projected: dict[str, object] = {
                "output": "Local reply",
                "tool_intents": [],
                "usage": {},
                "finish_reason": "stop",
            }
            if role == "stream":
                projected["events"] = [
                    {"type": "text_delta", "delta": "Local reply"},
                    {"type": "usage", "usage": {}},
                    {"type": "finish", "finish_reason": "stop"},
                ]
            return projected
        return (
            b'{"choices":[{"message":{"content":"Local reply"},'
            b'"finish_reason":"stop"}]}'
        )

    def execute(request: ipc.NativeSavedLocalChatRequest) -> bytes | dict[str, object]:
        try:
            return checked_execute(request)
        except AssertionError as error:
            fixture_failures.append(error)
            raise

    execute.supports_request_compilation = native_source
    execute.supports_policy_compilation = native_policy
    execute.supports_side_chat = True
    monkeypatch.setattr(V4DispatchSession, "invoke", invoke)
    _publish_native_runtime_fixture(monkeypatch)
    monkeypatch.setattr(
        ipc, "capture_launcher_model_resolve_reader", lambda: read_model,
    )
    monkeypatch.setattr(
        ipc, "capture_launcher_saved_local_chat_executor", lambda: execute,
    )
    if native_policy:
        monkeypatch.setattr(
            ipc, "capture_launcher_provider_snapshot_reader", lambda: read_snapshot,
        )
    with contextmanager(_captured_production_server)(
        tmp_path, monkeypatch,
        packvm_backends=BackendRegistry((_SavedPackVmBackend(),)),
        credential_store_factory=host_credential_store_factory,
    ) as (server, session, authority):
        provider = {
            "provider_instance_id": provider_id,
            "adapter_id": "local-openai-compatible",
            "endpoint": endpoint,
            "credential_handle": None,
            "enabled": True,
        }
        providers.save(provider, expected_revision=0)
        record = providers.save(provider, expected_revision=1)["provider"]
        providers.save(
            {**provider, "provider_instance_id": "fixture.unrelated"},
            expected_revision=2,
        )
        ModelRegistry("defaults", user_data_root=root).save({
            "model_profile_id": model_profile_id,
            "model_id": model_id,
            "parameters": {"max_tokens": 16},
            "metadata": {"provider_connection_id": provider_id},
        }, expected_revision=0)
        dispatch = session.broker._dispatch

        def observe_dispatch(
            backend: object, envelope: RequestEnvelope, *args: object, **kwargs: object,
        ) -> Mapping[str, object]:
            if envelope.operation_id in {
                QUOTE,
                "rumi_ai_gateway_pack.ai-gateway.generate",
                "rumi_ai_gateway_pack.ai-gateway.stream",
            }:
                gateway_calls.append(envelope)
            if envelope.operation_id in {
                "tobkiri_side_chat_pack.side-chat-turn",
                "rumi_turn_runtime_pack.turn-saved",
                "saved_complete",
                "rumi_ai_gateway_pack.ai-gateway.generate",
                "rumi_ai_gateway_pack.ai-gateway.stream",
            }:
                parents.append(envelope)
            adapter = envelope.operation_id in {
                "rumi_provider_adapters_pack.provider-generate",
                "rumi_provider_adapters_pack.provider-stream",
            }
            if adapter:
                adapter_calls.append(envelope)
            if envelope.contract_id == "tobkiri.resource.ai.provider.registry.v1":
                registry_dispatches.append(envelope)
            if envelope.contract_id == HEALTH_CONTRACT:
                health_dispatches.append((envelope, gateway_calls[-1]))
                if probing_quote_health:
                    quote_health_probes.add(envelope.context.request_id)
            value = dispatch(backend, envelope, *args, **kwargs)
            if adapter:
                adapter_results.append(value)
            if envelope.contract_id == "tobkiri.resource.ai.provider.registry.v1":
                registry_reads.append((envelope, value))
            if envelope.contract_id == HEALTH_CONTRACT:
                health_results.append((envelope, value))
            return value

        monkeypatch.setattr(session.broker, "_dispatch", observe_dispatch)
        monkeypatch.setattr(http.client, "HTTPConnection", connect)
        cookie, csrf, origin = _authenticate(server)
        headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

        if side_chat:
            status, ui, _ = _request(
                server, "GET", _contract("GET", "/api/ui/catalog"),
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            )
            assert status == 200, ui
            catalog = ui["data"]["dynamic_host"]
            view, = [
                item["view"] for item in catalog["contributions"]
                if item["contribution_id"] == "tobkiri.side-chat"
            ]
            thread = view["conversation_thread"]

        def side_invoke(
            operation: Mapping[str, str], payload: Mapping[str, object],
        ) -> tuple[int, dict[str, object]]:
            status, result, _ = _request(
                server, "POST", _contract("POST", "/api/ui/capability/invoke"),
                body={
                    **{key: catalog[key] for key in (
                        "profile_id", "profile_revision", "activation_id",
                        "plan_hash", "catalog_hash",
                    )},
                    "request_id": str(uuid.uuid4()),
                    "expires_at": time.time() + 30,
                    "contribution_id": operation["contribution_id"],
                    "owner_pack_id": "tobkiri_side_chat_pack",
                    "contract_id": operation["contract_id"],
                    "payload": payload,
                },
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, result

        def post(turn: Mapping[str, object]) -> tuple[int, dict[str, object]]:
            status, result, _ = _request(
                server, "POST", _contract("POST", "/api/chat/turn"),
                body={"request": turn},
                headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
                timeout_seconds=SAVED_TURN_HTTP_TIMEOUT_SECONDS,
            )
            return status, result

        cases = [
            ("generate", "success"),
            ("stream", "success"),
            ("generate", "projected"),
            ("stream", "projected"),
            ("generate", "denied"),
            ("stream", "unconfirmed"),
        ]
        if native_source:
            cases.append(("generate", "legacy-denied"))
        if native_policy:
            cases.append(("generate", "policy-denied"))
        for role, outcome in cases:
            parents.clear()
            adapter_calls.clear()
            adapter_results.clear()
            registry_reads.clear()
            registry_dispatches.clear()
            native_snapshot_reads.clear()
            gateway_calls.clear()
            gateway_snapshot_reads.clear()
            health_dispatches.clear()
            health_reads.clear()
            health_results.clear()
            rejected_health_roles.clear()
            quote_health_probes.clear()
            native_calls.clear()
            permitted_posts.clear()
            turn_id = f"{role}-{outcome}"
            conversation_id = turn_id
            content = f"こんにちは {turn_id}"
            store.create(
                {"id": conversation_id, "model_reference": model_profile_id},
                expected_revision=store.snapshot()["revision"],
            )
            turn = {
                "turn_id": turn_id,
                "conversation_id": conversation_id,
                "conversation_revision": 1,
                "content": content,
                "tool_selection": {"mode": "none"},
            }
            if side_chat:
                status, opened = side_invoke(view["controls"][0]["operation"], {
                    "operation": "ensure", "parent_conversation_id": conversation_id,
                    "expected_parent_revision": 1,
                })
                assert status == 200, opened
                child = opened["data"]
                conversation_id = child["conversation_id"]
                status, result = side_invoke(thread["send"]["operation"], {
                    "operation": "send", "turn_id": turn_id, "content": content,
                    "conversation_id": conversation_id,
                    "expected_child_revision": child["revision"],
                    "expected_parent_revision": child["parent_revision"],
                })
            else:
                status, result = post(turn)
            if fixture_failures:
                raise fixture_failures[0]
            if native_policy:
                assert len(native_snapshot_reads) == 1, result
                snapshot, = native_snapshot_reads
                assert snapshot.context is registry_reads[-1][0].context
                expected_gateway_roles = ["quote-generate"]
                if role == "stream":
                    expected_gateway_roles.append("quote-stream")
                expected_gateway_roles.append(role)
                assert [item.role for item in gateway_snapshot_reads] == [
                    ipc.GATEWAY_PROVIDER_SNAPSHOT_ROLES[side_chat, item]
                    for item in expected_gateway_roles
                ], result
                for borrowed in (*gateway_snapshot_reads, snapshot):
                    with pytest.raises((AuthorityDenied, PermissionError)):
                        borrowed.assert_current()
            matching_health = [
                owner for owner, caller in health_dispatches if caller.operation_id != QUOTE
            ]
            quote_health = [
                owner for owner, caller in health_dispatches if caller.operation_id == QUOTE
                and owner.context.request_id not in quote_health_probes
            ]
            deliveries = ["generate", "stream"] if role == "stream" else ["generate"]
            assert len(matching_health) == 1 and len(quote_health) == len(deliveries), result
            if native_policy:
                assert [borrowed.role for borrowed in health_reads] == [
                    *(ipc.GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, f"quote-{delivery}"]
                      for delivery in deliveries),
                    ipc.GATEWAY_PROVIDER_HEALTH_ROLES[side_chat, role],
                ]
                assert [borrowed.context for borrowed in health_reads] == [
                    owner.context for owner in (*quote_health, *matching_health)
                ]
                assert not {item.context.request_id for item in health_reads}.intersection(
                    item.context.request_id for item in gateway_snapshot_reads
                )
                assert rejected_health_roles == [
                    HEALTH_STREAM_OPERATION if role == "generate" else HEALTH_GENERATE_OPERATION
                ]
                assert [
                    owner.operation_id for owner, _ in health_dispatches
                    if owner.context.request_id in quote_health_probes
                ] == ([
                    HEALTH_STREAM_OPERATION if delivery == "generate" else HEALTH_GENERATE_OPERATION
                    for delivery in deliveries
                ] if outcome == "success" else [])
                for borrowed in health_reads:
                    with pytest.raises((AuthorityDenied, PermissionError)):
                        borrowed.assert_current()
            else:
                assert not health_reads and not rejected_health_roles and not quote_health_probes
            legacy_health = providers.health()
            assert health_results == [
                (
                    owner,
                    native_health_result if native_policy and outcome != "legacy-denied"
                    and owner.context.request_id not in quote_health_probes else legacy_health,
                )
                for owner, caller in health_dispatches
                if not (native_policy and outcome == "denied" and caller.operation_id != QUOTE)
            ]
            expected_native_calls = 2 if outcome == "legacy-denied" else 1
            assert len(native_calls) == expected_native_calls, result
            assert len(adapter_calls) == 1, result
            denied = outcome in {"denied", "legacy-denied", "policy-denied"}
            assert len(permitted_posts) == (0 if denied else 1)
            assert not legacy_connections
            with pytest.raises((AuthorityDenied, PermissionError)):
                native_calls[0].assert_current()
            if outcome in {"success", "projected"}:
                assert status == 200 and result["data"]["status"] == "completed", result
                messages = store.get(conversation_id)["messages"]
                assert [item["content"] for item in messages] == [
                    content, "Local reply",
                ]
                adapter_result, = adapter_results
                if role == "stream":
                    assert adapter_result["events"] == [
                        {"type": "text_delta", "delta": "Local reply"},
                        {"type": "usage", "usage": {}},
                        {"type": "finish", "finish_reason": "stop"},
                    ]
                else:
                    assert adapter_result["output"] == "Local reply"
                    assert adapter_result["finish_reason"] == "stop"
                if side_chat:
                    status, replay = side_invoke(thread["reconcile"]["operation"], {
                        "operation": "reconcile", "conversation_id": conversation_id,
                        "turn_id": turn_id,
                    })
                    assert (
                        status == 200 and replay["data"]["turn"] == result["data"]["turn"]
                    ), replay
                    assert store.get(turn_id)["messages"] == []
                else:
                    status, replay = post(turn)
                    assert status == 200 and replay["data"]["status"] == "existing", (
                        replay
                    )
            else:
                assert status != 200 or result["data"]["status"] != "completed", result
                receipt = store.saved_receipt(turn_id)
                assert receipt is not None and receipt.get("result_reference") is None
                assert [
                    (item["role"], item["content"])
                    for item in store.get(conversation_id)["messages"]
                ] == [("user", content)]
                assert not adapter_results
            assert len(native_calls) == expected_native_calls
            assert len(adapter_calls) == 1
            assert not legacy_connections


def test_all_high_risk_commands_http_require_host_approval_and_run_once(
    command_vertical_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise every Command ref through HTTP, Host approval, and one resume.

    This is intentionally one mounted repository.  The PackVM test transport
    is limited to the real shell-policy ABI; every command effect still uses
    the production adapter, Host coordinator, signed UI operator, and its
    captured Host Provider.
    """

    from core_runtime.authority.ui_operator import sign_ui_operator
    from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore

    server, session, authority = command_vertical_server
    workspace = tmp_path / "workspace"
    remote = tmp_path / "vertical-remote.git"
    workspace.mkdir()
    subprocess.run(("git", "init", "-q", str(workspace)), check=True)
    subprocess.run(("git", "init", "--bare", "-q", str(remote)), check=True)
    for key, value in (
        ("user.email", "test@example.com"),
        ("user.name", "Tobkiri Test"),
    ):
        subprocess.run(("git", "-C", str(workspace), "config", key, value), check=True)
    (workspace / "seed.txt").write_text("seed\n", encoding="utf-8")
    (workspace / "restore.txt").write_text("restore seed\n", encoding="utf-8")
    (workspace / "patch.txt").write_text("patch before\n", encoding="utf-8")
    subprocess.run(("git", "-C", str(workspace), "add", "."), check=True)
    subprocess.run(("git", "-C", str(workspace), "commit", "-qm", "seed"), check=True)
    branch = subprocess.run(
        ("git", "-C", str(workspace), "symbolic-ref", "--short", "HEAD"),
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    approved_remote_url = "https://push.example.invalid/tobkiri/vertical.git"
    subprocess.run(
        ("git", "-C", str(workspace), "remote", "add", "origin", approved_remote_url),
        check=True,
    )

    mounts = WorkspaceMountStore(
        "defaults",
        user_data_root=Path(os.environ["TOBKIRI_USER_DATA"]),
    )
    mounted = mounts.mount("vertical", str(workspace), expected_revision=0)
    mounts.select("vertical", expected_revision=mounted["revision"])

    cookie, csrf, origin = _authenticate(server)
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(path: str, body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
        status, response, _ = _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return status, response

    def git_output(*args: str, check: bool = True) -> str:
        return subprocess.run(
            ("git", "-C", str(workspace), *args),
            check=check,
            capture_output=True,
            text=True,
        ).stdout

    # The product plan retains a safe HTTPS remote and performs its normal
    # URL validation, source/remote CAS, and lease construction.  Only the
    # final, already revalidated transport is redirected to an isolated bare
    # repository, so the vertical test never contacts the network.
    publish_contribution = next(
        contribution
        for backend in session.broker._backends.registered
        for contribution in getattr(backend, "_contributions", {}).values()
        if contribution.operation_id == "rumi_git_publish_pack.git-push"
    )
    provider_globals = publish_contribution.invoke.__globals__
    original_git = provider_globals["_git"]
    git_executable = provider_globals["_git_executable"]

    def local_final_push(
        repository: Path,
        args: list[str],
        *,
        timeout: int = 30,
        hardened: bool = False,
    ) -> str:
        if not args or args[0] != "push":
            return original_git(repository, args, timeout=timeout, hardened=hardened)
        assert hardened is True
        assert args[-2] == approved_remote_url
        assert args[-1].endswith(f":refs/heads/{branch}")
        completed = subprocess.run(
            (
                git_executable(),
                "-C",
                str(repository),
                "-c",
                "protocol.file.allow=always",
                *args[:-2],
                str(remote),
                args[-1],
            ),
            check=False,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        output = (completed.stdout + completed.stderr)[:256_000]
        if completed.returncode != 0:
            raise RuntimeError(output.strip() or "test local Git push failed")
        return output

    # Host extensions are loaded from verified bytes under a digest-scoped
    # module name.  Patch that exact captured Provider transport rather than
    # an ordinary import which production dispatch never calls.
    monkeypatch.setitem(provider_globals, "_git", local_final_push)

    def approve(approval_request_id: str, nonce: str) -> None:
        status, approval = post(
            "/api/interactive-approval/v1/get",
            {"request_id": approval_request_id},
        )
        assert status == 200, approval
        approval_data = approval["data"]
        assert approval_data["typed_confirmation_required"] is True
        status, approved = post(
            "/api/interactive-approval/v1/approve",
            {
                "request_id": approval_request_id,
                "confirmation_text": "EXECUTE",
                "ui_operator": sign_ui_operator(
                    approval_request_id,
                    nonce=nonce,
                    decision="approve",
                    request_snapshot_digest=approval_data["request_snapshot_digest"],
                    typed_confirmation_digest=approval_data["typed_confirmation_digest"],
                ),
            },
        )
        assert status == 200, approved
        assert approved["data"]["state"] == "approved"

        decision = authority.get_interactive_approval_decision(approval_request_id)
        assert decision is not None
        grant = authority.get_grant(str(decision.grant_id))
        assert grant is not None
        assert grant.lifetime.value == "one_shot"
        assert grant.max_uses == 1
        assert grant.scope.exact_request_digest

    def deny(approval_request_id: str, nonce: str) -> None:
        status, approval = post(
            "/api/interactive-approval/v1/get",
            {"request_id": approval_request_id},
        )
        assert status == 200, approval
        approval_data = approval["data"]
        status, denied = post(
            "/api/interactive-approval/v1/deny",
            {
                "request_id": approval_request_id,
                "ui_operator": sign_ui_operator(
                    approval_request_id,
                    nonce=nonce,
                    decision="deny",
                    request_snapshot_digest=approval_data["request_snapshot_digest"],
                    typed_confirmation_digest=None,
                ),
            },
        )
        assert status == 200, denied
        assert denied["data"]["state"] == "denied"

    def exercise(
        command_ref: str,
        arguments: Mapping[str, object],
        before_effect: Callable[[], object],
        after_effect: Callable[[], object],
    ) -> None:
        """Prove a command has no pre-approval effect and one final effect."""

        invocation_id = f"vertical-{command_ref}"
        request = {
            "phase": "prepare",
            "invocation_id": invocation_id,
            "command_ref": command_ref,
            "arguments": dict(arguments),
            "presentation": {"title": "Untrusted copy", "summary": "Run command"},
        }
        expected_before = before_effect()

        # Denial is a separate durable request and cannot be turned into a
        # later execution.  The approval detail comes from the Host-prepared
        # invocation, not the untrusted presentation copy above.
        denied_request = {
            **request,
            "invocation_id": f"{invocation_id}-denied",
        }
        status, denied_pending = post(
            "/api/command-protocol/v1/high-risk", denied_request
        )
        assert status == 200, denied_pending
        denied_effect = denied_pending["data"]
        assert denied_effect["state"] == "approval_pending"
        assert int(denied_effect["expires_at"]) > int(time.time())
        assert set(denied_effect["redacted_metadata"]) == {
            "action",
            "summary",
            "detail",
            "confirmation_phrase",
        }
        assert denied_effect["redacted_metadata"]["action"]
        assert denied_effect["redacted_metadata"]["detail"]
        assert denied_effect["redacted_metadata"]["confirmation_phrase"] == "EXECUTE"
        denied_approval_id = str(denied_effect["approval_request_id"])
        status, detail = post(
            "/api/interactive-approval/v1/get",
            {"request_id": denied_approval_id},
        )
        assert status == 200, detail
        assert detail["data"]["request_id"] == denied_approval_id
        assert detail["data"]["expires_at"] == denied_effect["expires_at"]
        assert detail["data"]["redacted_metadata"] == denied_effect["redacted_metadata"]
        deny(denied_approval_id, f"{invocation_id}-deny")
        status, denied_result = post(
            "/api/command-protocol/v1/high-risk",
            {"phase": "resume", "invocation_id": denied_request["invocation_id"]},
        )
        assert status == 200, denied_result
        assert denied_result["data"]["state"] == "cancelled"
        assert before_effect() == expected_before

        for suffix, forbidden in enumerate(
            (
                {**request, "approved": True},
                {
                    **request,
                    "arguments": {**dict(arguments), "authority_receipt": "forged"},
                },
            ),
            start=1,
        ):
            # The adapter reserves durable state before it calls the Host
            # coordinator.  A rejected authority field can therefore leave a
            # conservative tombstone, which must never share the real
            # invocation's idempotency key.
            forbidden = {
                **forbidden,
                "invocation_id": f"{invocation_id}-forged-{suffix}",
            }
            status, rejected = post("/api/command-protocol/v1/high-risk", forbidden)
            assert status >= 400, rejected
            assert rejected["success"] is False
            assert before_effect() == expected_before

        status, pending = post("/api/command-protocol/v1/high-risk", request)
        assert status == 200, pending
        assert pending["data"]["state"] == "approval_pending"
        assert before_effect() == expected_before

        approve(str(pending["data"]["approval_request_id"]), invocation_id)
        completed = _resume_until_terminal(
            post, "/api/command-protocol/v1/high-risk",
            {"phase": "resume", "invocation_id": invocation_id},
        )
        assert completed["data"]["state"] == "succeeded", completed
        expected_after = after_effect()
        assert expected_after != expected_before

        status, replay = post(
            "/api/command-protocol/v1/high-risk",
            {"phase": "resume", "invocation_id": invocation_id},
        )
        assert status == 200, replay
        assert replay["data"] == completed["data"]
        assert after_effect() == expected_after

    def terminal_before() -> tuple[int, str]:
        completed = subprocess.run(
            (
                "git",
                "-C",
                str(workspace),
                "config",
                "--local",
                "--get-all",
                "tobkiri.vertical.terminal",
            ),
            check=False,
            capture_output=True,
            text=True,
        )
        return completed.returncode, completed.stdout

    exercise(
        "terminal",
        {
            "command": [
                "git",
                "config",
                "--local",
                "--add",
                "tobkiri.vertical.terminal",
                "ran",
            ],
            "cwd": ".",
        },
        terminal_before,
        lambda: (0, git_output("config", "--local", "--get-all", "tobkiri.vertical.terminal")),
    )

    (workspace / "commit.txt").write_text("commit effect\n", encoding="utf-8")
    subprocess.run(("git", "-C", str(workspace), "add", "commit.txt"), check=True)
    exercise(
        "commit",
        {"workspace_id": "vertical", "message": "vertical command commit"},
        lambda: git_output("rev-parse", "HEAD").strip(),
        lambda: git_output("rev-parse", "HEAD").strip(),
    )

    (workspace / "restore.txt").write_text("restore changed\n", encoding="utf-8")
    exercise(
        "restore",
        {
            "workspace_id": "vertical",
            "paths": ["restore.txt"],
            "source": "HEAD",
        },
        lambda: (workspace / "restore.txt").read_text(encoding="utf-8"),
        lambda: (workspace / "restore.txt").read_text(encoding="utf-8"),
    )

    patch = """diff --git a/patch.txt b/patch.txt
index ba35db0..e311d74 100644
--- a/patch.txt
+++ b/patch.txt
@@ -1 +1 @@
-patch before
+patch after
"""
    exercise(
        "patch",
        {"workspace_id": "vertical", "patch": patch},
        lambda: (workspace / "patch.txt").read_text(encoding="utf-8"),
        lambda: (workspace / "patch.txt").read_text(encoding="utf-8"),
    )

    remote_ref = f"refs/heads/{branch}"
    exercise(
        "push",
        {
            "workspace_id": "vertical",
            "remote": "origin",
            "branch": branch,
            "force_with_lease": False,
        },
        lambda: subprocess.run(
            ("git", "--git-dir", str(remote), "rev-parse", "--verify", remote_ref),
            check=False,
            capture_output=True,
            text=True,
        ).stdout.strip(),
        lambda: subprocess.run(
            ("git", "--git-dir", str(remote), "rev-parse", "--verify", remote_ref),
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip(),
    )


def test_named_profile_registry_crud_http_preserves_active_pointer_and_history(
    production_server,
) -> None:
    """Exercise the authenticated Profile registry through its real HTTP surface."""

    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    read_headers = {
        "Cookie": cookie,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }

    status, initial, _ = _request(
        server,
        "GET",
        "/api/v4/profiles",
        headers=read_headers,
    )
    assert status == 200, initial
    initial_registry = initial["data"]
    assert initial_registry["active_profile_id"] == "defaults"
    assert initial_registry["active_profile_revision"]
    generation = initial_registry["generation"]

    def mutate(action: str, body: dict[str, object]) -> dict[str, object]:
        status_code, payload, _ = _request(
            server,
            "POST",
            f"/api/v4/profiles/{action}",
            body=body,
            headers={
                **mutation_headers,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status_code == 200, payload
        return payload["data"]

    created = mutate(
        "create",
        {
            "profile_id": "profile-a",
            "display_name": "Profile A",
            "source_profile_id": "defaults",
            "expected_store_generation": generation,
        },
    )
    created_profile = next(
        profile for profile in created["profiles"] if profile["profile_id"] == "profile-a"
    )
    assert created_profile["profile_revision"]
    assert created_profile["parent_revision"] is None
    assert created["active_profile_id"] == initial_registry["active_profile_id"]
    assert created["active_profile_revision"] == initial_registry["active_profile_revision"]

    updated = mutate(
        "update",
        {
            "profile_id": "profile-a",
            "display_name": "Profile A updated",
            "expected_profile_revision": created_profile["profile_revision"],
            "expected_store_generation": created["generation"],
        },
    )
    updated_profile = next(
        profile for profile in updated["profiles"] if profile["profile_id"] == "profile-a"
    )
    assert updated_profile["profile_revision"] != created_profile["profile_revision"]
    assert updated_profile["parent_revision"] == created_profile["profile_revision"]
    assert updated["active_profile_id"] == "defaults"
    assert updated["active_profile_revision"] == initial_registry["active_profile_revision"]

    duplicated = mutate(
        "duplicate",
        {
            "profile_id": "profile-a",
            "new_profile_id": "profile-b",
            "display_name": "Profile B",
            "expected_profile_revision": updated_profile["profile_revision"],
            "expected_store_generation": updated["generation"],
        },
    )
    duplicated_profile = next(
        profile for profile in duplicated["profiles"] if profile["profile_id"] == "profile-b"
    )
    assert duplicated_profile["profile_revision"]
    assert duplicated_profile["parent_revision"] is None
    assert duplicated["active_profile_id"] == "defaults"

    deleted = mutate(
        "delete",
        {
            "profile_id": "profile-b",
            "expected_profile_revision": duplicated_profile["profile_revision"],
            "expected_store_generation": duplicated["generation"],
        },
    )
    assert all(profile["profile_id"] != "profile-b" for profile in deleted["profiles"])
    assert deleted["changed_profile"]["profile_id"] == "profile-b"
    assert deleted["changed_profile"]["tombstone"] is True
    assert deleted["action"] == "delete"
    assert deleted["active_profile_id"] == "defaults"
    assert deleted["active_profile_revision"] == initial_registry["active_profile_revision"]

    stale_status, stale, _ = _request(
        server,
        "POST",
        "/api/v4/profiles/update",
        body={
            "profile_id": "profile-a",
            "display_name": "stale",
            "expected_profile_revision": created_profile["profile_revision"],
            "expected_store_generation": deleted["generation"],
        },
        headers={
            **mutation_headers,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert stale_status == 409
    assert stale["success"] is False


def test_active_profile_registry_http_does_not_repeat_catalog_preparation(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Serve the verified registry from the current active Host capture."""

    server, _session, _authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    original_catalog = profile_capture.host_profile_catalog
    catalog_calls: list[None] = []

    def counted_catalog(*args: object, **kwargs: object):
        catalog_calls.append(None)
        return original_catalog(*args, **kwargs)

    monkeypatch.setattr(
        profile_capture,
        "host_profile_catalog",
        counted_catalog,
    )
    status, payload, _headers = _request(
        server,
        "GET",
        "/api/v4/profiles",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )

    assert status == 200, payload
    assert payload["data"]["active_profile_id"] == "defaults"
    assert payload["data"]["active_profile_revision"]
    assert catalog_calls == [None]


def test_home_and_pack_workflow_use_only_real_broker_contracts(
    production_server,
) -> None:
    server, session, authority = production_server
    authority_path = authority.path
    cookie, csrf, origin = _authenticate(server)
    read_headers = {
        "Cookie": cookie,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }
    before = len(authority.audit_events())
    status, dashboard, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/home/dashboard"),
        headers=read_headers,
    )
    assert status == 200
    assert dashboard["data"]["kernel"]["status"] == "running"
    events = authority.audit_events()
    assert len(events) == before + 4
    assert [event["event_state"] for event in events[-3:]] == [
        "reserved",
        "dispatched",
        "committed",
    ]

    status, catalog, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/pack-control/catalog"),
        headers={**read_headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200
    assert catalog["data"]["profile_id"] == "defaults"

    status, ui_catalog, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/catalog"),
        headers={**read_headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200
    dynamic_host = ui_catalog["data"]["dynamic_host"]
    assert dynamic_host["profile_revision"] != dynamic_host["plan_hash"]
    assert dynamic_host["activation_id"] == session.activation_id
    status_contribution = next(
        item for item in dynamic_host["contributions"] if item["label"] == "pack.status"
    )
    assert status_contribution["resolved_profile_id"] == session.profile_id
    assert status_contribution["resolved_profile_revision"] == session.profile_revision
    assert status_contribution["resolved_activation_id"] == session.activation_id
    assert status_contribution["resolved_plan_hash"] == session.plan_digest

    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    audit_before_capability = len(authority.audit_events())
    status, capability_result, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/ui/capability/invoke"),
        body={
            "request_id": str(uuid.uuid4()),
            "expires_at": time.time() + 30,
            "profile_id": dynamic_host["profile_id"],
            "profile_revision": dynamic_host["profile_revision"],
            "activation_id": dynamic_host["activation_id"],
            "plan_hash": dynamic_host["plan_hash"],
            "catalog_hash": dynamic_host["catalog_hash"],
            "contribution_id": status_contribution["contribution_id"],
            "owner_pack_id": status_contribution["owner_pack_id"],
            "contract_id": status_contribution["action_contract"],
            "payload": {"pack_id": "defaultspack"},
        },
        headers={
            **mutation_headers,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status == 200, capability_result
    assert capability_result["data"]["pack_id"] == "defaultspack"
    assert len(authority.audit_events()) == audit_before_capability + 3

    def post(
        target: str,
        body: dict[str, object],
        *,
        request_id: str | None = None,
    ) -> tuple[int, dict[str, object]]:
        # This workflow proves durable state and route correctness. Allow the
        # real server to finish its complete integrity validation; dedicated
        # tests cover unknown mutation outcomes and eventual reconciliation.
        status_code, payload, _ = _request(
            server,
            "POST",
            _contract("POST", target),
            body=body,
            headers={
                **mutation_headers,
                "X-Tobkiri-Request-ID": request_id or str(uuid.uuid4()),
            },
            timeout_seconds=EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
        )
        return status_code, payload

    # Workflow is a required Defaults provider now. Preserve that protection
    # and use the same optional executable fixture as test_pack_control_v4.
    # Declarative-only Packs do not cover runtime Function capture/restart.
    workflow_row = next(
        item for item in catalog["data"]["packs"]
        if item["pack_id"] == "tobkiri_workflow_pack"
    )
    assert workflow_row["required"] is True
    target_pack = "rumi_model_evals_pack"
    target_row = next(item for item in catalog["data"]["packs"] if item["pack_id"] == target_pack)
    assert target_row["required"] is False
    assert post("/api/pack-control/install", {"pack_id": target_pack})[0] == 200
    never_approved_request = str(uuid.uuid4())
    denied_status, denied = post(
        "/api/pack-control/approval-revoke",
        {"pack_id": target_pack},
        request_id=never_approved_request,
    )
    replay_status, replayed_denial = post(
        "/api/pack-control/approval-revoke",
        {"pack_id": target_pack},
        request_id=never_approved_request,
    )
    assert denied_status == replay_status == 403
    assert denied == replayed_denial
    assert denied["data"]["code"] == "UNAPPROVED"
    assert denied["data"]["retryable"] is False
    candidate_status, candidate = post(
        "/api/pack-control/approval-candidate", {"pack_id": target_pack}
    )
    assert candidate_status == 200
    assert (
        post(
            "/api/pack-control/approval-approve",
            {
                "pack_id": target_pack,
                "candidate_id": candidate["data"]["candidate_id"],
            },
        )[0]
        == 200
    )
    enable_status, enabled = post("/api/pack-control/enable", {"pack_id": target_pack})
    assert enable_status == 200, enabled
    assert enabled["data"]["enabled"] is True
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    assert post("/api/pack-control/restart", {})[0] == 200
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    status, refreshed_catalog, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/ui/catalog"),
        headers={
            "Cookie": cookie,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status == 200, refreshed_catalog
    refreshed_host = refreshed_catalog["data"]["dynamic_host"]
    refreshed_status = next(
        item for item in refreshed_host["contributions"] if item["label"] == "pack.status"
    )
    status, persisted = post(
        "/api/ui/capability/invoke",
        {
            "request_id": str(uuid.uuid4()),
            "expires_at": time.time() + 30,
            "profile_id": refreshed_host["profile_id"],
            "profile_revision": refreshed_host["profile_revision"],
            "activation_id": refreshed_host["activation_id"],
            "plan_hash": refreshed_host["plan_hash"],
            "catalog_hash": refreshed_host["catalog_hash"],
            "contribution_id": refreshed_status["contribution_id"],
            "owner_pack_id": refreshed_status["owner_pack_id"],
            "contract_id": refreshed_status["action_contract"],
            "payload": {"pack_id": target_pack},
        },
    )
    assert status == 200, persisted
    assert persisted["data"]["enabled"] is True
    assert post("/api/pack-control/disable", {"pack_id": target_pack})[0] == 200
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    revoke_status, revoked = post("/api/pack-control/approval-revoke", {"pack_id": target_pack})
    assert revoke_status == 200, revoked
    assert revoked["data"]["approved"] is False
    assert revoked["data"]["approval_status"] == "revoked"
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    assert post("/api/pack-control/restart", {})[0] == 200
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    catalog_status, after_revoke, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/pack-control/catalog"),
        headers={
            "Cookie": cookie,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert catalog_status == 200, after_revoke
    revoked_pack = next(
        item for item in after_revoke["data"]["packs"] if item["pack_id"] == target_pack
    )
    assert revoked_pack["approved"] is False
    assert revoked_pack["enabled"] is False
    assert revoked_pack["approval_reason"] == "approval_revoked"
    enable_status, denied = post("/api/pack-control/enable", {"pack_id": target_pack})
    assert enable_status == 409
    assert denied["data"]["code"] == "STALE_REVISION"

    # A revoked approval cannot be reused, but a fresh normal ceremony must
    # restore this optional Pack without duplicating the persisted selection.
    candidate_status, candidate = post(
        "/api/pack-control/approval-candidate", {"pack_id": target_pack}
    )
    assert candidate_status == 200, candidate
    approve_status, approved = post(
        "/api/pack-control/approval-approve",
        {"pack_id": target_pack, "candidate_id": candidate["data"]["candidate_id"]},
    )
    assert approve_status == 200, approved
    enable_status, reenabled = post("/api/pack-control/enable", {"pack_id": target_pack})
    assert enable_status == 200, reenabled
    assert reenabled["data"]["enabled"] is True
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}
    assert post("/api/pack-control/restart", {})[0] == 200
    cookie, csrf, origin = _authenticate(server)
    # Restart invalidates the projection. Reconcile only a bounded read timeout;
    # never replay restart/approval or hide any other response failure.
    read_deadline = time.monotonic() + EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
    while True:
        status, selection, _ = _request(
            server,
            "GET",
            _contract("GET", "/api/runtime-surface/profile"),
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
            timeout_seconds=max(0.1, read_deadline - time.monotonic()),
        )
        if status != 504 or selection.get("data", {}).get("code") != "TIMEOUT":
            break
        if time.monotonic() >= read_deadline:
            break
        time.sleep(0.1)
    assert status == 200, selection
    selected_ids = [
        item["pack_id"] for item in selection["data"]["data"]["profile_document"]["packs"]
    ]
    assert selected_ids.count(target_pack) == 1
    assert len(selected_ids) == len(set(selected_ids))

    with AuthorityStore(authority_path) as current_authority:
        assert any(
            event["event_type"] == "pack_approval_revoked" and event["event_state"] == "committed"
            for event in current_authority.audit_events()
        )

    with AuthorityStore(authority_path) as current_authority:
        audit_before_legacy = len(current_authority.audit_events())
    status, retired, _ = _request(
        server,
        "GET",
        "/api/panel/dashboard",
        headers={"Cookie": cookie},
    )
    assert status == 410
    assert retired["data"]["state"] == "legacy_api_retired"
    with AuthorityStore(authority_path) as current_authority:
        assert len(current_authority.audit_events()) == audit_before_legacy


def test_workroom_pack_lifecycle_persists_through_production_http(
    production_server,
) -> None:
    """Workroom lifecycle state, journal results, and selection stay aligned.

    Disable removes the Pack from the active selection without touching
    install/approval, a plain re-enable restores the selection exactly once,
    and both the durable journal results and the catalog state survive
    pack-control restarts.
    """

    server, _session, _authority = production_server
    auth: dict[str, str] = {}

    def authenticate() -> None:
        origin = f"http://127.0.0.1:{server.port}"
        code = _bootstrap_code_after_refresh(server)
        exchange_headers = {"Origin": origin}
        if cookie := auth.get("cookie"):
            exchange_headers["Cookie"] = cookie
        status, exchange, response_headers = _request(
            server,
            "POST",
            "/api/panel/auth/exchange",
            body={"code": code},
            headers=exchange_headers,
        )
        assert status == 200, exchange
        cookie = next(
            value
            for key, value in response_headers
            if key.lower() == "set-cookie"
        )
        auth.update(
            cookie=cookie.split(";", 1)[0],
            csrf=str(exchange["data"]["csrf_token"]),
            origin=origin,
        )

    def get(target: str, *, request_id: str | None = None):
        path = _contract("GET", target)
        if request_id is not None:
            path = f"{path}?request_id={quote(request_id, safe='')}"
        # A mutation commits before the runtime recapture finishes. Reads that
        # land inside that window get the designed bounded 504/TIMEOUT answer;
        # re-read until the projection is fresh, then assert on real data.
        read_deadline = time.monotonic() + EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
        while True:
            status, payload, headers = _request(
                server,
                "GET",
                path,
                headers={
                    "Cookie": auth["cookie"],
                    "X-Tobkiri-Request-ID": str(uuid.uuid4()),
                },
                timeout_seconds=max(0.1, read_deadline - time.monotonic()),
            )
            if status != 504 or payload.get("data", {}).get("code") != "TIMEOUT":
                return status, payload, headers
            if time.monotonic() >= read_deadline:
                return status, payload, headers
            time.sleep(0.1)

    def post(target: str, body: Mapping[str, object]):
        request_id = str(uuid.uuid4())
        status, payload, _ = _request(
            server,
            "POST",
            _contract("POST", target),
            body=body,
            headers={
                "Cookie": auth["cookie"],
                "Origin": auth["origin"],
                "X-Rumi-CSRF": auth["csrf"],
                "X-Tobkiri-Request-ID": request_id,
            },
            # enable/disable/restart synchronously recapture the runtime;
            # allow twice the reconciliation bound so a loaded host cannot
            # turn committed work into a spurious client timeout.
            timeout_seconds=2 * EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
        )
        return request_id, status, payload

    def assert_succeeded(request_id: str, operation_id: str) -> None:
        status, payload, _ = get(
            "/api/runtime-surface/operation-status",
            request_id=request_id,
        )
        assert status == 200, payload
        assert payload["data"]["request_id"] == request_id
        assert payload["data"]["operation_id"] == operation_id
        assert payload["data"]["state"] == "succeeded"

    def catalog_pack(pack_id: str) -> dict[str, object]:
        status, payload, _ = get("/api/pack-control/catalog")
        assert status == 200, payload
        return next(
            item for item in payload["data"]["packs"] if item["pack_id"] == pack_id
        )

    def lifecycle_state(pack_id: str) -> tuple[object, object, object]:
        pack = catalog_pack(pack_id)
        return pack["installed"], pack["approved"], pack["enabled"]

    def selected_pack_ids() -> list[str]:
        status, payload, _ = get("/api/runtime-surface/profile")
        assert status == 200, payload
        return [
            item["pack_id"]
            for item in payload["data"]["data"]["profile_document"]["packs"]
        ]

    authenticate()
    pack_id = "rumi_agent_workroom_pack"
    defaultspack_before = lifecycle_state("defaultspack")

    install_id, status, installed = post(
        "/api/pack-control/install",
        {"pack_id": pack_id},
    )
    assert status == 200, installed
    assert_succeeded(install_id, "pack.install")

    _, status, candidate = post(
        "/api/pack-control/approval-candidate",
        {"pack_id": pack_id},
    )
    assert status == 200, candidate
    approve_id, status, approved = post(
        "/api/pack-control/approval-approve",
        {
            "pack_id": pack_id,
            "candidate_id": candidate["data"]["candidate_id"],
        },
    )
    assert status == 200, approved
    assert_succeeded(approve_id, "approval.approve")

    enable_id, status, enabled = post(
        "/api/pack-control/enable",
        {"pack_id": pack_id},
    )
    assert status == 200, enabled
    authenticate()
    assert_succeeded(enable_id, "pack.enable")
    assert selected_pack_ids().count(pack_id) == 1

    disable_id, status, disabled = post(
        "/api/pack-control/disable",
        {"pack_id": pack_id},
    )
    assert status == 200, disabled
    authenticate()
    assert_succeeded(disable_id, "pack.disable")

    workroom_after = catalog_pack(pack_id)
    assert workroom_after["installed"] is True
    assert workroom_after["approved"] is True
    assert workroom_after["enabled"] is False
    assert pack_id not in selected_pack_ids()
    assert lifecycle_state("defaultspack") == defaultspack_before

    status, operations, _ = get("/api/runtime-surface/topology/operations")
    assert status == 200, operations
    assert all(
        item.get("owner_pack_id") != pack_id
        for item in operations["data"]["data"]["operations"]
    )

    _, status, restarted = post("/api/pack-control/restart", {})
    assert status == 200, restarted
    authenticate()
    assert_succeeded(disable_id, "pack.disable")
    assert lifecycle_state(pack_id) == (True, True, False)
    assert pack_id not in selected_pack_ids()
    assert lifecycle_state("defaultspack") == defaultspack_before

    # The approval survives disable, so a plain re-enable must restore the
    # active selection exactly once with no duplicate registration.
    reenable_id, status, reenabled = post(
        "/api/pack-control/enable",
        {"pack_id": pack_id},
    )
    assert status == 200, reenabled
    authenticate()
    assert_succeeded(reenable_id, "pack.enable")
    assert lifecycle_state(pack_id) == (True, True, True)
    selected = selected_pack_ids()
    assert selected.count(pack_id) == 1
    assert len(selected) == len(set(selected))
    assert lifecycle_state("defaultspack") == defaultspack_before

    _, status, restarted = post("/api/pack-control/restart", {})
    assert status == 200, restarted
    authenticate()
    assert_succeeded(reenable_id, "pack.enable")
    assert lifecycle_state(pack_id) == (True, True, True)
    selected = selected_pack_ids()
    assert selected.count(pack_id) == 1
    assert len(selected) == len(set(selected))
    assert lifecycle_state("defaultspack") == defaultspack_before


@pytest.mark.parametrize("refresh_error", [RuntimeError, TypeError])
def test_pack_enable_defers_capture_until_launcher_contract_renewal(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
    refresh_error: type[Exception],
) -> None:
    """A Pack enable answers before the Launcher publishes its new contract."""

    server, session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    def post(
        target: str,
        body: Mapping[str, object],
        *,
        request_id: str | None = None,
    ) -> tuple[str, int, dict[str, object]]:
        current_request_id = request_id or str(uuid.uuid4())
        status, payload, _ = _request(
            server,
            "POST",
            _contract("POST", target),
            body=body,
            headers={
                **headers,
                "X-Tobkiri-Request-ID": current_request_id,
            },
        )
        return current_request_id, status, payload

    pack_id = "rumi_model_evals_pack"
    _, status, installed = post("/api/pack-control/install", {"pack_id": pack_id})
    assert status == 200, installed
    _, status, candidate = post(
        "/api/pack-control/approval-candidate",
        {"pack_id": pack_id},
    )
    assert status == 200, candidate
    _, status, approved = post(
        "/api/pack-control/approval-approve",
        {
            "pack_id": pack_id,
            "candidate_id": candidate["data"]["candidate_id"],
        },
    )
    assert status == 200, approved

    handler = server.handler_class
    assert handler is not None
    binding = handler._current_panel_auth_binding()
    assert binding is not None
    raw_session_id = cookie.split("=", 1)[1]
    verified_session = server._panel_auth_manager.verify_session(
        raw_session_id,
        binding,
    )
    assert verified_session is not None
    refresh_attempts = 0
    refresh_attempted = threading.Event()

    def fail_refresh(_session: object | None = None) -> None:
        nonlocal refresh_attempts
        refresh_attempts += 1
        refresh_attempted.set()
        raise refresh_error("stale Host contract")

    monkeypatch.setattr(handler, "_runtime_refresh", staticmethod(fail_refresh))

    dispatch_calls = 0
    original_broker_invoke = session.broker.invoke

    def counted_broker_invoke(*args: object, **kwargs: object) -> object:
        nonlocal dispatch_calls
        dispatch_calls += 1
        return original_broker_invoke(*args, **kwargs)

    monkeypatch.setattr(session.broker, "invoke", counted_broker_invoke)
    request_id = str(uuid.uuid4())
    _, status, enabled = post(
        "/api/pack-control/enable",
        {"pack_id": pack_id},
        request_id=request_id,
    )
    assert status == 200, enabled
    assert enabled["data"]["enabled"] is True
    assert refresh_attempts == 0
    assert dispatch_calls == 1

    # The next authenticated Launcher bootstrap owns recapture. A failed
    # attempt cannot rewrite the already committed Pack result.
    bootstrap_status, _bootstrap, _headers = _request(
        server,
        "POST",
        "/api/panel/auth/bootstrap",
        body={},
        headers={"X-Rumi-Desktop-Bootstrap": "desktop-bootstrap"},
    )
    assert bootstrap_status == 401
    assert refresh_attempted.wait(5)
    assert refresh_attempts == 1

    journal = server._operation_journal
    assert journal is not None
    operation = journal.operation_status(
        request_id,
        session_id=str(verified_session["session_id"]),
    )
    assert operation["state"] == "succeeded"
    assert operation["result"]["enabled"] is True


def test_ambiguous_pack_enable_is_not_journaled_as_failed_or_retryable(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An entered mutation can finish after its Broker caller stopped waiting."""

    server, session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    request_id = str(uuid.uuid4())
    calls = 0

    def uncertain_invoke(*_args: object, **_kwargs: object) -> Mapping[str, object]:
        nonlocal calls
        calls += 1
        raise AmbiguousEffectError("host-control-reconciliation")

    monkeypatch.setattr(type(session), "invoke", uncertain_invoke)
    status, payload, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/pack-control/enable"),
        body={"pack_id": "rumi_media_inspect_service_pack"},
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        },
    )
    assert status == 409, payload
    assert payload["data"]["state"] == "indeterminate"
    assert payload["data"]["retryable"] is False
    assert payload["data"]["request_id"] == request_id
    assert calls == 1

    handler = server.handler_class
    assert handler is not None
    binding = handler._current_panel_auth_binding()
    assert binding is not None
    raw_session_id = cookie.split("=", 1)[1]
    verified_session = server._panel_auth_manager.verify_session(raw_session_id, binding)
    assert verified_session is not None
    operation = server._operation_journal.operation_status(
        request_id,
        session_id=str(verified_session["session_id"]),
    )
    assert operation["state"] == "indeterminate"
    assert operation["result"] is None

    replay_status, replay, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/pack-control/enable"),
        body={"pack_id": "rumi_media_inspect_service_pack"},
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        },
    )
    assert replay_status == 409, replay
    assert replay["data"]["state"] == "indeterminate"
    assert calls == 1


def test_revoke_denials_respond_before_logging_and_release_for_retry(
    production_server,
) -> None:
    """Known denials remain bounded under logging delay and concurrent retry."""

    server, session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    mutation_headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    def revoke(request_id: str) -> tuple[int, dict[str, object]]:
        status, payload, _headers = _request(
            server,
            "POST",
            _contract("POST", "/api/pack-control/approval-revoke"),
            body={"pack_id": "rumi_git_read_pack"},
            headers={
                **mutation_headers,
                "X-Tobkiri-Request-ID": request_id,
            },
        )
        return status, payload

    install_status, install_payload, _headers = _request(
        server,
        "POST",
        _contract("POST", "/api/pack-control/install"),
        body={"pack_id": "rumi_git_read_pack"},
        headers={
            **mutation_headers,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert install_status == 200, install_payload

    log_entered = threading.Event()
    initial_denials_logged = threading.Event()
    initial_access_logged = threading.Event()
    all_access_logged = threading.Event()
    release_log = threading.Event()
    denial_log_count = 0
    initial_access_log_count = 0
    access_log_count = 0
    log_count_lock = threading.Lock()
    delay_access_logs = threading.Event()

    class DelayedReplayAccessLog(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            nonlocal access_log_count, denial_log_count, initial_access_log_count
            message = record.getMessage()
            if message.startswith("Contract dispatch denied"):
                assert message.endswith("tobkiri.host.pack-control.v4/approval.revoke: UNAPPROVED")
                with log_count_lock:
                    denial_log_count += 1
                    if denial_log_count == len(request_ids):
                        initial_denials_logged.set()
            elif message.startswith("API:"):
                assert '"POST /api/contracts/defaultspack/' in message
                status_and_length = message.rsplit(" ", 2)
                assert status_and_length[-2] == "403"
                assert int(status_and_length[-1]) > 0
                if not delay_access_logs.is_set():
                    with log_count_lock:
                        initial_access_log_count += 1
                        if initial_access_log_count == len(request_ids):
                            initial_access_logged.set()
                    return
                with log_count_lock:
                    access_log_count += 1
                    if access_log_count == len(request_ids):
                        all_access_logged.set()
                log_entered.set()
                release_log.wait()

    delayed_log = DelayedReplayAccessLog()
    api_logger = logging.getLogger("core_runtime.pack_api_server")
    original_log_level = api_logger.level
    api_logger.setLevel(logging.INFO)
    api_logger.addHandler(delayed_log)
    request_ids = [str(uuid.uuid4()) for _index in range(8)]
    initial = [revoke(request_id) for request_id in request_ids]
    assert all(status == 403 for status, _payload in initial)
    assert all(payload["data"]["code"] == "UNAPPROVED" for _status, payload in initial)
    assert all(payload["data"]["retryable"] is False for _status, payload in initial)
    assert initial_denials_logged.wait(timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS)
    assert denial_log_count == len(request_ids)
    # ``_request`` returns after it receives the complete response body; the
    # server deliberately writes its access entry later, after closing that
    # response.  Wait for that post-response boundary instead of assuming the
    # final handler has already reached ``finish`` on a loaded CI worker.
    assert initial_access_logged.wait(timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS)
    assert initial_access_log_count == len(request_ids)
    audit_after_initial = len(authority.audit_events())
    delay_access_logs.set()

    executor = ThreadPoolExecutor(max_workers=len(request_ids))
    try:
        responses = [executor.submit(revoke, request_id) for request_id in request_ids]
        assert log_entered.wait(timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS)
        completed, pending = wait(
            responses,
            timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS,
        )
        assert not pending
        assert len(completed) == len(request_ids)
        replayed = [response.result() for response in responses]
        assert replayed == initial
        # Every replay client received its complete denial body while the
        # first access log still held this Handler's serialization lock.
        assert not release_log.is_set()
        assert not all_access_logged.is_set()
        assert server.server is not None
        assert server.server._active_requests > 0
        # Exact terminal replay bypasses fresh mutation admission and adds no
        # audit side effects while handlers remain blocked after close.
        assert len(authority.audit_events()) == audit_after_initial
    finally:
        release_log.set()
        executor.shutdown(wait=True, cancel_futures=True)
        if server.server is not None:
            assert server.server.wait_for_request_drain(FRONTEND_MUTATION_TIMEOUT_SECONDS)
        api_logger.removeHandler(delayed_log)
        api_logger.setLevel(original_log_level)
        delayed_log.close()

    assert denial_log_count == len(request_ids)
    assert all_access_logged.wait(timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS)
    assert access_log_count == len(request_ids)
    assert server.server is not None
    assert server.server.wait_for_request_drain(FRONTEND_MUTATION_TIMEOUT_SECONDS)
    assert server.server._active_requests == 0
    retry_status, retry_payload = revoke(str(uuid.uuid4()))
    assert retry_status == 403
    assert retry_payload["data"]["code"] == "UNAPPROVED"
    assert len(authority.audit_events()) > audit_after_initial
    assert session.broker._executor._work_queue.empty()
    assert not session.broker._closed


def test_runtime_surface_reads_use_the_canonical_broker_contract(
    production_server,
) -> None:
    server, _session, authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "X-Tobkiri-Request-ID": str(uuid.uuid4()),
    }

    targets = {
        "profile": "/api/runtime-surface/profile",
        "settings": "/api/runtime-surface/settings",
        "packs": "/api/runtime-surface/topology/packs",
        "contracts": "/api/runtime-surface/topology/contracts",
        "operations": "/api/runtime-surface/topology/operations",
        "principals": "/api/runtime-surface/topology/principals",
    }
    responses = {}
    for surface, target in targets.items():
        status, payload, _ = _request(
            server,
            "GET",
            _contract("GET", target),
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert status == 200, payload
        envelope = payload["data"]
        assert envelope["runtime_surface_api_version"] == ("io.tobkiri.launcher.runtime-surface.v4")
        assert envelope["surface"] == surface
        assert envelope["state"] == "ready"
        assert envelope["catalog_revision"].startswith("sha256:")
        assert all(
            set(record) == {"digest", "source_ref"} for record in envelope["records"].values()
        )
        responses[surface] = envelope

    assert responses["profile"]["data"]["profile"]["profile_id"] == "defaults"
    verified = [
        item
        for item in responses["operations"]["data"]["operations"]
        if item["schema"].get("input_schema")
    ]
    assert verified
    assert all(item["route"]["function_id"] for item in verified)
    assert any(event["event_state"] == "committed" for event in authority.audit_events())


def test_authoritative_profile_catalog_selection_completes_real_http_ceremony(
    production_server,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from tests.conformance_support.packaged_profile import (
        packaged_profile_bundle_root,
    )

    server, _session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    status, registry_response, _ = _request(
        server,
        "GET",
        "/api/v4/profiles",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, registry_response
    registry = registry_response["data"]
    defaults = next(item for item in registry["profiles"] if item["profile_id"] == "defaults")
    for profile_id, display_name in (("alpha", "Alpha"), ("beta", "Beta")):
        status, registry_response, _ = _request(
            server,
            "POST",
            "/api/v4/profiles/duplicate",
            body={
                "profile_id": "defaults",
                "new_profile_id": profile_id,
                "display_name": display_name,
                "expected_profile_revision": defaults["profile_revision"],
                "expected_store_generation": registry["generation"],
            },
            headers={
                "Cookie": cookie,
                "Origin": origin,
                "X-Rumi-CSRF": csrf,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200, registry_response
        registry = registry_response["data"]
    status, catalog_response, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profiles"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, catalog_response
    catalog = catalog_response["data"]["data"]
    assert {item["profile_id"] for item in catalog["profiles"]} >= {
        "defaults",
        "alpha",
        "beta",
    }
    assert catalog["selection"] == {
        "state": "active_execution",
        "selected_profile_id": "defaults",
        "execution_profile_id": "defaults",
    }
    selected = next(item for item in catalog["profiles"] if item["profile_id"] == "alpha")
    assert selected["active"] is False
    assert selected["lifecycle_state"] == "available"
    status, profile_response, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, profile_response
    active = profile_response["data"]
    desired = [
        item["pack_id"]
        for item in selected["pack_closure"]
        if item["role"] not in {"base", "shell", "application", "dependency"}
    ]
    headers = {"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf}

    def post(path: str, body: Mapping[str, object]):
        return _request(
            server,
            "POST",
            _contract("POST", path),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )

    status, resolved, _ = post(
        "/api/runtime-surface/profile-change/resolve",
        {
            "profile_id": selected["profile_id"],
            "expected_profile_revision": active["profile_revision"],
            "expected_plan_digest": active["plan_digest"],
            "desired_pack_ids": desired,
            "profile_definition_digest": selected["definition"]["digest"],
            "profile_catalog_digest": catalog["catalog_digest"],
            "bundle_lock_digest": catalog["bundle_lock_digest"],
        },
    )
    assert status == 200, resolved
    assert resolved["data"]["state"] == "resolved", resolved
    status, reviewed, _ = post(
        "/api/runtime-surface/profile-change/review",
        {
            "candidate_id": resolved["data"]["candidate_id"],
            "candidate_digest": resolved["data"]["candidate_digest"],
        },
    )
    assert status == 200, reviewed
    status, approved, _ = post(
        "/api/runtime-surface/profile-change/approve",
        {
            "candidate_id": reviewed["data"]["candidate_id"],
            "candidate_digest": reviewed["data"]["candidate_digest"],
        },
    )
    assert status == 200, approved
    approval = approved["data"]["authority_approval"]
    assert approval["decision"] == "approved"
    assert authority.get_approval(approval["approval_id"]) is not None
    handler = server.handler_class
    assert handler is not None
    refresh = handler._runtime_refresh
    assert refresh is not None
    monkeypatch.setattr(handler, "_runtime_refresh", staticmethod(lambda _session: None))
    status, activated, _ = post(
        "/api/runtime-surface/profile-change/activate",
        {
            "approval_id": approval["approval_id"],
            "approval_digest": approved["data"]["approval_digest"],
        },
    )
    assert status == 200, activated
    assert activated["data"]["state"] == "active"
    contract_path = Path(os.environ["TOBKIRI_HOST_CONTRACT_PATH"])
    contract_path.write_text(
        json.dumps(
            host_contract(
                profile_id=str(activated["data"]["profile_id"]),
                profile_revision=str(
                    resolved["data"]["review"]["resolved_plan"]["profile_revision"]
                ),
                activation_id=str(activated["data"]["activation_id"]),
                plan_digest=str(activated["data"]["plan_digest"]),
                values={"panel_bootstrap_secret": "desktop-bootstrap"},
            )
        ),
        encoding="utf-8",
    )
    contract_path.chmod(0o600)
    refresh(None)
    cookie, _csrf, _origin = _authenticate(server)

    status, refreshed_profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, refreshed_profile
    refreshed = refreshed_profile["data"]
    refreshed_identity = (
        refreshed["profile_id"],
        refreshed["profile_revision"],
        refreshed["data"]["activation_record"]["activation_id"],
        refreshed["plan_digest"],
    )
    assert refreshed_identity == (
        activated["data"]["profile_id"],
        refreshed["profile_revision"],
        activated["data"]["activation_id"],
        activated["data"]["plan_digest"],
    )

    # A process restart must bind the registry to the Authority path, even if
    # an ambient environment override points at a different Host root.
    restart_active = profile_capture.capture_active_profile()
    authority_path = authority.path.resolve()
    authority_user_data = authority_path.parent.parent
    wrong_user_data = tmp_path / "wrong-user-data"
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(wrong_user_data))
    restart_authority = AuthorityStore(authority_path)
    restart_bindings = tuple(server._contract_routes.values())
    restarted_session = capture_production_dispatch(
        restart_active,
        bundle_root=packaged_profile_bundle_root(),
        ecosystem_root=RUNTIME_ROOT / "ecosystem",
        authority_store=restart_authority,
        http_contract_bindings=restart_bindings,
        activation_snapshot_loader=defaultspack_activation_snapshot_loader,
        runtime_surface_factory=create_runtime_surface_services,
        capability_binding_snapshot_factory=defaultspack_capability_snapshot_mapping,
        capability_binding_selector=defaultspack_capability_binding,
    )
    assert (
        restarted_session.profile_id,
        restart_active.resolved.plan["profile_revision"],
        restarted_session.plan_digest,
    ) == (
        refreshed_identity[0],
        refreshed_identity[1],
        refreshed_identity[3],
    )
    restarted_session.close()

    # Re-open the HTTP boundary with the freshly captured session and verify
    # that the same identity is exposed after restart.
    monkeypatch.setenv("TOBKIRI_USER_DATA", str(authority_user_data))
    server.stop()
    restarted_authority = AuthorityStore(authority_path)
    restarted_session = capture_production_dispatch(
        restart_active,
        bundle_root=packaged_profile_bundle_root(),
        ecosystem_root=RUNTIME_ROOT / "ecosystem",
        authority_store=restarted_authority,
        http_contract_bindings=restart_bindings,
        activation_snapshot_loader=defaultspack_activation_snapshot_loader,
        runtime_surface_factory=create_runtime_surface_services,
        capability_binding_snapshot_factory=defaultspack_capability_snapshot_mapping,
        capability_binding_selector=defaultspack_capability_binding,
    )
    restarted_server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="desktop-bootstrap"),
        dispatch_session=restarted_session,
        contract_bindings=restart_bindings,
        runtime_capture_factory=defaultspack_runtime_capture_inputs,
        capability_snapshot_factory=defaultspack_capability_snapshot,
        application_presentation=DefaultspackHTTPPresentation(),
    )
    try:
        restarted_server.start()
        restart_cookie, _restart_csrf, _restart_origin = _authenticate(restarted_server)
        status, restarted_profile, _ = _request(
            restarted_server,
            "GET",
            _contract("GET", "/api/runtime-surface/profile"),
            headers={
                "Cookie": restart_cookie,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        assert status == 200, restarted_profile
        restarted = restarted_profile["data"]
        assert (
            restarted["profile_id"],
            restarted["profile_revision"],
            restarted["data"]["activation_record"]["activation_id"],
            restarted["plan_digest"],
        ) == refreshed_identity
    finally:
        restarted_server.stop()
        restarted_session.close()


def test_runtime_surface_operation_identity_invokes_exact_capability_binding(
    production_server,
) -> None:
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    status, payload, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/topology/operations"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, payload
    envelope = payload["data"]
    status_operations = [
        item for item in envelope["data"]["operations"] if item["operation_id"] == "pack.status"
    ]
    assert any(item["invokable"] is True for item in status_operations), json.dumps(
        status_operations, indent=2
    )
    operation = next(item for item in status_operations if item["invokable"] is True)
    base = {
        "request_id": str(uuid.uuid4()),
        "expires_at": time.time() + 30,
        "profile_id": envelope["profile_id"],
        "profile_revision": envelope["profile_revision"],
        "activation_id": operation["activation_id"],
        "plan_hash": envelope["plan_digest"],
        "catalog_hash": operation["invocation_catalog_hash"],
        "contribution_id": operation["invocation_contribution_id"],
        "owner_pack_id": operation["invocation_owner_pack_id"],
        "contract_id": operation["contract_id"],
        "payload": {"pack_id": "defaultspack"},
    }
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    def invoke(body: Mapping[str, object]) -> tuple[int, dict[str, object]]:
        code, response, _ = _request(
            server,
            "POST",
            _contract("POST", "/api/ui/capability/invoke"),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        return code, response

    code, response = invoke(base)
    assert code == 200, response
    assert response["data"]["pack_id"] == "defaultspack"

    denied_requests = (
        {**base, "request_id": str(uuid.uuid4()), "catalog_hash": "sha256:" + "0" * 64},
        {**base, "request_id": str(uuid.uuid4()), "contribution_id": "pack.forged.operation"},
        {**base, "request_id": str(uuid.uuid4()), "expires_at": time.time() - 1},
        {**base, "request_id": str(uuid.uuid4()), "owner_pack_id": "forged-pack"},
    )
    for denied in denied_requests:
        denied_code, denied_response = invoke(denied)
        assert denied_code == 404
        assert denied_response["success"] is False


def test_profile_ceremony_uses_four_canonical_broker_operations(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server, _session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, profile
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]

    def post(
        target: str,
        body: Mapping[str, object],
        *,
        request_id: str | None = None,
    ):
        return _request(
            server,
            "POST",
            _contract("POST", target),
            body=body,
            headers={
                **headers,
                "X-Tobkiri-Request-ID": request_id or str(uuid.uuid4()),
            },
        )

    status, resolved, _ = post(
        "/api/runtime-surface/profile-change/resolve",
        {
            "profile_id": "defaults",
            "expected_profile_revision": envelope["profile_revision"],
            "expected_plan_digest": envelope["plan_digest"],
            "desired_pack_ids": desired,
        },
    )
    assert status == 200, resolved
    status, reviewed, _ = post(
        "/api/runtime-surface/profile-change/review",
        {
            "candidate_id": resolved["data"]["candidate_id"],
            "candidate_digest": resolved["data"]["candidate_digest"],
        },
    )
    assert status == 200, reviewed
    status, approved, _ = post(
        "/api/runtime-surface/profile-change/approve",
        {
            "candidate_id": reviewed["data"]["candidate_id"],
            "candidate_digest": reviewed["data"]["candidate_digest"],
        },
    )
    assert status == 200, approved
    receipt = approved["data"]["authority_approval"]
    assert approved["data"]["approval_id"] == receipt["approval_id"]
    assert authority.get_approval(receipt["approval_id"]) is not None
    approval_audit = next(
        event
        for event in reversed(authority.audit_events())
        if event["event_type"] == "authority_records_committed"
    )
    assert approval_audit["payload"]["records"] == [
        {
            "record_type": "approval",
            "record_id": approved["data"]["approval_id"],
            "record_digest": approved["data"]["approval_digest"],
        }
    ]
    read_worker_capture_loads: list[int] = []
    original_load = ActivationStore.load_active_snapshot

    def counted_load(store):
        if threading.current_thread().name.startswith("tobkiri-runtime-read"):
            read_worker_capture_loads.append(threading.get_ident())
        return original_load(store)

    monkeypatch.setattr(
        ActivationStore,
        "load_active_snapshot",
        counted_load,
    )
    assert server.handler_class is not None
    monkeypatch.setattr(
        server.handler_class,
        "_runtime_refresh",
        staticmethod(lambda _session: None),
    )
    activation_request_id = str(uuid.uuid4())
    activation_body = {
        "approval_id": approved["data"]["approval_id"],
        "approval_digest": approved["data"]["approval_digest"],
    }
    status, activated, _ = post(
        "/api/runtime-surface/profile-change/activate",
        activation_body,
        request_id=activation_request_id,
    )
    assert status == 200, activated
    assert activated["data"]["state"] == "active"
    assert activated["data"]["authoritative_snapshot"]["state"] == "ready"
    # The session's direct active loader still performs its independent
    # authority check.  No additional capture_default_profile store read is
    # allowed in the worker after the mutation recapture populated the scope.
    assert read_worker_capture_loads == []
    journal = server._operation_journal
    assert journal is not None
    replay_mutating_calls: list[str] = []

    def unexpected_replay_renew(*_args, **_kwargs) -> None:
        replay_mutating_calls.append("renew_session")

    def unexpected_replay_begin(*_args, **_kwargs):
        replay_mutating_calls.append("begin_operation")
        return {}, False

    monkeypatch.setattr(journal, "renew_session", unexpected_replay_renew)
    monkeypatch.setattr(journal, "begin_operation", unexpected_replay_begin)
    status, replayed, _ = post(
        "/api/runtime-surface/profile-change/activate",
        activation_body,
        request_id=activation_request_id,
    )
    assert status == 401, replayed
    assert replayed["error"] == "Unauthorized"
    assert replay_mutating_calls == []


def test_mutation_status_reconciles_lost_response_and_exact_approval_retry(
    production_server,
) -> None:
    server, _session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }
    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, profile
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]

    def post(target: str, body: Mapping[str, object], request_id: str):
        return _request(
            server,
            "POST",
            _contract("POST", target),
            body=body,
            headers={**headers, "X-Tobkiri-Request-ID": request_id},
        )

    status, resolved, _ = post(
        "/api/runtime-surface/profile-change/resolve",
        {
            "profile_id": "defaults",
            "expected_profile_revision": envelope["profile_revision"],
            "expected_plan_digest": envelope["plan_digest"],
            "desired_pack_ids": desired,
        },
        str(uuid.uuid4()),
    )
    assert status == 200, resolved
    status, reviewed, _ = post(
        "/api/runtime-surface/profile-change/review",
        {
            "candidate_id": resolved["data"]["candidate_id"],
            "candidate_digest": resolved["data"]["candidate_digest"],
        },
        str(uuid.uuid4()),
    )
    assert status == 200, reviewed
    approve_body = {
        "candidate_id": reviewed["data"]["candidate_id"],
        "candidate_digest": reviewed["data"]["candidate_digest"],
    }
    request_id = str(uuid.uuid4())
    lost_response = http.client.HTTPConnection(
        "127.0.0.1",
        server.port,
        timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS,
    )
    lost_response.request(
        "POST",
        _contract("POST", "/api/runtime-surface/profile-change/approve"),
        body=json.dumps(approve_body).encode("utf-8"),
        headers={
            **headers,
            "Content-Type": "application/json",
            "X-Tobkiri-Request-ID": request_id,
        },
    )
    lost_response.close()

    status_path = _contract("GET", "/api/runtime-surface/operation-status")
    status, absent, _ = _request(
        server,
        "GET",
        f"{status_path}?request_id={uuid.uuid4()}",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 404, absent
    assert absent["data"] == {
        "host_operation_api_version": "io.tobkiri.host.operation.v1",
        "state": "error",
        "code": "OPERATION_NOT_FOUND",
        "message": "The operation is absent from the current data root",
        "retryable": False,
        "write_set": [],
    }
    deadline = time.monotonic() + EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS
    while True:
        status, reconciled, _ = _request(
            server,
            "GET",
            f"{status_path}?request_id={request_id}",
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        if status == 200:
            reconciliation_state = reconciled["data"]["state"]
            assert reconciliation_state in {"pending", "succeeded"}, reconciled
            if reconciliation_state == "succeeded":
                break
        else:
            assert status == 409, reconciled
        assert time.monotonic() < deadline, reconciled
        time.sleep(0.02)
    assert status == 200, reconciled
    assert reconciled["data"]["state"] == "succeeded"
    assert reconciled["data"]["runtime_surface_api_version"] == (
        "io.tobkiri.launcher.runtime-surface.v4"
    )
    assert reconciled["data"]["request_id"] == request_id
    assert reconciled["data"]["result_digest"].startswith("sha256:")
    approved = {"data": reconciled["data"]["result"]}
    assert reconciled["data"]["record_refs"] == [
        {
            "kind": "approval",
            "id": approved["data"]["approval_id"],
            "digest": approved["data"]["approval_digest"],
        }
    ]

    server.stop()
    server.start()
    status, after_restart, _ = _request(
        server,
        "GET",
        f"{status_path}?request_id={request_id}",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, after_restart
    assert after_restart["data"] == reconciled["data"]

    other_cookie, _other_csrf, _other_origin = _authenticate(server)
    status, cross_session, _ = _request(
        server,
        "GET",
        f"{status_path}?request_id={request_id}",
        headers={
            "Cookie": other_cookie,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status == 409, cross_session

    status, same_request, _ = post(
        "/api/runtime-surface/profile-change/approve",
        approve_body,
        request_id,
    )
    assert status == 200, same_request
    assert same_request["data"] == approved["data"]
    status, different_request, _ = post(
        "/api/runtime-surface/profile-change/approve",
        approve_body,
        str(uuid.uuid4()),
    )
    assert status == 200, different_request
    assert different_request["data"]["approval_id"] == approved["data"]["approval_id"]
    assert different_request["data"]["approval_digest"] == approved["data"]["approval_digest"]
    assert different_request["data"]["authority_approval"] == approved["data"]["authority_approval"]

    commits = [
        event
        for event in authority.audit_events()
        if event["event_type"] == "authority_records_committed"
        and any(
            item.get("record_id") == approved["data"]["approval_id"]
            for item in event["payload"].get("records", [])
        )
    ]
    assert len(commits) == 1

    status, rejected, _ = _request(
        server,
        "GET",
        f"{status_path}?request_id=00000000-0000-4000-8000-000000000000",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 404, rejected
    assert rejected["data"]["code"] == "OPERATION_NOT_FOUND"

    status, rejected, _ = _request(
        server,
        "GET",
        f"{status_path}?request_id={request_id}-tampered",
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 400, rejected
    assert rejected["data"]["code"] == "INVALID_REQUEST"


def test_contract_replay_unknown_and_stale_capture_fail_closed(
    production_server,
) -> None:
    server, session, authority = production_server
    cookie, _csrf, _origin = _authenticate(server)
    request_id = str(uuid.uuid4())
    path = _contract("GET", "/api/home/dashboard")
    headers = {"Cookie": cookie, "X-Tobkiri-Request-ID": request_id}
    first = _request(server, "GET", path, headers=headers)
    assert first[0] == 200, first[1]
    audit_after_first = len(authority.audit_events())
    assert _request(server, "GET", path, headers=headers)[0] == 409
    assert len(authority.audit_events()) == audit_after_first

    traversal = "/api/contracts/defaultspack/GET%20%2Fapi%2F..%2Fsecrets"
    assert (
        _request(
            server,
            "GET",
            traversal,
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )[0]
        == 400
    )
    assert len(authority.audit_events()) == audit_after_first

    assert (
        _request(
            server,
            "GET",
            "/api/ui/catalog",
            headers={"Cookie": cookie},
        )[0]
        == 404
    )
    assert len(authority.audit_events()) == audit_after_first

    unknown = _contract("GET", "/api/pack-control/not-selected")
    assert (
        _request(
            server,
            "GET",
            unknown,
            headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )[0]
        == 404
    )
    assert len(authority.audit_events()) == audit_after_first

    authority.advance_security_epoch("test stale frontend capture")
    stale_server = PackAPIServer(
        port=0,
        panel_auth_manager=PanelAuthManager(bootstrap_secret="other"),
        dispatch_session=session,
        contract_bindings=tuple(server._contract_routes.values()),
    )
    with pytest.raises(Exception, match="stale|epoch"):
        stale_server.start()
    assert stale_server.server is None


def test_stale_fresh_mutation_has_no_journal_admission_side_effects(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server, _session, authority = production_server
    cookie, csrf, origin = _authenticate(server)
    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, profile
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]
    journal = server._operation_journal
    assert journal is not None
    assert not journal.path.exists()
    mutating_calls: list[str] = []
    lookup_calls: list[str] = []
    original_lookup = journal.lookup_operation

    def counted_lookup(**kwargs):
        lookup_calls.append(str(kwargs["request_id"]))
        return original_lookup(**kwargs)

    def unexpected_renew(*_args, **_kwargs) -> None:
        mutating_calls.append("renew_session")

    def unexpected_begin(*_args, **_kwargs):
        mutating_calls.append("begin_operation")
        return {}, False

    monkeypatch.setattr(journal, "lookup_operation", counted_lookup)
    monkeypatch.setattr(journal, "renew_session", unexpected_renew)
    monkeypatch.setattr(journal, "begin_operation", unexpected_begin)
    authority.advance_security_epoch("reject stale fresh mutation")

    status, rejected, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/runtime-surface/profile-change/resolve"),
        body={
            "profile_id": "defaults",
            "expected_profile_revision": envelope["profile_revision"],
            "expected_plan_digest": envelope["plan_digest"],
            "desired_pack_ids": desired,
        },
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )

    assert status == 401, rejected
    assert rejected["error"] == "Unauthorized"
    assert lookup_calls == []
    assert mutating_calls == []
    assert not journal.path.exists()


def test_replayed_mutation_without_record_is_filesystem_immutable(
    production_server,
) -> None:
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    request_id = str(uuid.uuid4())
    journal = server._operation_journal.path
    assert not journal.exists()
    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": request_id},
    )
    assert status == 200
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]

    status, rejected, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/runtime-surface/profile-change/resolve"),
        body={
            "profile_id": "defaults",
            "expected_profile_revision": envelope["profile_revision"],
            "expected_plan_digest": envelope["plan_digest"],
            "desired_pack_ids": desired,
        },
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": request_id,
        },
    )

    assert status == 409, rejected
    assert not journal.exists()


def test_corrupt_reconciliation_journal_maps_to_typed_503_without_detail(
    production_server,
) -> None:
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    journal = server._operation_journal.path
    journal.parent.mkdir(parents=True)
    journal.write_bytes(b"not a sqlite database")
    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]

    status, rejected, _ = _request(
        server,
        "POST",
        _contract("POST", "/api/runtime-surface/profile-change/resolve"),
        body={
            "profile_id": "defaults",
            "expected_profile_revision": envelope["profile_revision"],
            "expected_plan_digest": envelope["plan_digest"],
            "desired_pack_ids": desired,
        },
        headers={
            "Cookie": cookie,
            "Origin": origin,
            "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )

    assert status == 503
    assert rejected["data"]["code"] == "operation_reconciliation_unavailable"
    assert rejected["error"] == "Control operation reconciliation is unavailable"
    assert "sqlite" not in json.dumps(rejected).lower()


def test_reconciliation_binding_conflict_maps_to_typed_409_without_detail(
    production_server,
) -> None:
    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    status, profile, _ = _request(
        server,
        "GET",
        _contract("GET", "/api/runtime-surface/profile"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200
    envelope = profile["data"]
    desired = [
        item["pack_id"]
        for item in envelope["data"]["profile_document"]["packs"]
        if item.get("role") != "application"
    ]
    assert len(desired) > 1
    request_id = str(uuid.uuid4())
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
        "X-Tobkiri-Request-ID": request_id,
    }
    path = _contract("POST", "/api/runtime-surface/profile-change/resolve")
    body = {
        "profile_id": "defaults",
        "expected_profile_revision": envelope["profile_revision"],
        "expected_plan_digest": envelope["plan_digest"],
        "desired_pack_ids": desired,
    }
    assert _request(server, "POST", path, body=body, headers=headers)[0] == 200
    tampered = {**body, "desired_pack_ids": list(reversed(desired))}

    status, rejected, _ = _request(
        server,
        "POST",
        path,
        body=tampered,
        headers=headers,
    )

    assert status == 409
    assert rejected["data"]["code"] == "operation_reconciliation_mismatch"
    assert rejected["error"] == "Control operation conflicts with durable state"
    assert "digest" not in json.dumps(rejected).lower()


def test_contract_server_rejects_missing_or_wrong_capture_before_bind(
    production_server,
) -> None:
    server, session, _authority = production_server
    bindings = tuple(server._contract_routes.values())
    missing = PackAPIServer(port=0, contract_bindings=bindings)
    with pytest.raises(RuntimeError, match="captured v4 session"):
        missing.start()
    assert missing.server is None

    route = bindings[0]
    target = route.targets[0]
    wrong_target = FrontendContractTarget(
        contribution_id=target.contribution_id,
        contract_id=target.contract_id,
        operation_id=target.operation_id,
        provider_id="unselected.provider",
        function_id="unselected.provider",
        allowed_payload_keys=target.allowed_payload_keys,
    )
    wrong_binding = FrontendContractBinding(
        method=route.method,
        path=route.path,
        presentation=route.presentation,
        targets=(wrong_target,),
    )
    wrong = PackAPIServer(
        port=0,
        dispatch_session=session,
        contract_bindings=(wrong_binding,),
    )
    with pytest.raises(RuntimeError, match="Provider identity"):
        wrong.start()
    assert wrong.server is None


def test_contract_server_rejects_empty_and_wrong_backend_registry_before_bind(
    production_server,
) -> None:
    server, session, _authority = production_server
    bindings = tuple(server._contract_routes.values())
    selected_backends = session.broker._backends

    session.broker._backends = BackendRegistry(())
    empty = PackAPIServer(
        port=0,
        dispatch_session=session,
        contract_bindings=bindings,
    )
    with pytest.raises(BackendUnavailableError, match="not installed"):
        empty.start()
    assert empty.server is None

    original_statuses = [(backend, backend.status) for backend in selected_backends.registered]
    try:
        for backend, original_status in original_statuses:
            backend.status = type(original_status)(
                backend_id=original_status.backend_id,
                execution_kind=original_status.execution_kind,
                platform=original_status.platform,
                backend_digest="sha256:" + "0" * 64,
                production_enabled=True,
                conformance_only=False,
                satisfied_gates=original_status.satisfied_gates,
            )
        session.broker._backends = BackendRegistry(
            backend for backend, _status in original_statuses
        )
        wrong = PackAPIServer(
            port=0,
            dispatch_session=session,
            contract_bindings=bindings,
        )
        with pytest.raises(RuntimeError, match="metadata is stale or wrong"):
            wrong.start()
        assert wrong.server is None
    finally:
        for backend, original_status in original_statuses:
            backend.status = original_status
        session.broker._backends = selected_backends

    exact = PackAPIServer(
        port=0,
        dispatch_session=session,
        contract_bindings=bindings,
    )
    with pytest.raises(
        BackendUnavailableError,
        match="authenticated PackVM supervisor",
    ):
        exact._validate_contract_runtime()
    assert exact.server is None


def test_selected_desktop_entrypoint_has_no_compatibility_server_authority() -> None:
    desktop = (
        RUNTIME_ROOT / "ecosystem" / "defaultspack" / "defaultspack" / "desktop_app.py"
    ).read_text(encoding="utf-8")
    assert "DefaultsHttpServer" not in desktop
    assert "transport.http" not in desktop
    assert "build_fallback_http_routes" not in desktop


def test_operation_status_read_releases_waiter_when_verification_exceeds_bound(
    production_server,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A coalesced artifact verification cannot pin a status read past its bound."""

    from core_runtime.profile_runtime_port import require_profile_runtime

    server, _session, _authority = production_server
    cookie, csrf, origin = _authenticate(server)
    headers = {
        "Cookie": cookie,
        "Origin": origin,
        "X-Rumi-CSRF": csrf,
    }

    runtime = require_profile_runtime()
    original_activation_store = runtime.activation_store

    def bounded_activation_store(**kwargs: object) -> object:
        kwargs.setdefault("lock_timeout_seconds", 0.05)
        return original_activation_store(**kwargs)

    monkeypatch.setattr(runtime, "activation_store", bounded_activation_store)

    verification_started = threading.Event()
    release_verification = threading.Event()

    def blocked_verify(
        self: ActivationStore,
        profile: object,
        **kwargs: object,
    ) -> None:
        verification_started.set()
        release_verification.wait(
            timeout=EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS,
        )

    monkeypatch.setattr(
        ActivationStore,
        "_verify_selected_artifact",
        blocked_verify,
    )

    status_path = _contract("GET", "/api/runtime-surface/operation-status")

    def status_request() -> tuple[int, dict[str, object]]:
        status, payload, _headers = _request(
            server,
            "GET",
            f"{status_path}?request_id={uuid.uuid4()}",
            headers={
                **headers,
                "X-Tobkiri-Request-ID": str(uuid.uuid4()),
            },
        )
        return status, payload

    leader_results: list[tuple[int, dict[str, object]]] = []
    leader_errors: list[BaseException] = []

    def leader() -> None:
        try:
            leader_results.append(status_request())
        except BaseException as error:
            leader_errors.append(error)

    leader_thread = threading.Thread(target=leader, daemon=True)
    try:
        leader_thread.start()
        assert verification_started.wait(timeout=FRONTEND_MUTATION_TIMEOUT_SECONDS)

        # The typed error propagates on the exact capture path a status read
        # runs before its durable reconciliation lookup.
        with pytest.raises(ArtifactVerificationTimeout):
            profile_capture.capture_active_profile()

        waiter_started = time.monotonic()
        waiter_status, waiter_payload = status_request()
        waiter_elapsed = time.monotonic() - waiter_started

        # At the HTTP surface the bounded waiter fails closed at the auth gate:
        # its Profile capture cannot bind to an unverified activation, so the
        # status read is rejected instead of pinning to the unbounded leader
        # hash.  The frontend treats this as a recoverable session failure.
        assert waiter_status == 401, waiter_payload
        assert waiter_payload["error"] == "Unauthorized"
        assert waiter_elapsed < FRONTEND_MUTATION_TIMEOUT_SECONDS
        assert leader_thread.is_alive()
    finally:
        release_verification.set()

    leader_thread.join(timeout=EVENTUAL_RECONCILIATION_TIMEOUT_SECONDS)
    assert not leader_thread.is_alive()
    assert not leader_errors
    leader_status, leader_payload = leader_results[0]
    # Once verification completes, the same status read proceeds to its typed
    # operation outcome instead of being stranded by the released flight.
    assert leader_status == 404, leader_payload
    assert leader_payload["data"]["code"] == "OPERATION_NOT_FOUND"


@pytest.mark.parametrize(
    "production_server", [False, True], ids=["legacy", "packvm-disabled"], indirect=True,
)
def test_actual_defaults_ui_catalog_admits_workflow_authoring(production_server):
    """Use the real Pack catalog/grants, not a fabricated invokable projection."""
    server, session, _authority = production_server
    if server._packvm_disabled:
        assert not any(
            status.ready_for_production
            for status in session.broker._backends.statuses
            if status.execution_kind.value == "pack_vm"
        )
    cookie, csrf, origin = _authenticate(server)
    status, response, _ = _request(
        server, "GET", _contract("GET", "/api/ui/catalog"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, response
    dynamic = response["data"]["dynamic_host"]
    assert dynamic["activation_id"] == session.activation_id
    workflow_pack = next(item for item in response["data"]["packs"] if item["pack_id"] == "tobkiri_workflow_pack")
    contributions = {
        item["operation_id"]: item
        for item in dynamic["contributions"]
        if item.get("owner_pack_id") == "tobkiri_workflow_pack"
        and item.get("kind") == "action"
    }
    for operation in ("definition.list", "operation.palette"):
        assert operation in contributions, {
            "expected": operation,
            "actual": sorted(contributions),
            "diagnostics": dynamic.get("diagnostics"),
            "quarantined": dynamic.get("quarantined_pack_ids"),
            "workflow_pack": {key: workflow_pack.get(key) for key in ("required", "enabled", "approved", "operations")},
        }
        item = contributions[operation]
        assert item["action_contract"] == "tobkiri.workflow.v4"
        assert item["mode"] == "declarative"
        assert item["provider_id"] == "tobkiri.workflow.provider"
        assert item["function_id"] == "tobkiri.workflow.provider"
        assert item["resolved_activation_id"] == session.activation_id
        assert item["owner_pack_hash"] == workflow_pack["pack_artifact_digest"]
        assert item["owner_pack_hash"] != workflow_pack["artifact_digest"]
        invoke_status, result, _ = _request(
            server, "POST", _contract("POST", "/api/ui/capability/invoke"),
            body={
                "request_id": str(uuid.uuid4()), "expires_at": time.time() + 30,
                "profile_id": dynamic["profile_id"],
                "profile_revision": dynamic["profile_revision"],
                "activation_id": dynamic["activation_id"],
                "plan_hash": dynamic["plan_hash"], "catalog_hash": dynamic["catalog_hash"],
                "contribution_id": item["contribution_id"],
                "owner_pack_id": item["owner_pack_id"],
                "contract_id": item["action_contract"], "payload": {},
            },
            headers={"Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
                     "X-Tobkiri-Request-ID": str(uuid.uuid4())},
        )
        assert invoke_status == 200, result
        key = "definitions" if operation == "definition.list" else "operations"
        assert isinstance(result["data"][key], list)


@pytest.mark.parametrize(
    "production_server", [False, True], ids=["legacy", "packvm-disabled"], indirect=True,
)
def test_actual_defaults_ui_respects_signed_file_inspect_callers(production_server):
    """Keep File Inspect behind its signed callers in both deployment modes."""
    server, session, authority = production_server
    owner = "rumi_file_inspect_pack"
    contract = "tobkiri.service.file.inspect.v1"
    operation = f"{owner}.file-inspect"
    grants = {
        g.caller.function_id
        for g in authority.list_grants()
        if g.activation_id == session.activation_id
        and g.target.operation_id == operation
        and not g.revoked
    }
    assert "defaultspack.conversation" in grants
    assert "shell.tauri.default" not in grants

    cookie, csrf, origin = _authenticate(server)
    status, response, _ = _request(
        server, "GET", _contract("GET", "/api/ui/catalog"),
        headers={"Cookie": cookie, "X-Tobkiri-Request-ID": str(uuid.uuid4())},
    )
    assert status == 200, response
    pack = next(item for item in response["data"]["packs"] if item["pack_id"] == owner)
    assert pack["enabled"] and pack["approved"]
    declared = next(item for item in pack["operations"] if item["operation_id"] == operation)
    assert declared["invokable"] is False
    dynamic = response["data"]["dynamic_host"]
    assert all(item.get("owner_pack_id") != owner for item in dynamic["contributions"])

    status, response, _ = _request(
        server, "POST", _contract("POST", "/api/ui/capability/invoke"),
        body={
            "request_id": str(uuid.uuid4()), "expires_at": time.time() + 30,
            "profile_id": dynamic["profile_id"],
            "profile_revision": dynamic["profile_revision"],
            "activation_id": dynamic["activation_id"],
            "plan_hash": dynamic["plan_hash"], "catalog_hash": dynamic["catalog_hash"],
            "contribution_id": f"pack.{owner}.{operation}",
            "owner_pack_id": owner, "contract_id": contract,
            "payload": {"name": "read", "path": "note.txt"},
        },
        headers={
            "Cookie": cookie, "Origin": origin, "X-Rumi-CSRF": csrf,
            "X-Tobkiri-Request-ID": str(uuid.uuid4()),
        },
    )
    assert status == 404, response
    assert response["data"]["code"] == "unselected_contract_contribution"

"""Real Authority/Broker approval and MCP child under an isolated Profile.

The Profile and packaged Shell artifact are test fixtures. This is not native,
external-provider, process-containment, or ordinary Defaults UI acceptance.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import time

import pytest

from core_runtime.authority.ui_operator import sign_ui_operator
from core_runtime.authority.v4 import AuthorityDenied
from core_runtime import native_provider_prepare_ipc as ipc
from core_runtime.mcp.connection_owner import CALL, CONNECT, CONTRACT_ID, DISCONNECT, LIST, PREPARE
from ecosystem.rumi_mcp_gateway_pack.runtime import gateway
from ecosystem.rumi_workspace_mount_pack.runtime.mounts import WorkspaceMountStore
from tests.test_mcp_connection_owner import connection_request as connection_request
from tests.test_production_frontend_contract_http import _ShellPolicyPackVmBackend
from ecosystem.defaultspack.backend.sandbox.isolation.resources import packvm_guest_runner as runner
from scripts.build_packvm_guest_bundle import build_guest_bundle
from tobkiri_host.effects import ProviderOutcome
from tobkiri_host.errors import ProviderExecutionError, ResolutionError
from tobkiri_host.native_mcp_gateway import run_mcp_gateway
from tobkiri_protocol.canonical import canonical_json


_EFFECT = "tobkiri.service.interactive-effect.v1"
_APPROVAL = "tobkiri.service.interactive-approval.v1"
_COORDINATOR = "rumi_host_authority_bridge_pack.host-authority.interactive-effect"
_OWNER = {op: op + ".service" for op in (PREPARE, CONNECT, CALL, LIST, DISCONNECT)}
_RUNTIME_ROOT = Path(__file__).resolve().parents[1]
_GATEWAY = "rumi_mcp_gateway_pack.mcp-gateway.call"
_EXECUTOR = "rumi_tool_mcp_executor_pack.tool-executor.mcp"
_EXECUTE = "rumi_tool_mcp_executor_pack.tool-mcp-execute"
pytestmark = pytest.mark.skipif(os.name != "posix", reason="staged child fixture requires POSIX")


def _await_effect_state(invoke, effect_id, expected, *, timeout=30.0):
    """Observe one already-resumed effect until it reaches a terminal state."""

    deadline = time.monotonic() + timeout
    while True:
        status = invoke(
            _EFFECT,
            "interactive_effect.manage",
            {"phase": "status", "effect_id": effect_id},
        )
        if status["state"] == expected:
            return status
        assert status["state"] in {"claimed", "dispatched"}, status
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            pytest.fail(f"effect did not reach {expected}: {status}")
        time.sleep(min(0.05, remaining))


class _McpGatewayBackend(_ShellPolicyPackVmBackend):
    """Test transport: execute verified bytes in fresh isolated Python children.

    The production Broker/Host bridge and Pack entrypoint are real. This adapter
    does not claim the VM, attested channel, or full OS sandbox acceptance.
    """

    _PACK_ID = "rumi_mcp_gateway_pack"
    _FUNCTION_ID = _GATEWAY
    _CONTRACT_ID = runner.PACKVM_MCP_CONTRACT
    _OPERATION_ID = runner.PACKVM_MCP_OPERATION

    def __init__(self, root):
        super().__init__()
        self._staged = root / "gateway.py"
        self._archive = root / "runner.pyz"
        self._archive.write_bytes(build_guest_bundle(_RUNTIME_ROOT))
        self._bridge = None
        self._execute_abi = self._child

    def bind_capability_bridge(self, callback):
        assert self._bridge is None
        self._bridge = callback

    def materialize(self, binding, reservation_id):
        evidence = super().materialize(binding, reservation_id)
        artifact = self._artifact_resolver(binding)
        contents = next(item.content for item in artifact.files
                        if item.path == artifact.implementation_path)
        if self._staged.exists():
            self._staged.chmod(0o600)
        self._staged.write_bytes(contents)
        self._staged.chmod(0o400)
        return evidence

    def _child(self, operation_id, payload):
        child = subprocess.run(
            [sys.executable, "-I", "-S", str(self._archive), "--execute", str(self._staged)],
            input=json.dumps({"contract_id": self._CONTRACT_ID,
                              "operation_id": operation_id, "payload": payload}),
            text=True, capture_output=True, timeout=5, check=True,
        )
        return json.loads(child.stdout)

    def invoke(self, request):
        bridge = runner._validate_bridge_request(
            dict(super().invoke(request).payload), operation_id=request.operation_id,
        )
        response = self._bridge(request, bridge)
        checked = runner._validate_bridge_result(response, bridge["continuation"])
        terminal = self._child(request.operation_id, {
            "continuation": bridge["continuation"], "bridge_result": checked,
        })
        assert terminal["kind"] == runner.PACKVM_INVOKE_RESULT_KIND
        return ProviderOutcome(terminal["outcome"])


def _edge(caller, provider, contract, operation, mode="profile_grant"):
    return {
        "caller_function_id": caller,
        "target_provider_id": provider,
        "contract_id": contract,
        "operation_id": operation,
        "authority_mode": mode,
        "requested_scope_template": {
            "capability": "operation.invoke",
            "dimensions": {"contract": [contract], "operation": [operation]},
            "quotas": {},
            "exact_request_digest": None,
            "opaque": False,
        },
    }


def _typed_mcp_fixture(path):
    """Run the compiled typed guest behind the test's Launcher transport."""
    from wasmtime import Config, Engine, Store
    from wasmtime.component import Component, Linker

    config = Config()
    config.target = "pulley64"
    config.consume_fuel = True
    engine = Engine(config)
    guest = Component(engine, path.read_bytes())
    assert set(guest.type.imports(engine)) == {"tobkiri:core/types@1.2.0"}
    data = guest.get_export_index("local:mcp-gateway/data@1.0.0")
    assert data is not None

    def run(phase, payload):
        store = Store(engine)
        store.set_limits(memory_size=ipc.MCP_GATEWAY_MINIMUM_MEMORY, memories=1)
        store.set_fuel(500_000_000)
        instance = Linker(engine).instantiate(store, guest)
        export = guest.get_export_index(phase, data)
        assert export is not None
        function = instance.get_func(store, export)
        assert function is not None
        result = function(store, canonical_json(payload).decode())
        function.post_return(store)
        assert isinstance(result, str), result
        value = json.loads(result)
        assert result.encode() == canonical_json(value)
        return value

    return run


def test_native_mcp_projection_cannot_change_the_approved_call():
    """Reject changed guest arguments before invoking the connection owner."""
    request = {"connection_id": "mcp_test", "tool": "ping", "arguments": {}}

    def project(phase, payload):
        assert phase == "prepare-call"
        return {**payload, "tool": "different"}

    def call_host(_request):
        pytest.fail("a changed request reached the Host")

    with pytest.raises(AuthorityDenied, match="changed its captured call"):
        run_mcp_gateway(request, project, call_host, lambda: None)


@pytest.fixture(params=["packvm", "native"])
def mcp_session(tmp_path, monkeypatch, request):
    from tests.conformance_support.host_profile import captured_host_profile

    edges = (
        [
            _edge("shell.tauri.default", _GATEWAY,
                  runner.PACKVM_MCP_CONTRACT, runner.PACKVM_MCP_OPERATION),
            _edge("shell.tauri.default", _EXECUTOR, "tobkiri.service.tool.execute.v1", _EXECUTE),
            _edge(_EXECUTOR, _GATEWAY, runner.PACKVM_MCP_CONTRACT, runner.PACKVM_MCP_OPERATION),
            _edge(_GATEWAY, _OWNER[CALL], CONTRACT_ID, CALL),
            _edge(_COORDINATOR, _OWNER[PREPARE], CONTRACT_ID, PREPARE),
            _edge(_COORDINATOR, _OWNER[CONNECT], CONTRACT_ID, CONNECT, "interactive_only"),
            _edge("shell.tauri.default", _OWNER[LIST], CONTRACT_ID, LIST),
            _edge("shell.tauri.default", _OWNER[CALL], CONTRACT_ID, CALL),
            _edge("shell.tauri.default", _OWNER[DISCONNECT], CONTRACT_ID, DISCONNECT),
            _edge(
                _OWNER[PREPARE],
                "rumi_workspace_mount_pack.workspace-mount.resource",
                "tobkiri.resource.workspace.v1",
                "rumi_workspace_mount_pack.workspace-resource",
            ),
            _edge(
                _OWNER[CONNECT],
                "rumi_workspace_mount_pack.workspace-mount.resource",
                "tobkiri.resource.workspace.v1",
                "rumi_workspace_mount_pack.workspace-resource",
            ),
            _edge(
                _OWNER[CALL],
                "rumi_workspace_mount_pack.workspace-mount.resource",
                "tobkiri.resource.workspace.v1",
                "rumi_workspace_mount_pack.workspace-resource",
            ),
        ]
    )
    phases = []
    prepared = {}
    native = request.param == "native"
    if native:
        typed_path = os.environ.get("TOBKIRI_TEST_MCP_GATEWAY_WASM")
        execute = _typed_mcp_fixture(Path(typed_path)) if typed_path else None

        def invoke(borrow):
            borrow.assert_current()
            payload = dict(borrow.input)
            request_id = borrow.context.request_id
            phases.append((borrow.context.caller_principal, request_id, borrow.phase))
            if borrow.phase == "prepare-call":
                assert request_id not in prepared
                bridge = gateway.tobkiri_packvm_invoke(
                    runner.PACKVM_MCP_OPERATION, payload,
                )
                prepared[request_id] = bridge
                expected = runner._mcp_bridge_payload(bridge["request"])
            else:
                bridge = prepared.pop(request_id)
                continuation = bridge["continuation"]
                checked = runner._validate_bridge_outcome(payload)
                expected = gateway.tobkiri_packvm_invoke(
                    runner.PACKVM_MCP_OPERATION,
                    {
                        "continuation": continuation,
                        "bridge_result": {
                            **continuation,
                            "kind": runner.PACKVM_BRIDGE_RESULT_KIND,
                            "result": checked,
                        },
                    },
                )
            result = execute(borrow.phase, payload) if execute is not None else expected
            assert result == expected
            borrow.assert_current()
            return result

        monkeypatch.setattr(
            ipc, "capture_launcher_mcp_gateway", lambda: ("sha256:" + "b" * 64, invoke),
        )

    with captured_host_profile(
        tmp_path, monkeypatch,
        packs=("tobkiri_mcp_connection_pack", "rumi_mcp_gateway_pack", "rumi_tool_mcp_executor_pack"),
        edges=edges, backends=() if native else (_McpGatewayBackend(tmp_path),),
    ) as (session, store):
        if native:
            publish = session.native_provider_runtime_publish
            assert publish is not None
            publish("fixture-launcher-runtime", lambda: None)
        mounts = WorkspaceMountStore("defaults", user_data_root=tmp_path / "user-data")
        mounted = mounts.mount("workspace", str(tmp_path), expected_revision=0)
        mounts.select("workspace", expected_revision=mounted["revision"])
        yield session, store, phases if native else None


def test_real_broker_approves_one_owned_mcp_start_and_rejects_foreign_resume(
    mcp_session,
    connection_request,
    tmp_path,
    monkeypatch,
):
    from core_runtime.bootstrap import profile_capture
    from tobkiri_host.broker import RequestBroker

    session, authority, phases = mcp_session
    caller_scopes = []
    prepared_scopes = []
    original_invoke = RequestBroker.invoke
    original_prepared = RequestBroker.invoke_prepared

    def observe_invoke(broker, frame, *args, **kwargs):
        if (
            frame.contract_id == _EFFECT
            and frame.operation_id == "interactive_effect.manage"
            and frame.payload.get("phase") == "resume"
        ):
            caller_scopes.append(profile_capture._PROFILE_CAPTURE_SCOPE.get())
        return original_invoke(broker, frame, *args, **kwargs)

    def observe_prepared(broker, snapshot, *args, **kwargs):
        if snapshot.operation_id == CONNECT:
            prepared_scopes.append(profile_capture._PROFILE_CAPTURE_SCOPE.get())
        return original_prepared(broker, snapshot, *args, **kwargs)

    monkeypatch.setattr(RequestBroker, "invoke", observe_invoke)
    monkeypatch.setattr(RequestBroker, "invoke_prepared", observe_prepared)

    def invoke(contract, operation, payload, *, owner="mcp-owner-session"):
        return session.invoke(contract, operation, {**payload, "_session_id": owner})

    pending = invoke(
        _EFFECT,
        "interactive_effect.manage",
        {
            "phase": "prepare",
            "effect_kind": "mcp_connect",
            "request": connection_request,
        },
    )
    assert pending["state"] == "approval_pending"
    assert invoke(CONTRACT_ID, LIST, {}) == {"connections": []}
    resume = {"phase": "resume", "effect_id": pending["effect_id"]}
    assert invoke(_EFFECT, "interactive_effect.manage", resume)["state"] == "approval_pending"
    with pytest.raises(ProviderExecutionError, match="provider execution failed"):
        invoke(_EFFECT, "interactive_effect.manage", resume, owner="foreign-session")
    # An identifier or a request-shaped payload does not grant the execute edge.
    with pytest.raises(AuthorityDenied, match="captured Shell caller edge"):
        invoke(CONTRACT_ID, CONNECT, {"request": connection_request, "plan": {}})
    approval_id = pending["approval_request_id"]
    approval = invoke(_APPROVAL, "interactive_approval.get", {"request_id": approval_id})
    invoke(
        _APPROVAL,
        "interactive_approval.approve",
        {
            "request_id": approval_id,
            "confirmation_text": "EXECUTE",
            "ui_operator": sign_ui_operator(
                approval_id,
                nonce="mcp-connection-approval",
                decision="approve",
                request_snapshot_digest=approval["request_snapshot_digest"],
                typed_confirmation_digest=approval["typed_confirmation_digest"],
            ),
        },
    )
    resumed = invoke(_EFFECT, "interactive_effect.manage", resume)
    assert resumed["state"] in {"claimed", "dispatched", "succeeded"}
    if resumed["state"] != "succeeded":
        resumed = _await_effect_state(invoke, pending["effect_id"], "succeeded")
    assert resumed["state"] == "succeeded"
    assert len(prepared_scopes) == 1 and prepared_scopes[0] is not None
    assert caller_scopes and all(scope is not None for scope in caller_scopes)
    assert all(prepared_scopes[0] is not scope for scope in caller_scopes)
    assert profile_capture._PROFILE_CAPTURE_SCOPE.get() is None
    connections = invoke(CONTRACT_ID, LIST, {})["connections"]
    assert len(connections) == 1 and connections[0]["status"] == "connected"
    assert invoke(CONTRACT_ID, LIST, {}, owner="foreign-session") == {"connections": []}
    assert invoke(_EFFECT, "interactive_effect.manage", resume)["state"] == "succeeded"
    assert invoke(CONTRACT_ID, LIST, {})["connections"] == connections
    call = {
        "connection_id": connections[0]["connection_id"],
        "tool": "ping",
        "arguments": {"value": 42},
    }
    result = invoke(CONTRACT_ID, CALL, call)
    assert result["is_error"] is False
    assert json.loads(result["result"])["arguments"] == {"value": 42}
    calls = tmp_path / "calls.jsonl"
    assert len(calls.read_text().splitlines()) == 1
    for payload, owner in (
        (call, "foreign-session"),
        ({**call, "tool": "blocked"}, "mcp-owner-session"),
    ):
        with pytest.raises(ProviderExecutionError, match="provider execution failed"):
            invoke(CONTRACT_ID, CALL, payload, owner=owner)
        assert len(calls.read_text().splitlines()) == 1
    with pytest.raises(ResolutionError, match="input schema validation failed"):
        invoke(CONTRACT_ID, CALL, {**call, "approved": True})
    assert len(calls.read_text().splitlines()) == 1
    assert invoke(CONTRACT_ID, LIST, {})["connections"] == connections
    for count, (contract, operation) in enumerate((
        (runner.PACKVM_MCP_CONTRACT, runner.PACKVM_MCP_OPERATION),
        ("tobkiri.service.tool.execute.v1", _EXECUTE),
    ), start=2):
        nested = invoke(contract, operation, call)
        assert nested["is_error"] is False, nested
        assert json.loads(nested["result"])["arguments"] == {"value": 42}
        assert len(calls.read_text().splitlines()) == count
        denied = invoke(contract, operation, call, owner="foreign-session")
        assert denied["is_error"] is True
        assert len(calls.read_text().splitlines()) == count
    if phases is not None:
        assert len(phases) == 8
        for start, projection in zip(phases[::2], phases[1::2], strict=True):
            assert start[:2] == projection[:2]
            assert (start[2], projection[2]) == ("prepare-call", "project-result")
        assert len({principal for principal, _, _ in phases}) == 2
        assert len({request_id for _, request_id, _ in phases}) == 4
    invoke(CONTRACT_ID, DISCONNECT, {"connection_id": connections[0]["connection_id"]})
    assert invoke(CONTRACT_ID, LIST, {}) == {"connections": []}
    assert "committed" in {event["event_state"] for event in authority.audit_events()}

"""Bind one optional MCP call to the existing Host-owned connection."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from core_runtime.authority.v4 import AuthorityDenied
from core_runtime.native_provider_prepare_ipc import (
    MCP_GATEWAY_MINIMUM_MEMORY,
    McpGatewayPhase,
)
from tobkiri_protocol.canonical import canonical_json

from .native_wasm_invocation import NativeWasmInvocationBackend

MCP_GATEWAY_PACK = "rumi_mcp_gateway_pack"
MCP_GATEWAY_FUNCTION = "rumi_mcp_gateway_pack.mcp-gateway.call"
MCP_GATEWAY_OPERATION = (
    "tobkiri.service.mcp.tool.call.v1",
    "rumi_mcp_gateway_pack.mcp-tool-call",
)
MCP_GATEWAY_ARTIFACT = (
    "sha256:c40504befcc685174c4085d5458887d20ece0bdac74a4b216c662b99b3a479e8"
)
MCP_GATEWAY_IMPLEMENTATION = (
    "sha256:8e4ffd7d83e78a528f233fd8a36b40392e58b5d9456c563996f9baf211c4b7c1"
)
MCP_GATEWAY_REVISION = (
    "sha256:d1117f854fadb21187afcade4c13675587b2b129f71237c2a689bf6a791e333e"
)
MCP_EXECUTOR_FUNCTION = "rumi_tool_mcp_executor_pack.tool-executor.mcp"
MCP_EXECUTOR_OPERATION = "rumi_tool_mcp_executor_pack.tool-mcp-execute"
MCP_EXECUTOR_ARTIFACT = (
    "sha256:bdc3681bfce5331693cb5f1bd6ee64c49ab02b68144df8cf66f846f2d662c450"
)
MCP_EXECUTOR_IMPLEMENTATION = (
    "sha256:1ba281d8b5a5813dbb7578e0156beeb086f96718b8e670e9da8f9c7096cbdd20"
)
MCP_EXECUTOR_REVISION = (
    "sha256:27f48765aaca779b16b0dd64751f9cc2ffedba3d87c9ce9e139e4695abee4468"
)
MCP_HOST_PACK = "tobkiri_mcp_connection_pack"
MCP_HOST_FUNCTION = "mcp.connection.call.service"
MCP_HOST_OPERATION = ("tobkiri.service.mcp.connection.v1", "mcp.connection.call")
MCP_HOST_ARTIFACT = (
    "sha256:47d7cdb44a13fe2d56ea2e8c0b9c0c1ec46f14511feed58f22259be10cd28df5"
)
MCP_HOST_IMPLEMENTATION = (
    "sha256:a1fab9e71a60fa3b3b2befeaec6f7080ac3294bb8844272055390edf37443a9f"
)
MCP_HOST_REVISION = (
    "sha256:57c40f4779dce5e36c9a5ed5a8cbd483ef657246035494d4c3409bf5f7411d8f"
)
# The old result envelope used 496 of the 512 KiB available on the bridge.
MCP_HOST_OUTCOME_LIMIT = 512 * 1024 - 496


class NativeMcpGatewayBackend(NativeWasmInvocationBackend):
    """Borrow one live signed Gateway invocation through Launcher Wasm."""

    backend_id = "tobkiri.native-mcp-gateway-v1"
    memory_reservation_bytes = MCP_GATEWAY_MINIMUM_MEMORY


def run_mcp_gateway(
    payload: Mapping[str, Any],
    execute: Callable[[McpGatewayPhase, Mapping[str, Any]], dict[str, Any]],
    call_host: Callable[[Mapping[str, Any]], dict[str, Any]],
    assert_current: Callable[[], None],
) -> dict[str, Any]:
    """Validate and project data around exactly one authorized Host call."""
    assert_current()
    original_wire = canonical_json(payload)
    prepared = execute("prepare-call", payload)
    assert_current()
    if canonical_json(prepared) != original_wire:
        raise AuthorityDenied("native MCP Gateway changed its captured call")
    outcome = call_host(prepared)
    assert_current()
    return execute("project-result", outcome)

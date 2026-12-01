//! Select the original MCP tool-call route and its Host-owned connection call.
use super::*;

pub(super) const MCP_EXECUTOR_CALLER: &str = "rumi_tool_mcp_executor_pack.tool-executor.mcp";
pub(super) const MCP_GATEWAY_CALL_REVISION: &str =
    "sha256:d1117f854fadb21187afcade4c13675587b2b129f71237c2a689bf6a791e333e";
pub(super) const MCP_GATEWAY_IMPLEMENTATION: &str =
    "sha256:8e4ffd7d83e78a528f233fd8a36b40392e58b5d9456c563996f9baf211c4b7c1";
pub(super) const MCP_CONNECTION_CALL_REVISION: &str =
    "sha256:57c40f4779dce5e36c9a5ed5a8cbd483ef657246035494d4c3409bf5f7411d8f";
pub(super) const MCP_CONNECTION_IMPLEMENTATION: &str =
    "sha256:a1fab9e71a60fa3b3b2befeaec6f7080ac3294bb8844272055390edf37443a9f";

const MCP_GATEWAY_EXECUTION: Execution = Execution {
    backend: "tobkiri.python-pack-v4",
    kind: "pack_vm",
    domain: "dedicated_process",
};

pub(super) static MCP_GATEWAY_CALL: Route = Route {
    pack: "rumi_mcp_gateway_pack",
    function: "rumi_mcp_gateway_pack.mcp-gateway.call",
    contract: "tobkiri.service.mcp.tool.call.v1",
    operation: "rumi_mcp_gateway_pack.mcp-tool-call",
    variant: "rumi_mcp_gateway_pack.mcp-gateway.call.python",
    execution: MCP_GATEWAY_EXECUTION,
};

pub(super) static MCP_CONNECTION_CALL: Route = Route {
    pack: "tobkiri_mcp_connection_pack",
    function: "mcp.connection.call.service",
    contract: "tobkiri.service.mcp.connection.v1",
    operation: "mcp.connection.call",
    variant: "mcp.connection.call.service.python",
    execution: PYTHON_HOST,
};

/// The exact selected legacy Gateway call and its nested Host connection call.
pub struct OriginalMcpGatewayChoice<'a> {
    _active: &'a OriginalActiveProfile,
    pins: [OriginalRoutePin; 2],
}

impl<'a> OriginalMcpGatewayChoice<'a> {
    /// Select the Gateway only when both original Profile grants match this release.
    pub fn select(
        active: &'a OriginalActiveProfile,
        budget: &Arc<dyn AllocationBudget>,
    ) -> Result<Option<Self>> {
        let Some(pins) = select_mcp_gateway_records(active.records(), budget)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            _active: active,
            pins,
        }))
    }

    /// Return `[tool executor -> Gateway, Gateway -> Host call]` in signed order.
    pub fn pins(&self) -> &[OriginalRoutePin; 2] {
        &self.pins
    }
}

pub(super) fn select_mcp_gateway_records(
    active: (&CoreValue, &CoreValue, &CoreValue),
    budget: &Arc<dyn AllocationBudget>,
) -> Result<Option<[OriginalRoutePin; 2]>> {
    if !is_text(active.0, "profile_id", "defaults") {
        return Ok(None);
    }
    let Some(records) = selected_desktop_shell_records(active, budget)? else {
        return Ok(None);
    };
    let Some(gateway) = records.select_route(MCP_EXECUTOR_CALLER, &MCP_GATEWAY_CALL)? else {
        return Ok(None);
    };
    let Some(host_call) = records.select_route(gateway.function_id(), &MCP_CONNECTION_CALL)? else {
        return Ok(None);
    };
    if gateway.contract_revision_digest() != MCP_GATEWAY_CALL_REVISION
        || gateway.function_implementation_digest() != MCP_GATEWAY_IMPLEMENTATION
        || host_call.contract_revision_digest() != MCP_CONNECTION_CALL_REVISION
        || host_call.function_implementation_digest() != MCP_CONNECTION_IMPLEMENTATION
    {
        return Ok(None);
    }
    Ok(Some([gateway, host_call]))
}

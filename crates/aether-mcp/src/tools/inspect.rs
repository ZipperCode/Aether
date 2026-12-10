use crate::error::McpError;
use crate::protocol::{SERVER_NAME, SERVER_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::ToolOutput;
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct ServerInfoTool;

#[async_trait]
impl McpTool for ServerInfoTool {
    fn name(&self) -> &'static str {
        "server_info"
    }

    fn description(&self) -> &'static str {
        "Return Aether gateway version, MCP server capabilities, and operational runtime info."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, _args: Value) -> Result<ToolOutput, McpError> {
        let aether_version = ctx.admin.get_system_version().await?;
        let payload = json!({
            "mcp_server": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION,
                "protocol_versions": SUPPORTED_PROTOCOL_VERSIONS,
                "registered_tools_count": ctx.registered_tools_count,
            },
            "runtime": {
                "backup_dir": ctx.backup_dir.as_ref().map(|p| p.display().to_string()),
                "upstream_proxy_configured": ctx.default_upstream_proxy.is_some(),
            },
            "aether": aether_version,
        });
        Ok(ToolOutput::ok(payload))
    }
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ServerInfoTool);
}

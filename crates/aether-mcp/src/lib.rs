pub mod admin_client;
pub mod domain;
pub mod error;
pub mod probe;
pub mod protocol;
pub mod redact;
pub mod tools;
pub mod transport;
pub mod types;

pub use admin_client::AdminClient;
pub use error::{JsonRpcErrorCode, McpError};
pub use probe::{ProbeClient, ProbeConfig};
pub use tools::{register_all_tools, McpTool, ToolContext, ToolRegistry};
pub use transport::{build_mcp_router, build_mcp_router_with_registry, McpServerConfig};
pub use types::{DryRunPlan, PlannedAction, StepReport, ToolOutput, VerifyEvidence};

pub mod analytics;
pub mod crud;
pub mod infra;
pub mod inspect;
pub mod models;
pub mod oauth;
pub mod onboard;
pub mod routing;
pub mod triage;

use crate::admin_client::AdminClient;
use crate::error::McpError;
use crate::types::ToolOutput;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub admin: AdminClient,
    pub backup_dir: Option<PathBuf>,
    pub default_upstream_proxy: Option<String>,
    pub registered_tools_count: usize,
}

#[async_trait]
pub trait McpTool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn input_schema(&self) -> Value;
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError>;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<&'static str, Arc<dyn McpTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: McpTool + 'static>(&mut self, tool: T) {
        let name = tool.name();
        self.tools.insert(name, Arc::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn McpTool>> {
        self.tools.get(name).cloned()
    }

    pub fn list(&self) -> Vec<Arc<dyn McpTool>> {
        self.tools.values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

pub fn register_all_tools(registry: &mut ToolRegistry) {
    inspect::register_tools(registry);
    onboard::register_tools(registry);
    models::register_tools(registry);
    routing::register_tools(registry);
    triage::register_tools(registry);
    oauth::register_tools(registry);
    infra::register_tools(registry);
    crud::register_tools(registry);
    analytics::register_tools(registry);
}

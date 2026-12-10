use super::providers::extract_list;
use super::{encode_path_segment, AdminClient};
use crate::error::McpError;
use serde_json::Value;

impl AdminClient {
    pub async fn list_routing_groups(&self) -> Result<Vec<Value>, McpError> {
        let payload = self.get_json("/api/admin/routing/groups").await?;
        Ok(extract_list(payload, &["groups", "items", "data"]))
    }

    pub async fn get_routing_group(&self, group_id: &str) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.get_json(&format!("/api/admin/routing/groups/{gid}"))
            .await
    }

    pub async fn list_routing_group_versions(&self, group_id: &str) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.get_json(&format!("/api/admin/routing/groups/{gid}/versions"))
            .await
    }

    pub async fn create_routing_group(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/routing/groups", Some(body))
            .await
    }

    pub async fn update_routing_group(
        &self,
        group_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.patch_json(&format!("/api/admin/routing/groups/{gid}"), Some(body))
            .await
    }

    pub async fn dry_run_routing_group(
        &self,
        group_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.post_json(&format!("/api/admin/routing/groups/{gid}/dry-run"), body)
            .await
    }

    pub async fn publish_routing_group(
        &self,
        group_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.post_json(&format!("/api/admin/routing/groups/{gid}/publish"), body)
            .await
    }

    pub async fn delete_routing_group(&self, group_id: &str) -> Result<Value, McpError> {
        let gid = encode_path_segment(group_id);
        self.delete_json(&format!("/api/admin/routing/groups/{gid}"))
            .await
    }

    pub async fn list_routing_bindings(&self) -> Result<Vec<Value>, McpError> {
        let payload = self.get_json("/api/admin/routing/bindings").await?;
        Ok(extract_list(payload, &["bindings", "items", "data"]))
    }

    pub async fn create_routing_binding(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/routing/bindings", Some(body))
            .await
    }

    pub async fn update_routing_binding(
        &self,
        binding_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let bid = encode_path_segment(binding_id);
        self.patch_json(&format!("/api/admin/routing/bindings/{bid}"), Some(body))
            .await
    }

    pub async fn delete_routing_binding(&self, binding_id: &str) -> Result<Value, McpError> {
        let bid = encode_path_segment(binding_id);
        self.delete_json(&format!("/api/admin/routing/bindings/{bid}"))
            .await
    }
}

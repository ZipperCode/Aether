use super::{encode_path_segment, AdminClient};
use crate::error::McpError;
use serde_json::Value;

impl AdminClient {
    pub async fn get_pool_overview(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/pool/overview").await
    }

    pub async fn get_provider_pool_status(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json(&format!("/api/admin/providers/{pid}/pool-status"))
            .await
    }

    pub async fn get_scheduling_presets(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/pool/scheduling-presets").await
    }

    pub async fn list_pool_keys(
        &self,
        provider_id: &str,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json_query(&format!("/api/admin/pool/{pid}/keys"), query)
            .await
    }

    pub async fn get_pool_scores(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json(&format!("/api/admin/pool/{pid}/scores"))
            .await
    }

    pub async fn resolve_pool_selection(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/pool/{pid}/keys/resolve-selection"),
            Some(body),
        )
        .await
    }

    pub async fn create_pool_selection_snapshot(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/pool/{pid}/keys/selection-snapshot"),
            Some(body),
        )
        .await
    }

    pub async fn batch_update_pool_keys(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.patch_json(
            &format!("/api/admin/pool/{pid}/keys/batch-update"),
            Some(body),
        )
        .await
    }

    pub async fn batch_action_pool_keys(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/pool/{pid}/keys/batch-action"),
            Some(body),
        )
        .await
    }

    pub async fn get_pool_batch_delete_task(
        &self,
        provider_id: &str,
        task_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let tid = encode_path_segment(task_id);
        self.get_json(&format!(
            "/api/admin/pool/{pid}/keys/batch-delete-task/{tid}"
        ))
        .await
    }

    pub async fn cleanup_banned_pool_keys(
        &self,
        provider_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(&format!("/api/admin/pool/{pid}/keys/cleanup-banned"), body)
            .await
    }

    pub async fn clear_pool_cooldown(
        &self,
        provider_id: &str,
        key_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/providers/{pid}/pool/clear-cooldown/{kid}"),
            None,
        )
        .await
    }

    pub async fn reset_pool_cost(
        &self,
        provider_id: &str,
        key_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/providers/{pid}/pool/reset-cost/{kid}"),
            None,
        )
        .await
    }
}

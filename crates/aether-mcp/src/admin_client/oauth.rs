use super::{encode_path_segment, AdminClient, DEFAULT_POLL_INTERVAL, DEFAULT_POLL_TIMEOUT};
use crate::error::McpError;
use serde_json::Value;
use std::time::Duration;

impl AdminClient {
    pub async fn list_supported_oauth_types(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/provider-oauth/supported-types")
            .await
    }

    pub async fn import_refresh_token(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/provider-oauth/providers/{pid}/import-refresh-token"),
            Some(body),
        )
        .await
    }

    pub async fn batch_import_oauth(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/provider-oauth/providers/{pid}/batch-import"),
            Some(body),
        )
        .await
    }

    pub async fn start_batch_import_oauth_task(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/provider-oauth/providers/{pid}/batch-import/tasks"),
            Some(body),
        )
        .await
    }

    pub async fn get_batch_import_oauth_task(
        &self,
        provider_id: &str,
        task_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let tid = encode_path_segment(task_id);
        self.get_json(&format!(
            "/api/admin/provider-oauth/providers/{pid}/batch-import/tasks/{tid}"
        ))
        .await
    }

    pub async fn batch_import_oauth_and_wait(
        &self,
        provider_id: &str,
        body: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, McpError> {
        let started = self
            .start_batch_import_oauth_task(provider_id, body)
            .await?;
        let Some(task_id) = started
            .get("task_id")
            .or_else(|| started.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            return Ok(started);
        };
        let pid = encode_path_segment(provider_id);
        let tid = encode_path_segment(task_id);
        let status_path =
            format!("/api/admin/provider-oauth/providers/{pid}/batch-import/tasks/{tid}");
        self.poll_async_task(
            &status_path,
            DEFAULT_POLL_INTERVAL,
            timeout.unwrap_or(DEFAULT_POLL_TIMEOUT),
        )
        .await
    }

    pub async fn refresh_key_oauth(
        &self,
        key_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/provider-oauth/keys/{kid}/refresh"),
            body,
        )
        .await
    }

    pub async fn initialize_antigravity_key_project(
        &self,
        key_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/provider-oauth/keys/{kid}/initialize-project"),
            body,
        )
        .await
    }

    pub async fn consume_codex_reset_credit(
        &self,
        key_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/endpoints/keys/{kid}/codex-reset-credit/consume"),
            body,
        )
        .await
    }
}

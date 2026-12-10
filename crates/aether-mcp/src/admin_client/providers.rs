use super::{encode_path_segment, AdminClient, DEFAULT_POLL_INTERVAL, DEFAULT_POLL_TIMEOUT};
use crate::error::McpError;
use serde_json::{json, Value};

pub const BATCH_DELETE_KEYS_CHUNK_SIZE: usize = 100;

impl AdminClient {
    pub async fn list_providers_summary(&self) -> Result<Vec<Value>, McpError> {
        self.collect_paginated(
            "/api/admin/providers/summary",
            &[],
            &["items", "providers", "data"],
            100,
        )
        .await
    }

    pub async fn get_provider_summary(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json(&format!("/api/admin/providers/{pid}/summary"))
            .await
    }

    pub async fn get_provider_health_monitor(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json(&format!("/api/admin/providers/{pid}/health-monitor"))
            .await
    }

    pub async fn get_provider_mapping_preview(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.get_json(&format!("/api/admin/providers/{pid}/mapping-preview"))
            .await
    }

    pub async fn create_provider(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/providers", Some(body)).await
    }

    pub async fn update_provider(&self, provider_id: &str, body: Value) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.patch_json(&format!("/api/admin/providers/{pid}"), Some(body))
            .await
    }

    pub async fn delete_provider(&self, provider_id: &str) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let initial = self
            .delete_json(&format!("/api/admin/providers/{pid}"))
            .await?;
        if let Some(task_id) = initial
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let tid = encode_path_segment(task_id);
            let status_path = format!("/api/admin/providers/{pid}/delete-task/{tid}");
            return self
                .poll_async_task(&status_path, DEFAULT_POLL_INTERVAL, DEFAULT_POLL_TIMEOUT)
                .await;
        }
        Ok(initial)
    }

    pub async fn list_provider_endpoints(&self, provider_id: &str) -> Result<Vec<Value>, McpError> {
        let pid = encode_path_segment(provider_id);
        let payload = self
            .get_json(&format!("/api/admin/endpoints/providers/{pid}/endpoints"))
            .await?;
        Ok(extract_list(payload, &["endpoints", "items", "data"]))
    }

    pub async fn create_provider_endpoint(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/endpoints/providers/{pid}/endpoints"),
            Some(body),
        )
        .await
    }

    pub async fn get_endpoint(&self, endpoint_id: &str) -> Result<Value, McpError> {
        let eid = encode_path_segment(endpoint_id);
        self.get_json(&format!("/api/admin/endpoints/{eid}")).await
    }

    pub async fn update_endpoint(&self, endpoint_id: &str, body: Value) -> Result<Value, McpError> {
        let eid = encode_path_segment(endpoint_id);
        self.put_json(&format!("/api/admin/endpoints/{eid}"), Some(body))
            .await
    }

    pub async fn delete_endpoint(&self, endpoint_id: &str) -> Result<Value, McpError> {
        let eid = encode_path_segment(endpoint_id);
        self.delete_json(&format!("/api/admin/endpoints/{eid}"))
            .await
    }

    pub async fn get_default_endpoint_body_rules(
        &self,
        api_format: &str,
    ) -> Result<Value, McpError> {
        let fmt = encode_path_segment(api_format);
        self.get_json(&format!("/api/admin/endpoints/defaults/{fmt}/body-rules"))
            .await
    }

    pub async fn list_provider_keys(&self, provider_id: &str) -> Result<Vec<Value>, McpError> {
        let pid = encode_path_segment(provider_id);
        self.collect_paginated(
            &format!("/api/admin/endpoints/providers/{pid}/keys"),
            &[],
            &["keys", "items", "data"],
            1000,
        )
        .await
    }

    pub async fn create_provider_key(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/endpoints/providers/{pid}/keys"),
            Some(body),
        )
        .await
    }

    pub async fn update_key(&self, key_id: &str, body: Value) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.put_json(&format!("/api/admin/endpoints/keys/{kid}"), Some(body))
            .await
    }

    pub async fn delete_key(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.delete_json(&format!("/api/admin/endpoints/keys/{kid}"))
            .await
    }

    /// Deletes provider keys in chunks of at most 100 IDs per gateway contract.
    pub async fn batch_delete_keys(&self, key_ids: &[String]) -> Result<Value, McpError> {
        if key_ids.is_empty() {
            return Ok(json!({
                "success_count": 0,
                "failed_count": 0,
                "failed": [],
                "chunks": 0,
            }));
        }

        let mut total_success = 0u64;
        let mut total_failed = 0u64;
        let mut failed_items = Vec::new();
        let mut chunks = 0usize;

        for chunk in key_ids.chunks(BATCH_DELETE_KEYS_CHUNK_SIZE) {
            chunks += 1;
            let resp = self
                .post_json(
                    "/api/admin/endpoints/keys/batch-delete",
                    Some(json!({ "ids": chunk })),
                )
                .await?;
            total_success += resp
                .get("success_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            total_failed += resp
                .get("failed_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let Some(items) = resp.get("failed").and_then(Value::as_array) {
                failed_items.extend(items.iter().cloned());
            }
        }

        Ok(json!({
            "success_count": total_success,
            "failed_count": total_failed,
            "failed": failed_items,
            "chunks": chunks,
        }))
    }

    pub async fn reveal_key(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.get_json(&format!("/api/admin/endpoints/keys/{kid}/reveal"))
            .await
    }

    pub async fn export_key(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.get_json(&format!("/api/admin/endpoints/keys/{kid}/export"))
            .await
    }

    pub async fn clear_key_oauth_invalid(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/endpoints/keys/{kid}/clear-oauth-invalid"),
            None,
        )
        .await
    }

    pub async fn clear_key_quota_exhausted(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.post_json(
            &format!("/api/admin/endpoints/keys/{kid}/clear-quota-exhausted"),
            None,
        )
        .await
    }

    pub async fn refresh_provider_quota(
        &self,
        provider_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/endpoints/providers/{pid}/refresh-quota"),
            body,
        )
        .await
    }

    pub async fn list_provider_models(&self, provider_id: &str) -> Result<Vec<Value>, McpError> {
        let pid = encode_path_segment(provider_id);
        let payload = self
            .get_json(&format!("/api/admin/providers/{pid}/models"))
            .await?;
        Ok(extract_list(payload, &["models", "items", "data"]))
    }

    pub async fn get_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let mid = encode_path_segment(model_id);
        self.get_json(&format!("/api/admin/providers/{pid}/models/{mid}"))
            .await
    }

    pub async fn create_provider_model(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(&format!("/api/admin/providers/{pid}/models"), Some(body))
            .await
    }

    pub async fn batch_create_provider_models(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/providers/{pid}/models/batch"),
            Some(body),
        )
        .await
    }

    pub async fn update_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let mid = encode_path_segment(model_id);
        self.patch_json(
            &format!("/api/admin/providers/{pid}/models/{mid}"),
            Some(body),
        )
        .await
    }

    pub async fn delete_provider_model(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let mid = encode_path_segment(model_id);
        self.delete_json(&format!("/api/admin/providers/{pid}/models/{mid}"))
            .await
    }

    pub async fn assign_global_models_to_provider(
        &self,
        provider_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        self.post_json(
            &format!("/api/admin/providers/{pid}/assign-global-models"),
            Some(body),
        )
        .await
    }

    pub async fn query_provider_models(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/provider-query/models", Some(body))
            .await
    }

    pub async fn test_provider_model(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/provider-query/test-model", Some(body))
            .await
    }

    pub async fn test_provider_model_capability(&self, body: Value) -> Result<Value, McpError> {
        self.post_json(
            "/api/admin/provider-query/test-model-capability",
            Some(body),
        )
        .await
    }

    pub async fn test_provider_model_failover(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/provider-query/test-model-failover", Some(body))
            .await
    }
}

pub(crate) fn extract_list(payload: Value, keys: &[&str]) -> Vec<Value> {
    match payload {
        Value::Array(items) => items,
        Value::Object(mut map) => {
            for key in keys {
                if let Some(Value::Array(items)) = map.remove(*key) {
                    return items;
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

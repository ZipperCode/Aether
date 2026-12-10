use super::providers::extract_list;
use super::{encode_path_segment, AdminClient};
use crate::error::McpError;
use serde_json::Value;

impl AdminClient {
    pub async fn get_system_version(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/system/version").await
    }

    pub async fn get_system_stats(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/system/stats").await
    }

    pub async fn get_system_api_formats(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/system/api-formats").await
    }

    pub async fn list_system_configs(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/system/configs").await
    }

    pub async fn get_system_config(&self, key: &str) -> Result<Value, McpError> {
        let k = encode_path_segment(key);
        self.get_json(&format!("/api/admin/system/configs/{k}"))
            .await
    }

    pub async fn set_system_config(&self, key: &str, body: Value) -> Result<Value, McpError> {
        let k = encode_path_segment(key);
        self.put_json(&format!("/api/admin/system/configs/{k}"), Some(body))
            .await
    }

    pub async fn delete_system_config(&self, key: &str) -> Result<Value, McpError> {
        let k = encode_path_segment(key);
        self.delete_json(&format!("/api/admin/system/configs/{k}"))
            .await
    }

    pub async fn get_scheduling_audit(
        &self,
        model: Option<&str>,
        api_format: Option<&str>,
        hours: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Value, McpError> {
        let mut query = Vec::new();
        if let Some(m) = model.map(str::trim).filter(|v| !v.is_empty()) {
            query.push(("model", m.to_string()));
        }
        if let Some(fmt) = api_format.map(str::trim).filter(|v| !v.is_empty()) {
            query.push(("api_format", fmt.to_string()));
        }
        if let Some(h) = hours {
            query.push(("hours", h.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        self.get_json_query("/api/admin/monitoring/scheduling-audit", &query)
            .await
    }

    pub async fn invalidate_routing_cache(&self) -> Result<Value, McpError> {
        self.post_json("/api/admin/monitoring/cache/invalidate-routing", None)
            .await
    }

    pub async fn list_usage_records(&self, query: &[(&str, String)]) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/usage/records", query).await
    }

    pub async fn get_usage_detail(&self, record_id: &str) -> Result<Value, McpError> {
        let rid = encode_path_segment(record_id);
        self.get_json(&format!("/api/admin/usage/{rid}")).await
    }

    pub async fn get_usage_stats(&self, query: &[(&str, String)]) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/usage/stats", query).await
    }

    pub async fn get_active_usage_requests(
        &self,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/usage/active", query).await
    }

    pub async fn get_usage_aggregation_stats(
        &self,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/usage/aggregation/stats", query)
            .await
    }

    pub async fn get_stats_error_distribution(
        &self,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/stats/errors/distribution", query)
            .await
    }

    pub async fn get_stats_provider_performance(
        &self,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/stats/performance/providers", query)
            .await
    }

    pub async fn get_stats_model_leaderboard(
        &self,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/stats/leaderboard/models", query)
            .await
    }

    pub async fn list_admin_audit_logs(&self, query: &[(&str, String)]) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/monitoring/audit-logs", query)
            .await
    }

    pub async fn get_monitoring_trace(
        &self,
        request_id: &str,
        attempted_only: Option<bool>,
    ) -> Result<Value, McpError> {
        let rid = encode_path_segment(request_id);
        let mut query = Vec::new();
        if let Some(flag) = attempted_only {
            query.push(("attempted_only", flag.to_string()));
        }
        self.get_json_query(&format!("/api/admin/monitoring/trace/{rid}"), &query)
            .await
    }

    pub async fn get_monitoring_provider_trace_stats(
        &self,
        provider_id: &str,
        limit: Option<usize>,
    ) -> Result<Value, McpError> {
        let pid = encode_path_segment(provider_id);
        let mut query = Vec::new();
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        self.get_json_query(
            &format!("/api/admin/monitoring/trace/stats/provider/{pid}"),
            &query,
        )
        .await
    }

    pub async fn get_monitoring_system_status(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/monitoring/system-status").await
    }

    pub async fn get_monitoring_resilience_status(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/monitoring/resilience-status")
            .await
    }

    pub async fn list_proxy_nodes(&self) -> Result<Vec<Value>, McpError> {
        let payload = self.get_json("/api/admin/proxy-nodes").await?;
        Ok(extract_list(payload, &["nodes", "items", "data"]))
    }

    pub async fn get_proxy_node(&self, node_id: &str) -> Result<Value, McpError> {
        let nid = encode_path_segment(node_id);
        self.get_json(&format!("/api/admin/proxy-nodes/{nid}"))
            .await
    }

    pub async fn create_manual_proxy_node(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/proxy-nodes/manual", Some(body))
            .await
    }

    pub async fn update_manual_proxy_node(
        &self,
        node_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let nid = encode_path_segment(node_id);
        self.patch_json(&format!("/api/admin/proxy-nodes/{nid}"), Some(body))
            .await
    }

    pub async fn delete_proxy_node(&self, node_id: &str) -> Result<Value, McpError> {
        let nid = encode_path_segment(node_id);
        self.delete_json(&format!("/api/admin/proxy-nodes/{nid}"))
            .await
    }

    pub async fn test_proxy_node(
        &self,
        node_id: &str,
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let nid = encode_path_segment(node_id);
        self.post_json(&format!("/api/admin/proxy-nodes/{nid}/test"), body)
            .await
    }

    pub async fn test_proxy_url(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/proxy-nodes/test-url", Some(body))
            .await
    }

    pub async fn list_client_api_keys(&self, query: &[(&str, String)]) -> Result<Value, McpError> {
        self.get_json_query("/api/admin/api-keys", query).await
    }

    pub async fn get_client_api_key(
        &self,
        key_id: &str,
        include_key: bool,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        let mut query = Vec::new();
        if include_key {
            query.push(("include_key", "true".to_string()));
        }
        self.get_json_query(&format!("/api/admin/api-keys/{kid}"), &query)
            .await
    }

    pub async fn create_client_api_key(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/api-keys", Some(body)).await
    }

    pub async fn update_client_api_key(
        &self,
        key_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.put_json(&format!("/api/admin/api-keys/{kid}"), Some(body))
            .await
    }

    pub async fn toggle_client_api_key(
        &self,
        key_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.patch_json(&format!("/api/admin/api-keys/{kid}"), Some(body))
            .await
    }

    pub async fn delete_client_api_key(&self, key_id: &str) -> Result<Value, McpError> {
        let kid = encode_path_segment(key_id);
        self.delete_json(&format!("/api/admin/api-keys/{kid}"))
            .await
    }
}

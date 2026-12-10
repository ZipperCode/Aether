use super::providers::extract_list;
use super::{encode_path_segment, AdminClient};
use crate::error::McpError;
use serde_json::Value;

impl AdminClient {
    pub async fn list_global_models(
        &self,
        query: &[(&str, String)],
    ) -> Result<Vec<Value>, McpError> {
        let payload = self
            .get_json_query("/api/admin/models/global", query)
            .await?;
        Ok(extract_list(payload, &["models", "items", "data"]))
    }

    pub async fn get_global_model(&self, model_id: &str) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.get_json(&format!("/api/admin/models/global/{mid}"))
            .await
    }

    pub async fn create_global_model(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/models/global", Some(body)).await
    }

    pub async fn update_global_model(
        &self,
        model_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.patch_json(&format!("/api/admin/models/global/{mid}"), Some(body))
            .await
    }

    pub async fn delete_global_model(&self, model_id: &str) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.delete_json(&format!("/api/admin/models/global/{mid}"))
            .await
    }

    pub async fn batch_delete_global_models(&self, body: Value) -> Result<Value, McpError> {
        self.post_json("/api/admin/models/global/batch-delete", Some(body))
            .await
    }

    pub async fn list_global_model_providers(&self, model_id: &str) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.get_json(&format!("/api/admin/models/global/{mid}/providers"))
            .await
    }

    pub async fn assign_global_model_to_providers(
        &self,
        model_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.post_json(
            &format!("/api/admin/models/global/{mid}/assign-to-providers"),
            Some(body),
        )
        .await
    }

    pub async fn get_global_model_routing_preview(
        &self,
        model_id: &str,
    ) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.get_json(&format!("/api/admin/models/global/{mid}/routing"))
            .await
    }

    pub async fn preview_global_model_mapping(
        &self,
        model_id: &str,
        body: Value,
    ) -> Result<Value, McpError> {
        let mid = encode_path_segment(model_id);
        self.post_json(
            &format!("/api/admin/models/global/{mid}/mapping-preview"),
            Some(body),
        )
        .await
    }

    pub async fn get_models_catalog(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/models/catalog").await
    }

    pub async fn get_external_models(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/models/external").await
    }
}

use super::super::cache_store::{
    delete_admin_monitoring_namespaced_keys, list_admin_monitoring_namespaced_keys,
};
use crate::handlers::admin::request::AdminAppState;
use crate::GatewayError;
use axum::{
    body::Body,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

pub(in super::super) async fn build_admin_monitoring_cache_invalidate_routing_response(
    state: &AdminAppState<'_>,
) -> Result<Response<Body>, GatewayError> {
    let app = state.as_ref();
    app.invalidate_provider_routing_caches();
    app.invalidate_model_routing_caches();
    app.invalidate_provider_quota_candidate_caches();
    app.provider_quota_snapshot_cache.clear();
    let scheduler_affinity_epoch = app.invalidate_scheduler_affinity_cache();

    let mut model_mapping_keys = list_admin_monitoring_namespaced_keys(state, "model:*").await?;
    model_mapping_keys
        .extend(list_admin_monitoring_namespaced_keys(state, "global_model:*").await?);
    model_mapping_keys.sort();
    model_mapping_keys.dedup();
    let model_mapping_keys_deleted =
        delete_admin_monitoring_namespaced_keys(state, &model_mapping_keys).await?;

    let external_models_cache = state.clear_admin_external_models_cache().await?;

    Ok(Json(json!({
        "status": "ok",
        "invalidated": {
            "provider_routing_caches": true,
            "model_routing_caches": true,
            "provider_quota_candidate_caches": true,
            "provider_quota_snapshot_cache": true,
            "scheduler_affinity_epoch": scheduler_affinity_epoch,
            "model_mapping_keys_deleted": model_mapping_keys_deleted,
            "external_models_cache": external_models_cache,
        }
    }))
    .into_response())
}

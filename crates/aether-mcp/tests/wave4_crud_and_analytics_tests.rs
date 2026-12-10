use aether_mcp::admin_client::AdminClient;
use aether_mcp::tools::{register_all_tools, ToolContext, ToolRegistry};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path as StdPath, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> std::io::Result<Self> {
        let p = std::env::temp_dir().join(format!("aether-mcp-wave4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p)?;
        Ok(Self(p))
    }
    fn path(&self) -> &StdPath {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct CrudMockState {
    providers: Arc<Mutex<BTreeMap<String, Value>>>,
    endpoints: Arc<Mutex<BTreeMap<String, Value>>>,
    keys: Arc<Mutex<BTreeMap<String, Value>>>,
    key_secrets: Arc<Mutex<BTreeMap<String, String>>>,
    provider_models: Arc<Mutex<BTreeMap<String, Value>>>,
    global_models: Arc<Mutex<BTreeMap<String, Value>>>,
    routing_groups: Arc<Mutex<Vec<Value>>>,
    invalidations: Arc<Mutex<usize>>,
}

async fn spawn_mock_admin(state: CrudMockState) -> String {
    let app = Router::new()
        .route(
            "/api/admin/providers",
            post(|State(st): State<CrudMockState>, Json(mut body): Json<Value>| async move {
                let id = "p-new".to_string();
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("id".into(), json!(id));
                }
                st.providers.lock().unwrap().insert(id, body.clone());
                Json(body)
            }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|State(st): State<CrudMockState>, Path(pid): Path<String>| async move {
                let map = st.providers.lock().unwrap();
                match map.get(&pid) {
                    Some(p) => (StatusCode::OK, Json(p.clone())),
                    None => (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))),
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(
                |State(st): State<CrudMockState>, Path(pid): Path<String>, Json(body): Json<Value>| async move {
                    let mut map = st.providers.lock().unwrap();
                    let entry = map.entry(pid.clone()).or_insert_with(|| json!({ "id": pid }));
                    if let (Some(dst), Some(src)) = (entry.as_object_mut(), body.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Json(entry.clone())
                },
            )
            .delete(|State(st): State<CrudMockState>, Path(pid): Path<String>| async move {
                st.providers.lock().unwrap().remove(&pid);
                Json(json!({ "deleted": true, "provider_id": pid }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(|State(st): State<CrudMockState>, Path(pid): Path<String>| async move {
                let items: Vec<Value> = st
                    .endpoints
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|e| e.get("provider_id").and_then(Value::as_str) == Some(pid.as_str()))
                    .cloned()
                    .collect();
                Json(json!({ "endpoints": items }))
            })
            .post(
                |State(st): State<CrudMockState>, Path(pid): Path<String>, Json(mut body): Json<Value>| async move {
                    let eid = "ep-new".to_string();
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("id".into(), json!(eid));
                        obj.insert("provider_id".into(), json!(pid));
                    }
                    st.endpoints.lock().unwrap().insert(eid, body.clone());
                    Json(body)
                },
            ),
        )
        .route(
            "/api/admin/endpoints/{eid}",
            get(|State(st): State<CrudMockState>, Path(eid): Path<String>| async move {
                Json(
                    st.endpoints
                        .lock()
                        .unwrap()
                        .get(&eid)
                        .cloned()
                        .unwrap_or_else(|| json!({ "id": eid })),
                )
            })
            .put(
                |State(st): State<CrudMockState>, Path(eid): Path<String>, Json(body): Json<Value>| async move {
                    st.endpoints.lock().unwrap().insert(eid, body.clone());
                    Json(body)
                },
            )
            .delete(|State(st): State<CrudMockState>, Path(eid): Path<String>| async move {
                st.endpoints.lock().unwrap().remove(&eid);
                Json(json!({ "deleted": true, "endpoint_id": eid }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(st): State<CrudMockState>, Path(pid): Path<String>| async move {
                let items: Vec<Value> = st
                    .keys
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|k| k.get("provider_id").and_then(Value::as_str) == Some(pid.as_str()))
                    .cloned()
                    .collect();
                Json(json!({ "keys": items, "total": items.len() }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(
                |State(st): State<CrudMockState>, Path(kid): Path<String>, Json(body): Json<Value>| async move {
                    let mut map = st.keys.lock().unwrap();
                    let entry = map.entry(kid.clone()).or_insert_with(|| json!({ "id": kid }));
                    if let (Some(dst), Some(src)) = (entry.as_object_mut(), body.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Json(entry.clone())
                },
            )
            .delete(|State(st): State<CrudMockState>, Path(kid): Path<String>| async move {
                st.keys.lock().unwrap().remove(&kid);
                Json(json!({ "deleted": true, "key_id": kid }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/export",
            get(|State(st): State<CrudMockState>, Path(kid): Path<String>| async move {
                let secret = st
                    .key_secrets
                    .lock()
                    .unwrap()
                    .get(&kid)
                    .cloned()
                    .unwrap_or_else(|| "sk-default-secret-9999".into());
                Json(json!({ "id": kid, "api_key": secret }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/batch-delete",
            post(|State(st): State<CrudMockState>, Json(body): Json<Value>| async move {
                let ids = body
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut map = st.keys.lock().unwrap();
                let mut deleted = 0usize;
                for id in ids {
                    if let Some(s) = id.as_str() {
                        if map.remove(s).is_some() {
                            deleted += 1;
                        }
                    }
                }
                Json(json!({ "success_count": deleted, "failed_count": 0, "failed": [] }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|State(st): State<CrudMockState>, Path(pid): Path<String>| async move {
                let items: Vec<Value> = st
                    .provider_models
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|m| m.get("provider_id").and_then(Value::as_str) == Some(pid.as_str()))
                    .cloned()
                    .collect();
                Json(json!({ "models": items }))
            })
            .post(
                |State(st): State<CrudMockState>, Path(pid): Path<String>, Json(mut body): Json<Value>| async move {
                    let mid = "pm-new".to_string();
                    if let Some(obj) = body.as_object_mut() {
                        obj.insert("id".into(), json!(mid));
                        obj.insert("provider_id".into(), json!(pid));
                    }
                    st.provider_models.lock().unwrap().insert(mid, body.clone());
                    Json(body)
                },
            ),
        )
        .route(
            "/api/admin/providers/{pid}/models/{mid}",
            patch(
                |State(st): State<CrudMockState>,
                 Path((_pid, mid)): Path<(String, String)>,
                 Json(body): Json<Value>| async move {
                    let mut map = st.provider_models.lock().unwrap();
                    let entry = map.entry(mid.clone()).or_insert_with(|| json!({ "id": mid }));
                    if let (Some(dst), Some(src)) = (entry.as_object_mut(), body.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Json(entry.clone())
                },
            )
            .delete(
                |State(st): State<CrudMockState>, Path((_pid, mid)): Path<(String, String)>| async move {
                    st.provider_models.lock().unwrap().remove(&mid);
                    Json(json!({ "deleted": true, "model_id": mid }))
                },
            ),
        )
        .route(
            "/api/admin/models/global",
            get(|State(st): State<CrudMockState>| async move {
                let items: Vec<Value> = st.global_models.lock().unwrap().values().cloned().collect();
                Json(json!({ "models": items }))
            })
            .post(|State(st): State<CrudMockState>, Json(mut body): Json<Value>| async move {
                let gid = "gm-new".to_string();
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("id".into(), json!(gid));
                }
                st.global_models.lock().unwrap().insert(gid, body.clone());
                Json(body)
            }),
        )
        .route(
            "/api/admin/models/global/{gid}",
            get(|State(st): State<CrudMockState>, Path(gid): Path<String>| async move {
                let map = st.global_models.lock().unwrap();
                match map.get(&gid) {
                    Some(v) => (StatusCode::OK, Json(v.clone())),
                    None => (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))),
                }
            })
            .patch(
                |State(st): State<CrudMockState>, Path(gid): Path<String>, Json(body): Json<Value>| async move {
                    let mut map = st.global_models.lock().unwrap();
                    let entry = map.entry(gid.clone()).or_insert_with(|| json!({ "id": gid }));
                    if let (Some(dst), Some(src)) = (entry.as_object_mut(), body.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Json(entry.clone())
                },
            )
            .delete(|State(st): State<CrudMockState>, Path(gid): Path<String>| async move {
                st.global_models.lock().unwrap().remove(&gid);
                Json(json!({ "deleted": true, "global_model_id": gid }))
            }),
        )
        .route(
            "/api/admin/models/global/{gid}/providers",
            get(|State(st): State<CrudMockState>, Path(gid): Path<String>| async move {
                let items: Vec<Value> = st
                    .provider_models
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|m| m.get("global_model_id").and_then(Value::as_str) == Some(gid.as_str()))
                    .cloned()
                    .collect();
                Json(json!({ "providers": items }))
            }),
        )
        .route(
            "/api/admin/models/global/{gid}/routing",
            get(|Path(gid): Path<String>| async move {
                Json(json!({ "global_model_id": gid, "candidates": [] }))
            }),
        )
        .route(
            "/api/admin/routing/groups",
            get(|State(st): State<CrudMockState>| async move {
                Json(json!({ "items": st.routing_groups.lock().unwrap().clone() }))
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<CrudMockState>| async move {
                *st.invalidations.lock().unwrap() += 1;
                Json(json!({ "ok": true }))
            }),
        )
        // Pool status endpoints
        .route(
            "/api/admin/pool/overview",
            get(|| async { Json(json!({ "total_pools": 2, "active_keys": 12 })) }),
        )
        .route(
            "/api/admin/providers/{pid}/pool-status",
            get(|Path(pid): Path<String>| async move {
                Json(json!({ "provider_id": pid, "active_keys": 5, "cooldown_keys": 1 }))
            }),
        )
        .route(
            "/api/admin/pool/{pid}/scores",
            get(|Path(pid): Path<String>| async move {
                Json(json!({ "provider_id": pid, "scores": [{ "key_id": "k1", "score": 98.5 }] }))
            }),
        )
        .route(
            "/api/admin/pool/scheduling-presets",
            get(|| async {
                Json(json!({ "presets": [{ "name": "balanced", "mutex_group": "strategy" }] }))
            }),
        )
        // Usage & analytics endpoints
        .route(
            "/api/admin/usage/records",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let mut records = vec![
                    json!({
                        "id": "u-1",
                        "request_id": "req-503",
                        "created_at": "2026-12-10T06:00:00Z",
                        "status": "failed",
                        "status_code": 503,
                        "model": "gpt-6.2-sol",
                        "provider": "provider-a",
                        "has_fallback": true,
                        "has_skipped_candidate": true,
                        "skipped_candidate_reasons": ["pool_key_quota_exhausted"],
                        "response_time_ms": 4200,
                        "end_to_end_time_ms": 4500,
                        "total_tokens": 0,
                        "actual_cost": 0.0,
                        "error_message": "no_local_stream_plans: all candidates exhausted"
                    }),
                    json!({
                        "id": "u-2",
                        "request_id": "req-ok",
                        "created_at": "2026-12-10T06:01:00Z",
                        "status": "completed",
                        "status_code": 200,
                        "model": "gpt-6.2-sol",
                        "provider": "provider-b",
                        "first_byte_time_ms": 380,
                        "response_time_ms": 1200,
                        "end_to_end_time_ms": 1300,
                        "total_tokens": 2500,
                        "actual_cost": 0.015
                    }),
                ];
                if let Some(req_id) = params.get("request_id") {
                    records.retain(|r| {
                        r.get("request_id").and_then(Value::as_str) == Some(req_id.as_str())
                    });
                }
                Json(json!({ "records": records, "total": records.len() }))
            }),
        )
        .route(
            "/api/admin/usage/{id}",
            get(|Path(id): Path<String>| async move {
                Json(json!({
                    "id": id,
                    "request_id": "req-503",
                    "model": "gpt-6.2-sol",
                    "status": "failed",
                    "status_code": 503,
                    "error_message": "no_local_stream_plans"
                }))
            }),
        )
        .route(
            "/api/admin/usage/stats",
            get(|| async {
                Json(json!({ "total_requests": 100, "error_count": 5, "error_rate": 0.05 }))
            }),
        )
        .route(
            "/api/admin/usage/active",
            get(|| async {
                Json(json!({
                    "requests": [{
                        "id": "u-live",
                        "status": "streaming",
                        "model": "claude-opus-4-6"
                    }]
                }))
            }),
        )
        .route(
            "/api/admin/stats/errors/distribution",
            get(|| async { Json(json!({ "items": [{ "status_code": 503, "count": 5 }] })) }),
        )
        .route(
            "/api/admin/stats/performance/providers",
            get(|| async {
                Json(json!({ "providers": [{ "provider": "provider-b", "success_rate": 0.99 }] }))
            }),
        )
        .route(
            "/api/admin/stats/leaderboard/models",
            get(|| async { Json(json!({ "models": [{ "model": "gpt-6.2-sol", "requests": 80 }] })) }),
        )
        .route(
            "/api/admin/monitoring/trace/{req_id}",
            get(|Path(req_id): Path<String>| async move {
                Json(json!({
                    "request_id": req_id,
                    "total_candidates": 2,
                    "candidates": [
                        { "provider_name": "provider-a", "status": "skipped", "skip_reason": "pool_key_quota_exhausted" },
                        { "provider_name": "provider-b", "status": "failed", "status_code": 503 }
                    ]
                }))
            }),
        )
        .route(
            "/api/admin/monitoring/trace/stats/provider/{pid}",
            get(|Path(pid): Path<String>| async move {
                Json(json!({ "provider_id": pid, "attempts": 42, "failures": 3 }))
            }),
        )
        .route(
            "/api/admin/monitoring/audit-logs",
            get(|| async {
                Json(json!({
                    "items": [{ "id": "al-1", "action": "update_provider", "actor": "admin" }]
                }))
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn build_ctx(base_url: &str, backup_dir: std::path::PathBuf) -> (ToolRegistry, ToolContext) {
    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    let admin = AdminClient::new(base_url, "ae-test-token", None);
    let ctx = ToolContext {
        admin,
        backup_dir: Some(backup_dir),
        default_upstream_proxy: None,
        registered_tools_count: registry.len(),
    };
    (registry, ctx)
}

#[tokio::test]
async fn manage_providers_updates_metadata_and_blocks_delete_when_referenced() {
    let st = CrudMockState::default();
    st.providers.lock().unwrap().insert(
        "p1".into(),
        json!({
            "id": "p1",
            "name": "OldName",
            "is_active": true,
            "pool_advanced": { "enabled": true, "cooldown_seconds": 60 }
        }),
    );
    st.keys.lock().unwrap().insert(
        "k1".into(),
        json!({ "id": "k1", "provider_id": "p1", "name": "active-key", "is_active": true }),
    );
    st.routing_groups.lock().unwrap().push(json!({
        "id": "rg-1",
        "name": "prod-routing",
        "config_json": { "provider_ids": ["p1"] }
    }));

    let tmp = TempDir::new().unwrap();
    let base = spawn_mock_admin(st.clone()).await;
    let (registry, ctx) = build_ctx(&base, tmp.path().to_path_buf());
    let tool = registry.get("manage_providers").unwrap();

    // Update name + deep merge pool_advanced without losing cooldown_seconds
    let upd = tool
        .call(
            &ctx,
            json!({
                "action": "update",
                "provider_id": "p1",
                "name": "RenamedProvider",
                "is_active": false,
                "pool_advanced": { "max_retries": 3 },
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!upd.is_error);
    let stored = st.providers.lock().unwrap().get("p1").cloned().unwrap();
    assert_eq!(stored["name"], json!("RenamedProvider"));
    assert_eq!(stored["is_active"], json!(false));
    assert_eq!(stored["pool_advanced"]["cooldown_seconds"], json!(60));
    assert_eq!(stored["pool_advanced"]["max_retries"], json!(3));

    // Delete without force must be blocked because active key + routing ref exist
    let blocked = tool
        .call(
            &ctx,
            json!({ "action": "delete", "provider_id": "p1", "dry_run": false }),
        )
        .await
        .unwrap();
    assert!(blocked.is_error);
    assert!(st.providers.lock().unwrap().contains_key("p1"));

    // Force delete succeeds and invalidates cache
    let forced = tool
        .call(
            &ctx,
            json!({ "action": "delete", "provider_id": "p1", "force": true, "dry_run": false }),
        )
        .await
        .unwrap();
    assert!(!forced.is_error);
    assert!(!st.providers.lock().unwrap().contains_key("p1"));
    assert!(*st.invalidations.lock().unwrap() >= 2);
}

#[tokio::test]
async fn manage_provider_keys_rmw_update_and_archive_before_delete() {
    let st = CrudMockState::default();
    st.keys.lock().unwrap().insert(
        "k-del".into(),
        json!({
            "id": "k-del",
            "provider_id": "p1",
            "name": "key-alpha",
            "is_active": true,
            "internal_priority": 50,
            "rpm_limit": 120
        }),
    );
    st.key_secrets
        .lock()
        .unwrap()
        .insert("k-del".into(), "sk-super-secret-delete-test-987654".into());

    let tmp = TempDir::new().unwrap();
    let base = spawn_mock_admin(st.clone()).await;
    let (registry, ctx) = build_ctx(&base, tmp.path().to_path_buf());
    let tool = registry.get("manage_provider_keys").unwrap();

    // RMW update preserves rpm_limit while changing internal_priority
    let upd = tool
        .call(
            &ctx,
            json!({
                "action": "update",
                "provider_id": "p1",
                "key_id": "k-del",
                "internal_priority": 10,
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!upd.is_error);
    let stored = st.keys.lock().unwrap().get("k-del").cloned().unwrap();
    assert_eq!(stored["internal_priority"], json!(10));
    assert_eq!(stored["rpm_limit"], json!(120));

    // Delete writes 0600 backup archive and never leaks plaintext in output
    let del = tool
        .call(
            &ctx,
            json!({
                "action": "delete",
                "provider_id": "p1",
                "key_ids": ["k-del"],
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!del.is_error);
    assert!(!st.keys.lock().unwrap().contains_key("k-del"));
    assert!(
        !del.data
            .to_string()
            .contains("sk-super-secret-delete-test-987654"),
        "plaintext secret must never appear in tool output"
    );

    let archive_path = del
        .data
        .pointer("/archive/path")
        .and_then(Value::as_str)
        .expect("archive path");
    let archive_text = std::fs::read_to_string(archive_path).unwrap();
    assert!(archive_text.contains("sk-super-secret-delete-test-987654"));
}

#[tokio::test]
async fn manage_global_models_enforces_regex_and_anti_downgrade_and_ref_guard() {
    let st = CrudMockState::default();
    st.global_models.lock().unwrap().insert(
        "gm-1".into(),
        json!({
            "id": "gm-1",
            "name": "gpt-6.2-sol",
            "config": {
                "pricing": { "input": 1.0 },
                "model_mappings": ["^(?:.*/)?(?i)gpt-6\\.2-sol$"]
            }
        }),
    );
    st.provider_models.lock().unwrap().insert(
        "pm-1".into(),
        json!({
            "id": "pm-1",
            "provider_id": "p1",
            "provider_model_name": "gpt-6.2-sol",
            "global_model_id": "gm-1"
        }),
    );

    let tmp = TempDir::new().unwrap();
    let base = spawn_mock_admin(st.clone()).await;
    let (registry, ctx) = build_ctx(&base, tmp.path().to_path_buf());
    let tool = registry.get("manage_global_models").unwrap();

    // Reject lookahead regex (unsupported by Rust regex crate)
    let bad_regex = tool
        .call(
            &ctx,
            json!({
                "action": "update",
                "global_model_id": "gm-1",
                "add_mappings": ["^(?!foo)gpt-6\\.2-sol$"],
                "dry_run": false
            }),
        )
        .await;
    assert!(bad_regex.is_err());

    // Reject tier downgrade mapping (sol -> luna)
    let downgrade = tool
        .call(
            &ctx,
            json!({
                "action": "update",
                "global_model_id": "gm-1",
                "add_mappings": ["^gpt-6\\.2-luna$"],
                "dry_run": false
            }),
        )
        .await;
    assert!(downgrade.is_err());

    // Valid mapping update preserves pricing config
    let ok_upd = tool
        .call(
            &ctx,
            json!({
                "action": "update",
                "global_model_id": "gm-1",
                "add_mappings": ["^(?:openai/)?gpt-6\\.2-sol-2026$"],
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!ok_upd.is_error);
    let stored = st
        .global_models
        .lock()
        .unwrap()
        .get("gm-1")
        .cloned()
        .unwrap();
    assert_eq!(stored.pointer("/config/pricing/input"), Some(&json!(1.0)));
    assert_eq!(
        stored
            .pointer("/config/model_mappings")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );

    // Delete blocked when provider model still attached
    let blocked = tool
        .call(
            &ctx,
            json!({
                "action": "delete",
                "global_model_id": "gm-1",
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(blocked.is_error);
    assert!(st.global_models.lock().unwrap().contains_key("gm-1"));
}

#[tokio::test]
async fn manage_provider_models_and_pool_status_and_analyze_usage_logs_work() {
    let st = CrudMockState::default();
    let tmp = TempDir::new().unwrap();
    let base = spawn_mock_admin(st.clone()).await;
    let (registry, ctx) = build_ctx(&base, tmp.path().to_path_buf());

    // 1. manage_provider_models create + bind_endpoints + delete
    let pm_tool = registry.get("manage_provider_models").unwrap();
    let created = pm_tool
        .call(
            &ctx,
            json!({
                "action": "create",
                "provider_id": "p1",
                "provider_model_name": "gpt-6.2-sol",
                "global_model_id": "gm-1",
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!created.is_error);

    let bound = pm_tool
        .call(
            &ctx,
            json!({
                "action": "bind_endpoints",
                "provider_id": "p1",
                "model_id": "pm-new",
                "endpoint_ids": ["ep-1", "ep-2"],
                "dry_run": false
            }),
        )
        .await
        .unwrap();
    assert!(!bound.is_error);
    assert_eq!(
        st.provider_models.lock().unwrap()["pm-new"]["endpoint_ids"],
        json!(["ep-1", "ep-2"])
    );

    // 2. tune_provider_scheduling pool_status
    let sched_tool = registry.get("tune_provider_scheduling").unwrap();
    let pool = sched_tool
        .call(
            &ctx,
            json!({ "action": "pool_status", "provider_id": "p1" }),
        )
        .await
        .unwrap();
    assert!(!pool.is_error);
    assert_eq!(
        pool.data.pointer("/pool_status/active_keys"),
        Some(&json!(5))
    );
    assert_eq!(
        pool.data.pointer("/pool_scores/scores/0/score"),
        Some(&json!(98.5))
    );

    // 3. analyze_usage_logs summary + detail (with trace) + active + audit_logs
    let log_tool = registry.get("analyze_usage_logs").unwrap();
    let summary = log_tool
        .call(&ctx, json!({ "action": "summary", "limit": 50 }))
        .await
        .unwrap();
    assert!(!summary.is_error);
    assert_eq!(
        summary.data.pointer("/sampled_analysis/failed_count"),
        Some(&json!(1))
    );
    assert_eq!(
        summary
            .data
            .pointer("/sampled_analysis/top_failures/0/error_bucket"),
        Some(&json!("no_available_candidate_503"))
    );
    assert_eq!(
        summary
            .data
            .pointer("/sampled_analysis/top_skip_reasons/0/reason"),
        Some(&json!("pool_key_quota_exhausted"))
    );

    let detail = log_tool
        .call(&ctx, json!({ "action": "detail", "record_id": "u-1" }))
        .await
        .unwrap();
    assert!(!detail.is_error);
    assert_eq!(
        detail.data.pointer("/decision_trace/total_candidates"),
        Some(&json!(2))
    );

    let active = log_tool
        .call(&ctx, json!({ "action": "active" }))
        .await
        .unwrap();
    assert_eq!(active.data["count"], json!(1));

    let audit = log_tool
        .call(&ctx, json!({ "action": "audit_logs" }))
        .await
        .unwrap();
    assert_eq!(audit.data["count"], json!(1));
}

use aether_mcp::redact::sha256_prefix12;
use aether_mcp::{build_mcp_router, McpServerConfig};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const TEST_TOKEN: &str = "wave3-test-mgmt-token";

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

async fn mcp_post(
    client: &reqwest::Client,
    mcp_base: &str,
    session_id: Option<&str>,
    body: Value,
) -> (StatusCode, reqwest::header::HeaderMap, Value) {
    let mut req = client
        .post(format!("{mcp_base}/mcp"))
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .json(&body);
    if let Some(sid) = session_id {
        req = req.header("mcp-session-id", sid);
    }
    let resp = req.send().await.expect("mcp request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let payload: Value = resp.json().await.expect("json body");
    (status, headers, payload)
}

async fn init_mcp_session(client: &reqwest::Client, mcp_base: &str) -> String {
    let (status, headers, body) = mcp_post(
        client,
        mcp_base,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "clientInfo": { "name": "wave3-test", "version": "1.0.0" },
                "capabilities": {}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "init body={body}");
    headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("mcp-session-id header")
        .to_string()
}

async fn call_mcp_tool(
    client: &reqwest::Client,
    mcp_base: &str,
    session_id: &str,
    name: &str,
    arguments: Value,
) -> Value {
    let (status, _, body) = mcp_post(
        client,
        mcp_base,
        Some(session_id),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tool={name} body={body}");
    assert!(
        body.get("error").is_none(),
        "unexpected jsonrpc error for {name}: {body}"
    );
    let result = body.get("result").expect("result field");
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(false),
        "tool {name} returned isError=true: {result}"
    );
    result
        .get("structuredContent")
        .cloned()
        .expect("structuredContent")
}

// ===========================================================================
// Test 1: Full Streamable HTTP initialize -> tools/list (all 22 tools) + server_info
// ===========================================================================

#[tokio::test]
async fn e2e_streamable_http_registers_all_22_tools_with_valid_schemas() {
    let mock_admin = Router::new().route(
        "/api/admin/system/version",
        get(|| async {
            Json(json!({
                "version": "2.0.0-wave3",
                "git_commit": "deadbeef",
                "runtime": "rust-gateway"
            }))
        }),
    );
    let (admin_url, _admin_h) = spawn_router(mock_admin).await;
    let mcp_router = build_mcp_router(McpServerConfig::new(admin_url));
    let (mcp_url, _mcp_h) = spawn_router(mcp_router).await;

    let client = reqwest::Client::new();
    let session_id = init_mcp_session(&client, &mcp_url).await;

    let (status, _, list_body) = mcp_post(
        &client,
        &mcp_url,
        Some(&session_id),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/list",
            "params": {}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tools/list={list_body}");
    let tools = list_body
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools array");

    let expected: BTreeSet<&str> = [
        "server_info",
        "inspect_provider",
        "diagnose_scheduling",
        "verify_serving",
        "probe_upstream_matrix",
        "onboard_provider",
        "upsert_provider_keys",
        "repair_provider_endpoints",
        "reconcile_model_mappings",
        "sync_provider_model_lifecycle",
        "merge_global_models",
        "manage_routing_profile",
        "tune_provider_scheduling",
        "batch_manage_pool_keys",
        "triage_quota_and_health",
        "audit_disabled_entities",
        "dedupe_and_merge_providers",
        "probe_oauth_pool",
        "import_and_rehome_oauth",
        "manage_codex_reset_credits",
        "manage_proxy_nodes",
        "manage_client_keys_and_system",
        "manage_providers",
        "manage_provider_keys",
        "manage_provider_models",
        "manage_global_models",
        "analyze_usage_logs",
    ]
    .into_iter()
    .collect();
    assert_eq!(expected.len(), 27);

    let mut seen = BTreeSet::new();
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).expect("tool name");
        assert!(seen.insert(name.to_string()), "duplicate tool name: {name}");

        let desc = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        assert!(!desc.is_empty(), "tool '{name}' has empty description");

        let schema = tool.get("inputSchema").expect("inputSchema");
        assert_eq!(
            schema.get("type").and_then(Value::as_str),
            Some("object"),
            "tool '{name}' inputSchema.type must be 'object'"
        );
        assert!(
            schema.get("properties").is_some_and(Value::is_object),
            "tool '{name}' inputSchema must contain properties object"
        );
    }

    let seen_refs: BTreeSet<&str> = seen.iter().map(String::as_str).collect();
    assert_eq!(seen_refs, expected, "registered tool set mismatch");
    assert_eq!(tools.len(), 27);

    let info = call_mcp_tool(&client, &mcp_url, &session_id, "server_info", json!({})).await;
    assert_eq!(
        info.pointer("/mcp_server/registered_tools_count")
            .and_then(Value::as_u64),
        Some(27),
        "server_info={info}"
    );
}

// ===========================================================================
// Test 2: probe_oauth_pool (dual-model classification, 401 refresh, ToS disable-not-delete,
//         verify separate count, model_not_entitled prune without disabling, capability matrix)
// ===========================================================================

#[derive(Clone)]
struct ProbeMockState {
    keys: Arc<Mutex<BTreeMap<String, Value>>>,
    exports: Arc<Mutex<BTreeMap<String, Value>>>,
    refresh_calls: Arc<Mutex<Vec<String>>>,
    updated_keys: Arc<Mutex<Vec<(String, Value)>>>,
    deleted_keys: Arc<Mutex<Vec<String>>>,
    cache_invalidations: Arc<AtomicUsize>,
}

fn build_probe_mock_admin(state: ProbeMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/system/version",
            get(|| async { Json(json!({ "version": "2.0.0-test" })) }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|Path(pid): Path<String>| async move {
                Json(json!({
                    "id": pid,
                    "name": "Antigravity Pool",
                    "provider_type": "antigravity"
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(st): State<ProbeMockState>| async move {
                let items: Vec<Value> = st.keys.lock().expect("lock").values().cloned().collect();
                Json(json!({ "keys": items }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/export",
            get(
                |State(st): State<ProbeMockState>, Path(kid): Path<String>| async move {
                    match st.exports.lock().expect("lock").get(&kid).cloned() {
                        Some(v) => (StatusCode::OK, Json(v)),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "detail": "not found" })),
                        ),
                    }
                },
            ),
        )
        .route(
            "/api/admin/provider-oauth/keys/{kid}/refresh",
            post(
                |State(st): State<ProbeMockState>, Path(kid): Path<String>| async move {
                    st.refresh_calls.lock().expect("lock").push(kid.clone());
                    if let Some(exp) = st.exports.lock().expect("lock").get_mut(&kid) {
                        exp["access_token"] = json!("at-refreshed-valid");
                    }
                    Json(json!({ "status": "ok", "access_token": "at-refreshed-valid" }))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(
                |State(st): State<ProbeMockState>,
                 Path(kid): Path<String>,
                 Json(body): Json<Value>| async move {
                    st.updated_keys
                        .lock()
                        .expect("lock")
                        .push((kid.clone(), body.clone()));
                    if let Some(existing) = st.keys.lock().expect("lock").get_mut(&kid) {
                        if let Some(active) = body.get("is_active") {
                            existing["is_active"] = active.clone();
                        }
                        if let Some(note) = body.get("note") {
                            existing["note"] = note.clone();
                        }
                        if let Some(allowed) = body.get("allowed_models") {
                            existing["allowed_models"] = allowed.clone();
                        }
                    }
                    Json(json!({ "id": kid, "updated": true }))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/batch-delete",
            post(
                |State(st): State<ProbeMockState>, Json(body): Json<Value>| async move {
                    let ids: Vec<String> = body
                        .get("ids")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut keys = st.keys.lock().expect("lock");
                    for id in &ids {
                        keys.remove(id);
                    }
                    st.deleted_keys.lock().expect("lock").extend(ids.clone());
                    Json(json!({ "success_count": ids.len(), "failed_count": 0, "failed": [] }))
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<ProbeMockState>| async move {
                st.cache_invalidations.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(state)
}

fn build_mock_antigravity_upstream() -> Router {
    Router::new()
        .route(
            "/v1internal:fetchAvailableModels",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                match auth {
                    "Bearer at-expired" => (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "message": "token expired" } })),
                    ),
                    "Bearer at-healthy" | "Bearer at-refreshed-valid" | "Bearer at-unentitled" => (
                        StatusCode::OK,
                        Json(json!({
                            "models": {
                                "gemini-2.5-flash": { "displayName": "Flash" },
                                "gemini-3.8-flash-thinking": { "displayName": "Thinking" },
                                "gemini-3.8-flash-low": { "displayName": "Low" },
                                "gemini-3.8-flash-medium": { "displayName": "Medium" },
                                "gemini-3.8-flash-high": { "displayName": "High" },
                                "gemini-3.8-flash-disabled": { "displayName": "Disabled" },
                                "claude-opus-5-5-medium": { "displayName": "Opus Medium" }
                            }
                        })),
                    ),
                    _ => (
                        StatusCode::OK,
                        Json(json!({
                            "models": {
                                "gemini-2.5-flash": {},
                                "gemini-3.8-flash-medium": {}
                            }
                        })),
                    ),
                }
            }),
        )
        .route(
            "/v1internal:generateContent",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match auth {
                    "Bearer at-healthy" | "Bearer at-refreshed-valid" => (
                        StatusCode::OK,
                        Json(json!({
                            "response": {
                                "candidates": [{ "content": { "parts": [{ "text": "ok" }] } }]
                            }
                        })),
                    ),
                    "Bearer at-tos" => (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": { "message": "Account suspended due to violation of Terms of Service" }
                        })),
                    ),
                    "Bearer at-verify" => (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": { "message": "Please verify your account to continue" }
                        })),
                    ),
                    "Bearer at-unentitled" => {
                        if model == "gemini-2.5-flash" {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "response": {
                                        "candidates": [{ "content": { "parts": [{ "text": "alive" }] } }]
                                    }
                                })),
                            )
                        } else {
                            (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "error": { "message": "model not found for tier" } })),
                            )
                        }
                    }
                    "Bearer at-expired" => (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "message": "unauthorized" } })),
                    ),
                    _ => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": { "message": "unexpected token" } })),
                    ),
                }
            }),
        )
}

#[tokio::test]
async fn probe_oauth_pool_classifies_all_states_refreshes_401_and_applies_safe_mutations() {
    let mut keys = BTreeMap::new();
    let mut exports = BTreeMap::new();

    for (kid, name, at, rt) in [
        (
            "k-healthy",
            "healthy@example.com",
            "at-healthy",
            "rt-secret-healthy-1111",
        ),
        ("k-tos", "tos@example.com", "at-tos", "rt-secret-tos-2222"),
        (
            "k-verify",
            "verify@example.com",
            "at-verify",
            "rt-secret-verify-3333",
        ),
        (
            "k-unentitled",
            "unentitled@example.com",
            "at-unentitled",
            "rt-secret-unent-4444",
        ),
        (
            "k-401",
            "expired@example.com",
            "at-expired",
            "rt-secret-401-5555",
        ),
    ] {
        keys.insert(
            kid.to_string(),
            json!({
                "id": kid,
                "name": name,
                "is_active": true,
                "allowed_models": ["gemini-2.5-flash", "gemini-3.8-flash-medium"]
            }),
        );
        exports.insert(
            kid.to_string(),
            json!({
                "access_token": at,
                "refresh_token": rt,
                "project_id": "proj-1",
                "email": name
            }),
        );
    }

    let state = ProbeMockState {
        keys: Arc::new(Mutex::new(keys)),
        exports: Arc::new(Mutex::new(exports)),
        refresh_calls: Arc::new(Mutex::new(Vec::new())),
        updated_keys: Arc::new(Mutex::new(Vec::new())),
        deleted_keys: Arc::new(Mutex::new(Vec::new())),
        cache_invalidations: Arc::new(AtomicUsize::new(0)),
    };

    let (admin_url, _ah) = spawn_router(build_probe_mock_admin(state.clone())).await;
    let (ag_url, _ugh) = spawn_router(build_mock_antigravity_upstream()).await;
    let (mcp_url, _mh) = spawn_router(build_mcp_router(McpServerConfig::new(admin_url))).await;

    let client = reqwest::Client::new();
    let sid = init_mcp_session(&client, &mcp_url).await;

    let result = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "probe_oauth_pool",
        json!({
            "provider_id": "prov-ag",
            "target_model_prefix": "gemini-3.8-flash",
            "liveness_model": "gemini-2.5-flash",
            "antigravity_base_url": ag_url,
            "dry_run": false,
            "disable_tos_banned": true,
            "prune_unentitled_models": true,
            "include_capability_matrix": true
        }),
    )
    .await;

    // 1. Counts: healthy=2 (k-healthy + k-401 after refresh), tos_banned=1, verify_required=1, model_not_entitled=1
    assert_eq!(
        result.pointer("/counts/healthy").and_then(Value::as_u64),
        Some(2),
        "result={result}"
    );
    assert_eq!(
        result.pointer("/counts/tos_banned").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        result
            .pointer("/counts/verify_required")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        result
            .pointer("/counts/model_not_entitled")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        result
            .pointer("/counts/token_invalid")
            .and_then(Value::as_u64),
        Some(0)
    );

    // 2. 401 refresh happened once for k-401
    assert_eq!(
        state.refresh_calls.lock().expect("lock").as_slice(),
        ["k-401"]
    );

    // 3. Target selection preferred -medium over -high/-low/-thinking and skipped -disabled
    let accounts = result["accounts"].as_array().expect("accounts array");
    let healthy_acc = accounts
        .iter()
        .find(|a| a["key_id"] == "k-healthy")
        .expect("k-healthy");
    assert_eq!(
        healthy_acc["resolved_target_model"],
        "gemini-3.8-flash-medium"
    );
    assert!(healthy_acc["capability_matrix"].is_object());
    let k401_acc = accounts
        .iter()
        .find(|a| a["key_id"] == "k-401")
        .expect("k-401");
    assert_eq!(k401_acc["oauth_refreshed"], true);
    assert_eq!(k401_acc["status"], "healthy");

    // 4. ToS banned was disabled with note and NEVER deleted; verify_required was NOT deleted; model_not_entitled stayed active with pruned models
    assert!(
        state.deleted_keys.lock().expect("lock").is_empty(),
        "ToS banned and verify_required (default) must NOT be deleted"
    );
    let keys_after = state.keys.lock().expect("lock");
    assert_eq!(keys_after["k-tos"]["is_active"], false);
    assert!(keys_after["k-tos"]["note"]
        .as_str()
        .unwrap_or_default()
        .contains("tos_banned"));
    assert_eq!(keys_after["k-verify"]["is_active"], true);
    assert_eq!(keys_after["k-unentitled"]["is_active"], true);
    assert_eq!(
        keys_after["k-unentitled"]["allowed_models"],
        json!(["gemini-2.5-flash"])
    );

    // 5. Cache invalidated and NO plaintext secrets leaked
    assert_eq!(state.cache_invalidations.load(Ordering::SeqCst), 1);
    let serialized = result.to_string();
    for secret in [
        "at-healthy",
        "at-refreshed-valid",
        "rt-secret-healthy-1111",
        "rt-secret-tos-2222",
        "rt-secret-401-5555",
    ] {
        assert!(!serialized.contains(secret), "leaked secret {secret}");
    }
}

// ===========================================================================
// Test 3: import_and_rehome_oauth (mode = "import_json")
// ===========================================================================

#[derive(Clone)]
struct ImportMockState {
    providers: Arc<Mutex<BTreeMap<String, Value>>>,
    keys_by_provider: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    exports_by_key: Arc<Mutex<BTreeMap<String, Value>>>,
    imported_calls: Arc<Mutex<Vec<(String, Value)>>>,
    patched_providers: Arc<Mutex<Vec<(String, Value)>>>,
    cache_invalidations: Arc<AtomicUsize>,
    next_id: Arc<AtomicUsize>,
    /// Refresh tokens that simulate silent 401 auto_removed=true after import
    auto_remove_rts: Arc<BTreeSet<String>>,
}

fn build_import_rehome_admin(
    state: ImportMockState,
    models_by_provider: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    deleted_models: Arc<Mutex<Vec<(String, String)>>>,
    batch_deleted_ids: Arc<Mutex<Vec<String>>>,
    test_model_calls: Arc<Mutex<Vec<Value>>>,
    test_model_succeeds: bool,
) -> Router {
    Router::new()
        .route(
            "/api/admin/system/version",
            get(|| async { Json(json!({ "version": "2.0.0-test" })) }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get({
                let st = state.clone();
                move |Path(pid): Path<String>| {
                    let st = st.clone();
                    async move {
                        let prov = st
                            .providers
                            .lock()
                            .expect("lock")
                            .get(&pid)
                            .cloned()
                            .unwrap_or_else(|| json!({ "id": pid, "name": pid }));
                        Json(prov)
                    }
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch({
                let st = state.clone();
                move |Path(pid): Path<String>, Json(body): Json<Value>| {
                    let st = st.clone();
                    async move {
                        st.patched_providers
                            .lock()
                            .expect("lock")
                            .push((pid.clone(), body.clone()));
                        if let Some(p) = st.providers.lock().expect("lock").get_mut(&pid) {
                            if let Some(pa) = body.get("pool_advanced") {
                                p["pool_advanced"] = pa.clone();
                            }
                        }
                        Json(json!({ "id": pid, "updated": true }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get({
                let st = state.clone();
                move |Path(pid): Path<String>| {
                    let st = st.clone();
                    async move {
                        let list = st
                            .keys_by_provider
                            .lock()
                            .expect("lock")
                            .get(&pid)
                            .cloned()
                            .unwrap_or_default();
                        Json(json!({ "keys": list }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/export",
            get({
                let st = state.clone();
                move |Path(kid): Path<String>| {
                    let st = st.clone();
                    async move {
                        match st.exports_by_key.lock().expect("lock").get(&kid).cloned() {
                            Some(v) => (StatusCode::OK, Json(v)),
                            None => (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))),
                        }
                    }
                }
            }),
        )
        .route(
            "/api/admin/provider-oauth/providers/{pid}/import-refresh-token",
            post({
                let st = state.clone();
                move |Path(pid): Path<String>, Json(body): Json<Value>| {
                    let st = st.clone();
                    async move {
                        st.imported_calls
                            .lock()
                            .expect("lock")
                            .push((pid.clone(), body.clone()));
                        let n = st.next_id.fetch_add(1, Ordering::SeqCst) + 1;
                        let kid = format!("imp-key-{n}");
                        let rt = body
                            .get("refresh_token")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = body
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unnamed")
                            .to_string();
                        let email = body.get("email").cloned().unwrap_or(Value::Null);

                        // Simulate silent 401 auto_removed=true when configured
                        if !st.auto_remove_rts.contains(&rt) {
                            st.keys_by_provider
                                .lock()
                                .expect("lock")
                                .entry(pid.clone())
                                .or_default()
                                .push(json!({
                                    "id": kid,
                                    "name": name,
                                    "email": email,
                                    "is_active": true
                                }));
                            st.exports_by_key.lock().expect("lock").insert(
                                kid.clone(),
                                json!({
                                    "refresh_token": rt,
                                    "access_token": body.get("access_token").cloned().unwrap_or(json!("at-imported")),
                                    "email": email
                                }),
                            );
                        }
                        Json(json!({ "key_id": kid, "provider_id": pid, "status": "imported" }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/endpoints/keys/batch-delete",
            post({
                let st = state.clone();
                let batch_deleted_ids = batch_deleted_ids.clone();
                move |Json(body): Json<Value>| {
                    let st = st.clone();
                    let batch_deleted_ids = batch_deleted_ids.clone();
                    async move {
                        let ids: Vec<String> = body
                            .get("ids")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let id_set: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
                        for list in st.keys_by_provider.lock().expect("lock").values_mut() {
                            list.retain(|k| {
                                !k.get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|id| id_set.contains(id))
                            });
                        }
                        batch_deleted_ids.lock().expect("lock").extend(ids.clone());
                        Json(json!({ "success_count": ids.len(), "failed_count": 0, "failed": [] }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get({
                let models_by_provider = models_by_provider.clone();
                move |Path(pid): Path<String>| {
                    let models_by_provider = models_by_provider.clone();
                    async move {
                        let list = models_by_provider
                            .lock()
                            .expect("lock")
                            .get(&pid)
                            .cloned()
                            .unwrap_or_default();
                        Json(json!({ "models": list }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models/{mid}",
            delete({
                let models_by_provider = models_by_provider.clone();
                let deleted_models = deleted_models.clone();
                move |Path((pid, mid)): Path<(String, String)>| {
                    let models_by_provider = models_by_provider.clone();
                    let deleted_models = deleted_models.clone();
                    async move {
                        deleted_models
                            .lock()
                            .expect("lock")
                            .push((pid.clone(), mid.clone()));
                        if let Some(list) = models_by_provider.lock().expect("lock").get_mut(&pid) {
                            list.retain(|m| m.get("id").and_then(Value::as_str) != Some(mid.as_str()));
                        }
                        Json(json!({ "deleted": true }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/provider-query/test-model",
            post({
                let test_model_calls = test_model_calls.clone();
                move |Json(body): Json<Value>| {
                    let test_model_calls = test_model_calls.clone();
                    async move {
                        test_model_calls.lock().expect("lock").push(body);
                        Json(json!({ "success": test_model_succeeds, "status_code": if test_model_succeeds { 200 } else { 500 } }))
                    }
                }
            }),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post({
                let st = state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        st.cache_invalidations.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "invalidated": true }))
                    }
                }
            }),
        )
}

fn build_import_probe_upstream() -> Router {
    Router::new()
        .route(
            "/v1internal:fetchAvailableModels",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                match auth {
                    "Bearer at-prem" => (
                        StatusCode::OK,
                        Json(json!({
                            "models": {
                                "gemini-2.5-flash": {},
                                "claude-opus-5-5-medium": {}
                            }
                        })),
                    ),
                    _ => (
                        StatusCode::OK,
                        Json(json!({
                            "models": {
                                "gemini-2.5-flash": {}
                            }
                        })),
                    ),
                }
            }),
        )
        .route(
            "/v1internal:generateContent",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                match auth {
                    "Bearer at-banned-fake-working" => (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": { "message": "Terms of Service violation" } })),
                    ),
                    _ => (
                        StatusCode::OK,
                        Json(json!({
                            "response": {
                                "candidates": [{ "content": { "parts": [{ "text": "ok" }] } }]
                            }
                        })),
                    ),
                }
            }),
        )
}

#[tokio::test]
async fn import_json_dedupes_gmail_filters_bans_routes_premium_and_catches_auto_removed() {
    let mut providers = BTreeMap::new();
    providers.insert(
        "pool-std".to_string(),
        json!({ "id": "pool-std", "name": "Standard" }),
    );
    providers.insert(
        "pool-prem".to_string(),
        json!({ "id": "pool-prem", "name": "Premium" }),
    );

    // Seed pool-std with 3 active keys so adding 1 more triggers pool_advanced: {} (> 3)
    let mut keys_by_provider = BTreeMap::new();
    keys_by_provider.insert(
        "pool-std".to_string(),
        vec![
            json!({ "id": "ex-1", "name": "alice.smith@gmail.com", "is_active": true }),
            json!({ "id": "ex-2", "name": "bob@example.com", "is_active": true }),
            json!({ "id": "ex-3", "name": "carol@example.com", "is_active": true }),
        ],
    );
    keys_by_provider.insert("pool-prem".to_string(), vec![]);

    let mut exports_by_key = BTreeMap::new();
    exports_by_key.insert(
        "ex-1".to_string(),
        json!({ "refresh_token": "rt-existing-1", "email": "alice.smith@gmail.com" }),
    );
    exports_by_key.insert(
        "ex-2".to_string(),
        json!({ "refresh_token": "rt-existing-2", "email": "bob@example.com" }),
    );
    exports_by_key.insert(
        "ex-3".to_string(),
        json!({ "refresh_token": "rt-existing-3", "email": "carol@example.com" }),
    );

    let auto_remove_rts: BTreeSet<String> =
        ["rt-anon-autoremoved".to_string()].into_iter().collect();

    let state = ImportMockState {
        providers: Arc::new(Mutex::new(providers)),
        keys_by_provider: Arc::new(Mutex::new(keys_by_provider)),
        exports_by_key: Arc::new(Mutex::new(exports_by_key)),
        imported_calls: Arc::new(Mutex::new(Vec::new())),
        patched_providers: Arc::new(Mutex::new(Vec::new())),
        cache_invalidations: Arc::new(AtomicUsize::new(0)),
        next_id: Arc::new(AtomicUsize::new(0)),
        auto_remove_rts: Arc::new(auto_remove_rts),
    };

    let admin_router = build_import_rehome_admin(
        state.clone(),
        Arc::new(Mutex::new(BTreeMap::new())),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
        true,
    );
    let (admin_url, _ah) = spawn_router(admin_router).await;
    let (ag_url, _ugh) = spawn_router(build_import_probe_upstream()).await;
    let (mcp_url, _mh) = spawn_router(build_mcp_router(McpServerConfig::new(admin_url))).await;

    let client = reqwest::Client::new();
    let sid = init_mcp_session(&client, &mcp_url).await;

    let result = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "import_and_rehome_oauth",
        json!({
            "mode": "import_json",
            "target_provider_id": "pool-std",
            "premium_provider_id": "pool-prem",
            "premium_model_family": "claude-opus-5-5",
            "antigravity_base_url": ag_url,
            "probe_liveness": true,
            "dry_run": false,
            "accounts": [
                {
                    "email": "alicesmith@gmail.com",
                    "refresh_token": "rt-different-but-same-gmail",
                    "access_token": "at-std",
                    "status": "working"
                },
                {
                    "email": "prem@example.com",
                    "refresh_token": "rt-prem-secret-01",
                    "access_token": "at-prem",
                    "status": "working"
                },
                {
                    "email": "std@example.com",
                    "refresh_token": "rt-std-secret-02",
                    "access_token": "at-std",
                    "status": "working"
                },
                {
                    "email": "banned@example.com",
                    "refresh_token": "rt-banned-secret-03",
                    "access_token": "at-banned-fake-working",
                    "status": "working"
                },
                {
                    "refresh_token": "rt-anon-autoremoved",
                    "access_token": "at-std",
                    "status": "working"
                }
            ]
        }),
    )
    .await;

    assert_eq!(
        result
            .pointer("/counts/already_in_pool")
            .and_then(Value::as_u64),
        Some(1),
        "result={result}"
    );
    assert_eq!(
        result
            .pointer("/counts/filtered_tos_banned")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        result
            .pointer("/counts/routed_to_premium")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        result
            .pointer("/counts/routed_to_standard")
            .and_then(Value::as_u64),
        Some(2)
    );

    // Verify routing destinations and unique fallback name
    let imports = state.imported_calls.lock().expect("lock");
    assert_eq!(imports.len(), 3);
    assert!(imports
        .iter()
        .any(|(pid, body)| pid == "pool-prem" && body["email"] == "prem@example.com"));
    assert!(imports
        .iter()
        .any(|(pid, body)| pid == "pool-std" && body["email"] == "std@example.com"));
    let expected_anon_name = format!("unknown-{}", &sha256_prefix12("rt-anon-autoremoved")[..10]);
    assert!(
        imports
            .iter()
            .any(|(pid, body)| pid == "pool-std" && body["name"] == expected_anon_name),
        "imports={imports:?}"
    );

    // Verify silent auto_removed=true was caught by readback
    let missing = result["auto_removed_or_missing"]
        .as_array()
        .expect("auto_removed_or_missing");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0]["name"], expected_anon_name);
    assert_eq!(
        result
            .pointer("/verification/verified")
            .and_then(Value::as_bool),
        Some(false)
    );

    // Verify pool_advanced: {} enabled on pool-std (3 existing + 1 persisted = 4 > 3)
    assert!(
        state
            .patched_providers
            .lock()
            .expect("lock")
            .iter()
            .any(|(pid, body)| pid == "pool-std" && body["pool_advanced"] == json!({})),
        "pool_advanced should be auto-enabled when active keys > 3"
    );
    assert_eq!(state.cache_invalidations.load(Ordering::SeqCst), 1);

    // No plaintext secrets leaked
    let raw = result.to_string();
    for s in [
        "rt-prem-secret-01",
        "rt-std-secret-02",
        "rt-banned-secret-03",
        "rt-anon-autoremoved",
    ] {
        assert!(!raw.contains(s), "leaked secret {s}");
    }
}

// ===========================================================================
// Test 4 & 5: import_and_rehome_oauth (mode = "rehome") happy path & conservation guard
// ===========================================================================

#[tokio::test]
async fn rehome_exports_canaries_verifies_conservation_deletes_source_and_cleans_shell_models() {
    let mut providers = BTreeMap::new();
    providers.insert(
        "src-pool".to_string(),
        json!({ "id": "src-pool", "name": "Source" }),
    );
    providers.insert(
        "dst-pool".to_string(),
        json!({ "id": "dst-pool", "name": "Target" }),
    );

    let mut keys_by_provider = BTreeMap::new();
    keys_by_provider.insert(
        "src-pool".to_string(),
        vec![
            json!({
                "id": "src-k1",
                "name": "u1@example.com",
                "is_active": true,
                "allowed_models": ["claude-opus-5-5-medium", "gemini-2.5-flash"]
            }),
            json!({
                "id": "src-k2",
                "name": "u2@example.com",
                "is_active": true,
                "allowed_models": ["claude-opus-5-5-high"]
            }),
            json!({
                "id": "src-k3-keep",
                "name": "u3@example.com",
                "is_active": true,
                "allowed_models": ["gemini-2.5-flash"]
            }),
        ],
    );
    keys_by_provider.insert("dst-pool".to_string(), vec![]);

    let mut exports_by_key = BTreeMap::new();
    exports_by_key.insert(
        "src-k1".to_string(),
        json!({ "refresh_token": "rt-move-1", "email": "u1@example.com" }),
    );
    exports_by_key.insert(
        "src-k2".to_string(),
        json!({ "refresh_token": "rt-move-2", "email": "u2@example.com" }),
    );
    exports_by_key.insert(
        "src-k3-keep".to_string(),
        json!({ "refresh_token": "rt-stay-3", "email": "u3@example.com" }),
    );

    let mut models_map = BTreeMap::new();
    models_map.insert(
        "src-pool".to_string(),
        vec![
            json!({ "id": "m-opus", "model_id": "claude-opus-5-5-medium" }),
            json!({ "id": "m-flash", "model_id": "gemini-2.5-flash" }),
        ],
    );
    let models_by_provider = Arc::new(Mutex::new(models_map));
    let deleted_models = Arc::new(Mutex::new(Vec::new()));
    let batch_deleted_ids = Arc::new(Mutex::new(Vec::new()));
    let test_model_calls = Arc::new(Mutex::new(Vec::new()));

    let state = ImportMockState {
        providers: Arc::new(Mutex::new(providers)),
        keys_by_provider: Arc::new(Mutex::new(keys_by_provider)),
        exports_by_key: Arc::new(Mutex::new(exports_by_key)),
        imported_calls: Arc::new(Mutex::new(Vec::new())),
        patched_providers: Arc::new(Mutex::new(Vec::new())),
        cache_invalidations: Arc::new(AtomicUsize::new(0)),
        next_id: Arc::new(AtomicUsize::new(0)),
        auto_remove_rts: Arc::new(BTreeSet::new()),
    };

    let admin_router = build_import_rehome_admin(
        state.clone(),
        models_by_provider.clone(),
        deleted_models.clone(),
        batch_deleted_ids.clone(),
        test_model_calls.clone(),
        true,
    );
    let (admin_url, _ah) = spawn_router(admin_router).await;
    let (mcp_url, _mh) = spawn_router(build_mcp_router(McpServerConfig::new(admin_url))).await;

    let client = reqwest::Client::new();
    let sid = init_mcp_session(&client, &mcp_url).await;

    let result = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "import_and_rehome_oauth",
        json!({
            "mode": "rehome",
            "source_provider_id": "src-pool",
            "target_provider_id": "dst-pool",
            "filter_model": "claude-opus-5-5",
            "verify_first_with_test_model": "claude-opus-5-5-medium",
            "cleanup_empty_source_models": true,
            "dry_run": false
        }),
    )
    .await;

    assert_eq!(result["imported_count"], 2, "result={result}");
    assert_eq!(
        result
            .pointer("/conservation/conserved")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(result["source_deletion_blocked"], false);
    assert_eq!(result["deleted_source_count"], 2);
    assert_eq!(
        result
            .pointer("/verification/verified")
            .and_then(Value::as_bool),
        Some(true)
    );

    // Canary test-model ran once before bulk import
    assert_eq!(test_model_calls.lock().expect("lock").len(), 1);
    assert_eq!(
        test_model_calls.lock().expect("lock")[0]["model_id"],
        "claude-opus-5-5-medium"
    );

    // Source deleted ONLY src-k1 and src-k2 (kept src-k3-keep)
    let del_ids = batch_deleted_ids.lock().expect("lock");
    assert_eq!(del_ids.as_slice(), ["src-k1", "src-k2"]);

    // Source shell model m-opus deleted, m-flash preserved
    let del_models = deleted_models.lock().expect("lock");
    assert_eq!(
        del_models.as_slice(),
        [("src-pool".to_string(), "m-opus".to_string())]
    );
    assert_eq!(state.cache_invalidations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rehome_blocks_source_deletion_when_conservation_fails() {
    let mut providers = BTreeMap::new();
    providers.insert(
        "src-pool".to_string(),
        json!({ "id": "src-pool", "name": "Source" }),
    );
    providers.insert(
        "dst-pool".to_string(),
        json!({ "id": "dst-pool", "name": "Target" }),
    );

    let mut keys_by_provider = BTreeMap::new();
    keys_by_provider.insert(
        "src-pool".to_string(),
        vec![
            json!({ "id": "src-k1", "name": "u1@example.com", "is_active": true }),
            json!({ "id": "src-k2", "name": "u2@example.com", "is_active": true }),
        ],
    );
    keys_by_provider.insert("dst-pool".to_string(), vec![]);

    let mut exports_by_key = BTreeMap::new();
    exports_by_key.insert(
        "src-k1".to_string(),
        json!({ "refresh_token": "rt-ok-1", "email": "u1@example.com" }),
    );
    exports_by_key.insert(
        "src-k2".to_string(),
        json!({ "refresh_token": "rt-dropped-2", "email": "u2@example.com" }),
    );

    let batch_deleted_ids = Arc::new(Mutex::new(Vec::new()));
    let state = ImportMockState {
        providers: Arc::new(Mutex::new(providers)),
        keys_by_provider: Arc::new(Mutex::new(keys_by_provider)),
        exports_by_key: Arc::new(Mutex::new(exports_by_key)),
        imported_calls: Arc::new(Mutex::new(Vec::new())),
        patched_providers: Arc::new(Mutex::new(Vec::new())),
        cache_invalidations: Arc::new(AtomicUsize::new(0)),
        next_id: Arc::new(AtomicUsize::new(0)),
        // Simulate rt-dropped-2 silently disappearing from target readback
        auto_remove_rts: Arc::new(["rt-dropped-2".to_string()].into_iter().collect()),
    };

    let admin_router = build_import_rehome_admin(
        state.clone(),
        Arc::new(Mutex::new(BTreeMap::new())),
        Arc::new(Mutex::new(Vec::new())),
        batch_deleted_ids.clone(),
        Arc::new(Mutex::new(Vec::new())),
        true,
    );
    let (admin_url, _ah) = spawn_router(admin_router).await;
    let (mcp_url, _mh) = spawn_router(build_mcp_router(McpServerConfig::new(admin_url))).await;

    let client = reqwest::Client::new();
    let sid = init_mcp_session(&client, &mcp_url).await;

    let result = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "import_and_rehome_oauth",
        json!({
            "mode": "rehome",
            "source_provider_id": "src-pool",
            "target_provider_id": "dst-pool",
            "dry_run": false
        }),
    )
    .await;

    assert_eq!(
        result
            .pointer("/conservation/conserved")
            .and_then(Value::as_bool),
        Some(false),
        "result={result}"
    );
    assert_eq!(result["source_deletion_blocked"], true);
    assert_eq!(result["deleted_source_count"], 0);
    assert!(
        batch_deleted_ids.lock().expect("lock").is_empty(),
        "MUST NOT delete source keys when key conservation fails"
    );
    assert_eq!(
        state.keys_by_provider.lock().expect("lock")["src-pool"].len(),
        2
    );
}

// ===========================================================================
// Test 6: manage_codex_reset_credits (inspect + dry_run consume + execute consume + readback)
// ===========================================================================

#[derive(Clone)]
struct CodexResetMockState {
    keys: Arc<Mutex<Vec<Value>>>,
    consume_requests: Arc<Mutex<Vec<(String, Value)>>>,
    cache_invalidations: Arc<AtomicUsize>,
}

fn build_codex_reset_admin(state: CodexResetMockState) -> Router {
    Router::new()
        .route(
            "/api/admin/system/version",
            get(|| async { Json(json!({ "version": "2.0.0-test" })) }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|Path(pid): Path<String>| async move {
                Json(json!({
                    "id": pid,
                    "name": "Codex Main Pool",
                    "provider_type": "codex"
                }))
            }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(st): State<CodexResetMockState>| async move {
                Json(json!({ "keys": st.keys.lock().expect("lock").clone() }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/pool-status",
            get(|State(st): State<CodexResetMockState>| async move {
                let keys = st.keys.lock().expect("lock");
                let items: Vec<Value> = keys
                    .iter()
                    .map(|k| {
                        json!({
                            "key_id": k["id"],
                            "in_cooldown": k.get("in_cooldown").cloned().unwrap_or(json!(false)),
                            "health_score": k.get("health_score").cloned().unwrap_or(json!(1.0))
                        })
                    })
                    .collect();
                Json(json!({ "keys": items }))
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/codex-reset-credit/consume",
            post(
                |State(st): State<CodexResetMockState>,
                 Path(kid): Path<String>,
                 Json(body): Json<Value>| async move {
                    // Enforce gateway contract: idempotency_key + explicit expected_credential_generation
                    let idem = body
                        .get("idempotency_key")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if idem.trim().is_empty() || body.get("expected_credential_generation").is_none()
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": "missing idempotency_key or expected_credential_generation" })),
                        );
                    }
                    st.consume_requests
                        .lock()
                        .expect("lock")
                        .push((kid.clone(), body));
                    let mut keys = st.keys.lock().expect("lock");
                    if let Some(k) = keys.iter_mut().find(|k| k["id"] == kid) {
                        k["upstream_metadata"]["codex"]["primary_used_percent"] = json!(0.0);
                        k["upstream_metadata"]["codex"]["reset_credits"]["available_count"] = json!(1);
                        k["upstream_metadata"]["codex"]["reset_credits"]["updated_at"] = json!(1_770_000_999);
                        k["upstream_metadata"]["codex"]["reset_credits"]["detail_source"] = json!("local_consume");
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "status": "success",
                            "outcome": "reset",
                            "refresh_status": "success"
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(st): State<CodexResetMockState>| async move {
                st.cache_invalidations.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "invalidated": true }))
            }),
        )
        .with_state(state)
}

#[tokio::test]
async fn manage_codex_reset_credits_inspects_and_consumes_with_readback() {
    let state = CodexResetMockState {
        keys: Arc::new(Mutex::new(vec![
            json!({
                "id": "k-codex-1",
                "name": "codex-a@example.com",
                "is_active": true,
                "in_cooldown": true,
                "cooldown_until": "2026-12-10T12:00:00Z",
                "health_score": 0.4,
                "upstream_metadata": {
                    "codex": {
                        "credential_generation": "gen-v1",
                        "primary_used_percent": 98.5,
                        "primary_reset_at": 1_770_010_000,
                        "account_quota_reset_pending": false,
                        "reset_credits": {
                            "available_count": 2,
                            "updated_at": 1_770_000_100,
                            "detail_source": "wham",
                            "detail_status": "fresh",
                            "credits": [
                                { "id": "rc-1", "display_key": "credit-1", "expires_at": 1_780_000_000 },
                                { "id": "rc-2", "display_key": "credit-2", "expires_at": 1_790_000_000 }
                            ]
                        }
                    }
                }
            }),
            json!({
                "id": "k-codex-2",
                "name": "codex-b@example.com",
                "is_active": true,
                "in_cooldown": false,
                "health_score": 1.0,
                "upstream_metadata": {
                    "codex": {
                        "credential_generation": "gen-v2",
                        "primary_used_percent": 10.0,
                        "reset_credits": {
                            "available_count": 0,
                            "credits": []
                        }
                    }
                }
            }),
        ])),
        consume_requests: Arc::new(Mutex::new(Vec::new())),
        cache_invalidations: Arc::new(AtomicUsize::new(0)),
    };

    let (admin_url, _ah) = spawn_router(build_codex_reset_admin(state.clone())).await;
    let (mcp_url, _mh) = spawn_router(build_mcp_router(McpServerConfig::new(admin_url))).await;

    let client = reqwest::Client::new();
    let sid = init_mcp_session(&client, &mcp_url).await;

    // 1. Inspect
    let inspected = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "manage_codex_reset_credits",
        json!({
            "provider_id": "prov-codex",
            "action": "inspect"
        }),
    )
    .await;
    assert_eq!(
        inspected
            .pointer("/summary/inspected_keys")
            .and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        inspected
            .pointer("/summary/keys_with_reset_credits")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        inspected
            .pointer("/summary/total_available_credits")
            .and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        inspected
            .pointer("/summary/consumable_keys")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        inspected
            .pointer("/summary/in_cooldown_keys")
            .and_then(Value::as_u64),
        Some(1)
    );

    // 2. Dry-run consume does not hit backend consume route
    let planned = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "manage_codex_reset_credits",
        json!({
            "provider_id": "prov-codex",
            "action": "consume",
            "dry_run": true
        }),
    )
    .await;
    assert_eq!(planned["dry_run"], true);
    assert_eq!(
        planned
            .pointer("/plan/actions")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert!(state.consume_requests.lock().expect("lock").is_empty());

    // 3. Real consume -> sends expected_credential_generation + idempotency_key, reads back updated state, invalidates cache
    let consumed = call_mcp_tool(
        &client,
        &mcp_url,
        &sid,
        "manage_codex_reset_credits",
        json!({
            "provider_id": "prov-codex",
            "action": "consume",
            "dry_run": false
        }),
    )
    .await;
    assert_eq!(consumed["dry_run"], false);
    assert_eq!(
        consumed
            .pointer("/verification/verified")
            .and_then(Value::as_bool),
        Some(true),
        "consumed={consumed}"
    );
    assert_eq!(
        consumed
            .pointer("/readback/0/available_count_before")
            .and_then(Value::as_u64),
        Some(2)
    );
    assert_eq!(
        consumed
            .pointer("/readback/0/available_count_after")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        consumed
            .pointer("/readback/0/primary_used_percent_after")
            .and_then(Value::as_f64),
        Some(0.0)
    );
    assert_eq!(
        consumed
            .pointer("/readback/0/state_updated")
            .and_then(Value::as_bool),
        Some(true)
    );

    let reqs = state.consume_requests.lock().expect("lock");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "k-codex-1");
    assert_eq!(reqs[0].1["expected_credential_generation"], "gen-v1");
    assert!(!reqs[0].1["idempotency_key"]
        .as_str()
        .unwrap_or_default()
        .is_empty());
    assert_eq!(state.cache_invalidations.load(Ordering::SeqCst), 1);
}

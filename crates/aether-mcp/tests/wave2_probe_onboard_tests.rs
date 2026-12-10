use aether_mcp::admin_client::AdminClient;
use aether_mcp::probe::engine::{probe_site_and_matrix, MatrixProbeOptions, ProbeKeyInput};
use aether_mcp::probe::formats::{
    ProbeOutcomeKind, CLAUDE_CLI_USER_AGENT, FMT_CLAUDE_MESSAGES, FMT_OPENAI_CHAT,
    FMT_OPENAI_RESPONSES, FMT_OPENAI_RESPONSES_COMPACT,
};
use aether_mcp::probe::oauth_antigravity::{
    classify_antigravity_account, fetch_available_models, probe_generate_content,
    AntigravityAccountStatus,
};
use aether_mcp::probe::vendors::{
    detect_official_vendor_profile, is_fixed_template_provider_type, query_official_vendor_balance,
    VendorBalanceStatus,
};
use aether_mcp::probe::{ProbeClient, ProbeConfig};
use aether_mcp::{register_all_tools, ToolContext, ToolRegistry};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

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

fn build_tool_context(admin_url: &str) -> (ToolRegistry, ToolContext) {
    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    let admin = AdminClient::new(admin_url, "test-admin-token", None)
        .with_retry_policy(0, Duration::from_millis(10));
    let ctx = ToolContext {
        admin,
        backup_dir: None,
        default_upstream_proxy: None,
        registered_tools_count: registry.len(),
    };
    (registry, ctx)
}

// ============================================================================
// 1. Strict JSON validation: SPA HTML 200, 200 wrapped error, reasoning_content, compact ban
// ============================================================================

#[tokio::test]
async fn strict_json_validation_blocks_spa_html_and_200_errors_accepts_reasoning_content() {
    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "object": "list",
                        "data": [
                            { "id": "spa-model" },
                            { "id": "err-model" },
                            { "id": "reason-model" }
                        ]
                    })),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match model {
                    "spa-model" => (
                        StatusCode::OK,
                        [(http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<!DOCTYPE html><html><head><title>New API</title></head><body>SPA</body></html>".to_string(),
                    )
                        .into_response(),
                    "err-model" => (
                        StatusCode::OK,
                        Json(json!({
                            "error": {
                                "message": "upstream channel has no quota",
                                "type": "insufficient_quota"
                            }
                        })),
                    )
                        .into_response(),
                    "reason-model" => (
                        StatusCode::OK,
                        Json(json!({
                            "id": "chatcmpl-reason",
                            "choices": [
                                {
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "reasoning_content": "thinking step 1"
                                    },
                                    "finish_reason": "stop"
                                }
                            ]
                        })),
                    )
                        .into_response(),
                    _ => (StatusCode::NOT_FOUND, "unknown model").into_response(),
                }
            }),
        );

    let (base_url, handle) = spawn_router(upstream).await;
    let secret = "sk-plain-secret-must-not-leak-9999";

    let mut opts = MatrixProbeOptions::new(
        format!("{base_url}/v1"),
        vec![ProbeKeyInput::new("primary", secret)],
    );
    opts.models = Some(vec![
        "spa-model".into(),
        "err-model".into(),
        "reason-model".into(),
    ]);
    opts.probe_formats = Some(vec![
        FMT_OPENAI_CHAT.into(),
        FMT_OPENAI_RESPONSES_COMPACT.into(),
    ]);

    let report = probe_site_and_matrix(opts)
        .await
        .expect("probe should finish");

    // Ensure `openai:responses:compact` was stripped and warned.
    assert!(report
        .recommended_endpoints
        .iter()
        .all(|e| e.api_format != FMT_OPENAI_RESPONSES_COMPACT));
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains(FMT_OPENAI_RESPONSES_COMPACT)));

    let find_cell = |m: &str| {
        report
            .matrix
            .iter()
            .find(|c| c.model == m && c.api_format == FMT_OPENAI_CHAT)
            .expect("cell present")
    };
    assert_eq!(
        find_cell("spa-model").outcome,
        ProbeOutcomeKind::SpaHtmlFalsePositive
    );
    assert!(!find_cell("spa-model").supported);

    assert_eq!(
        find_cell("err-model").outcome,
        ProbeOutcomeKind::JsonErrorEnvelope
    );
    assert!(!find_cell("err-model").supported);

    assert_eq!(find_cell("reason-model").outcome, ProbeOutcomeKind::Ok);
    assert!(find_cell("reason-model").supported);

    // Redaction invariant: plaintext secret must never appear in serialized report.
    let serialized = serde_json::to_string(&report).expect("serialize report");
    assert!(!serialized.contains(secret));

    handle.abort();
}

// ============================================================================
// 2. UA client-fingerprint gate detection & recommended_header_rules
// ============================================================================

#[tokio::test]
async fn ua_client_fingerprint_gate_retries_with_claude_cli_and_recommends_header_rules() {
    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({ "data": [{ "id": "claude-sonnet-4-6" }] })),
                )
            }),
        )
        .route(
            "/anthropic/v1/messages",
            post(|headers: HeaderMap, Json(_body): Json<Value>| async move {
                let ua = headers
                    .get(http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                let anthropic_ver = headers
                    .get("anthropic-version")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();

                if !ua.contains("claude-cli/") {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "type": "error",
                            "error": {
                                "type": "unauthorized_client_error",
                                "message": "Unauthorized client detected"
                            }
                        })),
                    );
                }
                assert_eq!(anthropic_ver, "2023-06-01");
                (
                    StatusCode::OK,
                    Json(json!({
                        "id": "msg_123",
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "text", "text": "hello" }]
                    })),
                )
            }),
        );

    let (base_url, handle) = spawn_router(upstream).await;
    let mut opts = MatrixProbeOptions::new(
        base_url.clone(),
        vec![ProbeKeyInput::new("k1", "sk-ua-gate-secret-12345")],
    );
    opts.models = Some(vec!["claude-sonnet-4-6".into()]);
    opts.probe_formats = Some(vec![FMT_CLAUDE_MESSAGES.into()]);

    let report = probe_site_and_matrix(opts).await.expect("probe succeeds");

    let claude_cell = report
        .matrix
        .iter()
        .find(|c| c.api_format == FMT_CLAUDE_MESSAGES)
        .expect("claude matrix cell");
    assert_eq!(claude_cell.outcome, ProbeOutcomeKind::Ok);
    assert!(claude_cell.used_client_fingerprint_retry);
    assert_eq!(
        claude_cell.normalized_base_url,
        format!("{base_url}/anthropic/v1")
    );

    let rules = report
        .recommended_header_rules
        .get(FMT_CLAUDE_MESSAGES)
        .expect("recommended header rules for claude:messages");
    assert!(rules
        .iter()
        .any(|r| r.key == "User-Agent" && r.value == CLAUDE_CLI_USER_AGENT));
    assert!(rules
        .iter()
        .any(|r| r.key == "anthropic-version" && r.value == "2023-06-01"));

    let ep = report
        .recommended_endpoints
        .iter()
        .find(|e| e.api_format == FMT_CLAUDE_MESSAGES)
        .expect("claude recommended endpoint");
    assert!(!ep.header_rules.is_empty());

    handle.abort();
}

// ============================================================================
// 3. Concurrency control: per-host serialization, 429 backoff, two-tier timeout ladder
// ============================================================================

#[tokio::test]
async fn scheduler_serializes_per_host_retries_429_and_escalates_slow_timeout() {
    #[derive(Clone, Default)]
    struct UpstreamState {
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        responses_calls: Arc<AtomicUsize>,
    }

    let st = UpstreamState::default();
    let st_for_assert = st.clone();

    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|State(st): State<UpstreamState>| async move {
                let cur = st.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                st.max_in_flight.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(25)).await;
                st.in_flight.fetch_sub(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    Json(json!({ "data": [{ "id": "slow-model" }] })),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|State(st): State<UpstreamState>| async move {
                // Return 429 on first call, 200 on retry.
                let n = st.chat_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": "rate limited" })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{ "message": { "content": "ok" }, "finish_reason": "stop" }]
                    })),
                )
            }),
        )
        .route(
            "/v1/responses",
            post(|State(st): State<UpstreamState>| async move {
                // First call sleeps 150ms (> fast_timeout 80ms) to trigger slow timeout retry.
                let n = st.responses_calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "object": "response",
                        "output_text": "hello from slow site"
                    })),
                )
            }),
        )
        .with_state(st);

    let (base_url, handle) = spawn_router(upstream).await;
    let mut opts = MatrixProbeOptions::new(
        format!("{base_url}/v1"),
        vec![
            ProbeKeyInput::new("k1", "sk-key-one-111111111"),
            ProbeKeyInput::new("k2", "sk-key-two-222222222"),
        ],
    );
    opts.models = Some(vec!["slow-model".into()]);
    opts.probe_formats = Some(vec![FMT_OPENAI_CHAT.into(), FMT_OPENAI_RESPONSES.into()]);
    opts.fast_timeout = Duration::from_millis(80);
    opts.slow_timeout = Duration::from_millis(500);
    opts.base_429_backoff = Duration::from_millis(20);

    let report = probe_site_and_matrix(opts).await.expect("probe finishes");

    // Per-host lock guarantees at most 1 concurrent request to the same host:port.
    assert_eq!(st_for_assert.max_in_flight.load(Ordering::SeqCst), 1);

    // 429 retry succeeded for openai:chat.
    assert!(report
        .matrix
        .iter()
        .filter(|c| c.api_format == FMT_OPENAI_CHAT)
        .all(|c| c.supported));
    assert!(st_for_assert.chat_calls.load(Ordering::SeqCst) >= 3);

    // Slow timeout retry triggered and succeeded for openai:responses.
    assert!(report
        .matrix
        .iter()
        .any(|c| c.api_format == FMT_OPENAI_RESPONSES && c.supported && c.retried_slow_timeout));

    handle.abort();
}

// ============================================================================
// Mock Aether Admin API for onboard_provider / upsert_provider_keys / repair_provider_endpoints
// ============================================================================

#[derive(Clone, Default)]
struct MockAdminDb {
    providers: Arc<Mutex<Vec<Value>>>,
    endpoints: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    keys: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    revealed_secrets: Arc<Mutex<HashMap<String, String>>>,
    models: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    endpoint_create_calls: Arc<AtomicUsize>,
    endpoint_update_calls: Arc<Mutex<Vec<(String, Value)>>>,
    key_create_calls: Arc<AtomicUsize>,
    key_update_calls: Arc<Mutex<Vec<(String, Value)>>>,
    provider_patch_calls: Arc<Mutex<Vec<(String, Value)>>>,
    model_patch_calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    cache_invalidations: Arc<AtomicUsize>,
    test_model_calls: Arc<Mutex<Vec<Value>>>,
    /// When true, `POST .../keys` with `auto_fetch_models=true` persists the key and returns 500!
    simulate_500_on_auto_fetch: Arc<Mutex<bool>>,
    id_seq: Arc<AtomicUsize>,
}

impl MockAdminDb {
    fn next_id(&self, prefix: &str) -> String {
        let n = self.id_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{prefix}-{n}")
    }
}

fn build_mock_admin_server(db: MockAdminDb) -> Router {
    Router::new()
        .route(
            "/api/admin/providers/summary",
            get(|State(db): State<MockAdminDb>| async move {
                let items = db.providers.lock().unwrap().clone();
                Json(json!({ "items": items, "total": items.len(), "total_pages": 1 }))
            }),
        )
        .route(
            "/api/admin/providers",
            post(|State(db): State<MockAdminDb>, Json(mut body): Json<Value>| async move {
                let pid = db.next_id("prov");
                let ptype = body
                    .get("provider_type")
                    .and_then(Value::as_str)
                    .unwrap_or("custom")
                    .to_string();
                body["id"] = json!(pid.clone());
                db.providers.lock().unwrap().push(body.clone());

                // Fixed-template providers automatically get backend-provisioned endpoints.
                if is_fixed_template_provider_type(&ptype) {
                    let eid = db.next_id("ep-auto");
                    db.endpoints
                        .lock()
                        .unwrap()
                        .entry(pid.clone())
                        .or_default()
                        .push(json!({
                            "id": eid,
                            "provider_id": pid,
                            "api_format": "claude:messages",
                            "base_url": "https://api.anthropic.com/v1",
                            "is_active": true,
                        }));
                }

                (StatusCode::OK, Json(body))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/summary",
            get(|State(db): State<MockAdminDb>, Path(pid): Path<String>| async move {
                let providers = db.providers.lock().unwrap();
                let found = providers
                    .iter()
                    .find(|p| p.get("id").and_then(Value::as_str) == Some(pid.as_str()))
                    .cloned();
                match found {
                    Some(p) => (StatusCode::OK, Json(p)),
                    None => (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))),
                }
            }),
        )
        .route(
            "/api/admin/providers/{pid}",
            patch(
                |State(db): State<MockAdminDb>, Path(pid): Path<String>, Json(patch_body): Json<Value>| async move {
                    db.provider_patch_calls
                        .lock()
                        .unwrap()
                        .push((pid.clone(), patch_body.clone()));
                    let mut providers = db.providers.lock().unwrap();
                    if let Some(p) = providers
                        .iter_mut()
                        .find(|p| p.get("id").and_then(Value::as_str) == Some(pid.as_str()))
                    {
                        if let (Some(dst), Some(src)) = (p.as_object_mut(), patch_body.as_object()) {
                            for (k, v) in src {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        return (StatusCode::OK, Json(p.clone()));
                    }
                    (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" })))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/endpoints",
            get(|State(db): State<MockAdminDb>, Path(pid): Path<String>| async move {
                let eps = db
                    .endpoints
                    .lock()
                    .unwrap()
                    .get(&pid)
                    .cloned()
                    .unwrap_or_default();
                Json(json!({ "endpoints": eps }))
            })
            .post(
                |State(db): State<MockAdminDb>, Path(pid): Path<String>, Json(mut body): Json<Value>| async move {
                    db.endpoint_create_calls.fetch_add(1, Ordering::SeqCst);
                    let eid = db.next_id("ep");
                    body["id"] = json!(eid);
                    body["is_active"] = json!(true);
                    db.endpoints
                        .lock()
                        .unwrap()
                        .entry(pid)
                        .or_default()
                        .push(body.clone());
                    (StatusCode::OK, Json(body))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/{eid}",
            put(
                |State(db): State<MockAdminDb>, Path(eid): Path<String>, Json(body): Json<Value>| async move {
                    db.endpoint_update_calls
                        .lock()
                        .unwrap()
                        .push((eid.clone(), body.clone()));
                    let mut all_eps = db.endpoints.lock().unwrap();
                    for eps in all_eps.values_mut() {
                        if let Some(ep) = eps
                            .iter_mut()
                            .find(|e| e.get("id").and_then(Value::as_str) == Some(eid.as_str()))
                        {
                            if let (Some(dst), Some(src)) = (ep.as_object_mut(), body.as_object()) {
                                for (k, v) in src {
                                    dst.insert(k.clone(), v.clone());
                                }
                            }
                            return (StatusCode::OK, Json(ep.clone()));
                        }
                    }
                    (StatusCode::NOT_FOUND, Json(json!({ "detail": "endpoint not found" })))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/defaults/{fmt}/body-rules",
            get(|| async { Json(json!({ "body_rules": [] })) }),
        )
        .route(
            "/api/admin/endpoints/providers/{pid}/keys",
            get(|State(db): State<MockAdminDb>, Path(pid): Path<String>| async move {
                let items = db
                    .keys
                    .lock()
                    .unwrap()
                    .get(&pid)
                    .cloned()
                    .unwrap_or_default();
                Json(json!({ "keys": items, "total": items.len(), "total_pages": 1 }))
            })
            .post(
                |State(db): State<MockAdminDb>, Path(pid): Path<String>, Json(body): Json<Value>| async move {
                    db.key_create_calls.fetch_add(1, Ordering::SeqCst);
                    let secret = body
                        .get("api_key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let auto_fetch = body
                        .get("auto_fetch_models")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let kid = db.next_id("key");
                    let mut stored = body.clone();
                    stored["id"] = json!(kid.clone());
                    stored["is_active"] = json!(true);
                    if let Some(obj) = stored.as_object_mut() {
                        obj.remove("api_key");
                    }
                    db.keys
                        .lock()
                        .unwrap()
                        .entry(pid)
                        .or_default()
                        .push(stored.clone());
                    db.revealed_secrets.lock().unwrap().insert(kid, secret);

                    if auto_fetch && *db.simulate_500_on_auto_fetch.lock().unwrap() {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "detail": "auto_fetch_models upstream error after key insert" })),
                        );
                    }

                    (StatusCode::OK, Json(stored))
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}/reveal",
            get(|State(db): State<MockAdminDb>, Path(kid): Path<String>| async move {
                let secrets = db.revealed_secrets.lock().unwrap();
                match secrets.get(&kid) {
                    Some(secret) => (
                        StatusCode::OK,
                        Json(json!({ "auth_type": "bearer", "api_key": secret })),
                    ),
                    None => (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))),
                }
            }),
        )
        .route(
            "/api/admin/endpoints/keys/{kid}",
            put(
                |State(db): State<MockAdminDb>, Path(kid): Path<String>, Json(body): Json<Value>| async move {
                    db.key_update_calls
                        .lock()
                        .unwrap()
                        .push((kid.clone(), body.clone()));
                    let mut all_keys = db.keys.lock().unwrap();
                    for list in all_keys.values_mut() {
                        if let Some(k) = list
                            .iter_mut()
                            .find(|k| k.get("id").and_then(Value::as_str) == Some(kid.as_str()))
                        {
                            if let (Some(dst), Some(src)) = (k.as_object_mut(), body.as_object()) {
                                for (field, val) in src {
                                    dst.insert(field.clone(), val.clone());
                                }
                            }
                            return (StatusCode::OK, Json(k.clone()));
                        }
                    }
                    (StatusCode::NOT_FOUND, Json(json!({ "detail": "key not found" })))
                },
            ),
        )
        .route(
            "/api/admin/providers/{pid}/models",
            get(|State(db): State<MockAdminDb>, Path(pid): Path<String>| async move {
                let items = db
                    .models
                    .lock()
                    .unwrap()
                    .get(&pid)
                    .cloned()
                    .unwrap_or_default();
                Json(json!({ "models": items }))
            }),
        )
        .route(
            "/api/admin/providers/{pid}/models/{mid}",
            patch(
                |State(db): State<MockAdminDb>,
                 Path((pid, mid)): Path<(String, String)>,
                 Json(body): Json<Value>| async move {
                    db.model_patch_calls
                        .lock()
                        .unwrap()
                        .push((pid.clone(), mid.clone(), body.clone()));
                    (StatusCode::OK, Json(json!({ "id": mid, "updated": true })))
                },
            ),
        )
        .route(
            "/api/admin/monitoring/cache/invalidate-routing",
            post(|State(db): State<MockAdminDb>| async move {
                db.cache_invalidations.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "ok": true }))
            }),
        )
        .route(
            "/api/admin/provider-query/test-model",
            post(|State(db): State<MockAdminDb>, Json(body): Json<Value>| async move {
                db.test_model_calls.lock().unwrap().push(body.clone());
                Json(json!({
                    "success": true,
                    "status_code": 200,
                    "latency_ms": 42,
                    "model": body.get("model")
                }))
            }),
        )
        .with_state(db)
}

// ============================================================================
// 4. `gpt-6.2-sol` only `openai:responses` (chat 400) + repair_provider_endpoints
// ============================================================================

#[tokio::test]
async fn gpt_6_2_sol_responses_only_matrix_and_repair_provider_endpoints_writes_exact_bindings() {
    // Mock upstream:
    // - GET /models -> 404 (forces /v1 auto-fix!)
    // - GET /v1/models -> 200 with gpt-4o and gpt-6.2-sol
    // - POST /v1/chat/completions -> gpt-4o 200 OK, gpt-6.2-sol 400 Bad Request
    // - POST /v1/responses -> both 200 OK
    let upstream = Router::new()
        .route(
            "/models",
            get(|| async { (StatusCode::NOT_FOUND, "not found") }),
        )
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "data": [
                            { "id": "gpt-4o" },
                            { "id": "gpt-6.2-sol" }
                        ]
                    })),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                if body.get("model").and_then(Value::as_str) == Some("gpt-6.2-sol") {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": { "message": "gpt-6.2-sol only supports /v1/responses" } })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{ "message": { "content": "ok" }, "finish_reason": "stop" }]
                    })),
                )
            }),
        )
        .route(
            "/v1/responses",
            post(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "object": "response",
                        "output": [{ "type": "message", "content": [{ "text": "ok" }] }]
                    })),
                )
            }),
        );

    let (upstream_url, upstream_handle) = spawn_router(upstream).await;

    let db = MockAdminDb::default();
    let pid = "prov-591".to_string();
    db.providers.lock().unwrap().push(json!({
        "id": pid,
        "name": "relay-591",
        "provider_type": "custom",
    }));
    // Existing misconfigured endpoint: missing `/v1` suffix and missing `openai:responses`.
    db.endpoints.lock().unwrap().insert(
        pid.clone(),
        vec![json!({
            "id": "ep-chat",
            "provider_id": pid,
            "api_format": "openai:chat",
            "base_url": upstream_url,
            "is_active": true,
        })],
    );
    db.keys.lock().unwrap().insert(
        pid.clone(),
        vec![json!({
            "id": "key-1",
            "name": "k1",
            "api_formats": ["openai:chat"],
            "auth_type": "bearer",
            "is_active": true,
            "note": "preserve-me",
        })],
    );
    db.revealed_secrets
        .lock()
        .unwrap()
        .insert("key-1".into(), "sk-relay-591-secret-abcd".into());
    db.models.lock().unwrap().insert(
        pid.clone(),
        vec![
            json!({ "id": "pm-gpt4o", "provider_model_name": "gpt-4o" }),
            json!({ "id": "pm-sol", "provider_model_name": "gpt-6.2-sol" }),
        ],
    );

    let (admin_url, admin_handle) = spawn_router(build_mock_admin_server(db.clone())).await;
    let (registry, ctx) = build_tool_context(&admin_url);
    let repair_tool = registry
        .get("repair_provider_endpoints")
        .expect("repair_provider_endpoints registered");

    // Dry-run first (default dry_run=true): must NOT mutate anything.
    let dry_out = repair_tool
        .call(
            &ctx,
            json!({
                "provider_id": pid,
                "models": ["gpt-4o", "gpt-6.2-sol"],
                "probe_formats": ["openai:chat", "openai:responses"]
            }),
        )
        .await
        .expect("dry run succeeds");
    assert_eq!(dry_out.data["plan"]["dry_run"], json!(true));
    assert_eq!(db.endpoint_create_calls.load(Ordering::SeqCst), 0);
    assert!(db.model_patch_calls.lock().unwrap().is_empty());

    // Execute repair (`dry_run=false`).
    let exec_out = repair_tool
        .call(
            &ctx,
            json!({
                "provider_id": pid,
                "models": ["gpt-4o", "gpt-6.2-sol"],
                "probe_formats": ["openai:chat", "openai:responses"],
                "dry_run": false,
                "verify": true
            }),
        )
        .await
        .expect("repair execution succeeds");

    // 1. Existing openai:chat endpoint fixed to append `/v1`.
    let ep_updates = db.endpoint_update_calls.lock().unwrap().clone();
    assert_eq!(ep_updates.len(), 1);
    assert_eq!(ep_updates[0].0, "ep-chat");
    assert_eq!(
        ep_updates[0].1["base_url"],
        json!(format!("{upstream_url}/v1"))
    );

    // 2. Missing openai:responses endpoint created.
    assert_eq!(db.endpoint_create_calls.load(Ordering::SeqCst), 1);

    // 3. Active key received merged `openai:responses` format while preserving `note`.
    let key_updates = db.key_update_calls.lock().unwrap().clone();
    assert_eq!(key_updates.len(), 1);
    let updated_formats = key_updates[0].1["api_formats"]
        .as_array()
        .expect("api_formats array");
    assert!(updated_formats.iter().any(|v| v == "openai:chat"));
    assert!(updated_formats.iter().any(|v| v == "openai:responses"));
    assert_eq!(key_updates[0].1["note"], json!("preserve-me"));

    // 4. `gpt-6.2-sol` model received exact `endpoint_bindings` (chat=false, responses=true).
    let model_patches = db.model_patch_calls.lock().unwrap().clone();
    assert_eq!(model_patches.len(), 1);
    assert_eq!(model_patches[0].1, "pm-sol");
    let bindings = model_patches[0].2["endpoint_bindings"]
        .as_array()
        .expect("endpoint_bindings array");
    let chat_binding = bindings
        .iter()
        .find(|b| b["endpoint_id"] == "ep-chat")
        .expect("chat binding");
    assert_eq!(chat_binding["is_active"], json!(false));
    let resp_binding = bindings
        .iter()
        .find(|b| b["endpoint_id"] != "ep-chat")
        .expect("responses binding");
    assert_eq!(resp_binding["is_active"], json!(true));

    // 5. Routing cache invalidated and per-format test-model ran.
    assert_eq!(db.cache_invalidations.load(Ordering::SeqCst), 1);
    let test_calls = db.test_model_calls.lock().unwrap().clone();
    assert_eq!(test_calls.len(), 2);
    assert!(test_calls.iter().all(|c| c["mode"] == "direct"));

    // Plaintext secret never appears in tool output.
    let raw_out = serde_json::to_string(&exec_out.data).unwrap();
    assert!(!raw_out.contains("sk-relay-591-secret-abcd"));

    upstream_handle.abort();
    admin_handle.abort();
}

// ============================================================================
// 5. onboard_provider: fixed template, >3 keys auto-pool, 500 read-back reconcile
// ============================================================================

#[tokio::test]
async fn onboard_provider_fixed_template_skips_manual_endpoints_and_rejects_raw_oauth_keys() {
    let db = MockAdminDb::default();
    let (admin_url, admin_handle) = spawn_router(build_mock_admin_server(db.clone())).await;
    let (registry, ctx) = build_tool_context(&admin_url);
    let onboard = registry
        .get("onboard_provider")
        .expect("onboard_provider registered");

    // Raw OAuth key attempt on fixed template must be rejected.
    let err = onboard
        .call(
            &ctx,
            json!({
                "name": "claude-code-bad",
                "provider_type": "claude_code",
                "keys": [{ "name": "k1", "api_key": "sk-raw", "auth_type": "oauth" }]
            }),
        )
        .await
        .expect_err("fixed template with raw oauth key must fail");
    assert!(matches!(err, aether_mcp::McpError::InvalidParams(_)));

    // Clean fixed template onboarding creates provider and NEVER manually POSTs endpoints.
    let out = onboard
        .call(
            &ctx,
            json!({
                "name": "claude-code-pool",
                "provider_type": "claude_code",
                "verify": false
            }),
        )
        .await
        .expect("fixed template onboard succeeds");

    assert_eq!(out.data["is_fixed_template"], json!(true));
    assert_eq!(db.endpoint_create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(db.cache_invalidations.load(Ordering::SeqCst), 1);

    admin_handle.abort();
}

#[tokio::test]
async fn onboard_provider_auto_enables_pool_over_3_keys_and_reconciles_500_auto_fetch() {
    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({ "data": [{ "id": "gpt-4o" }] })) }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{ "message": { "content": "hi" }, "finish_reason": "stop" }]
                }))
            }),
        );
    let (upstream_url, upstream_handle) = spawn_router(upstream).await;

    let db = MockAdminDb::default();
    *db.simulate_500_on_auto_fetch.lock().unwrap() = true;
    let (admin_url, admin_handle) = spawn_router(build_mock_admin_server(db.clone())).await;
    let (registry, ctx) = build_tool_context(&admin_url);
    let onboard = registry
        .get("onboard_provider")
        .expect("onboard_provider registered");

    // Pass 4 keys via keys_text (`name----key`) with `auto_fetch_models=true` (mock returns 500 after persisting!).
    let keys_text = "\
acc1----sk-pool-key-0001-aaaa
acc2----sk-pool-key-0002-bbbb
acc3----sk-pool-key-0003-cccc
acc4----sk-pool-key-0004-dddd
";

    let out = onboard
        .call(
            &ctx,
            json!({
                "name": "relay-multi-key",
                "base_url": format!("{upstream_url}/v1"),
                "keys_text": keys_text,
                "api_formats": ["openai:chat"],
                "auto_fetch_models": true,
                "verify": true
            }),
        )
        .await
        .expect("onboard succeeds");

    // Every key returned 500 on auto_fetch_models=true, was reconciled via read-back, and NEVER double-written!
    assert_eq!(db.key_create_calls.load(Ordering::SeqCst), 4);
    assert_eq!(out.data["keys_summary"]["created"], json!(4));
    assert_eq!(out.data["keys_summary"]["reconciled_after_500"], json!(4));
    assert_eq!(out.data["keys_summary"]["failed"], json!(0));

    // >3 active keys automatically triggered PATCH pool_advanced: {}.
    assert_eq!(out.data["auto_pool_enabled"], json!(true));
    let patches = db.provider_patch_calls.lock().unwrap().clone();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].1, json!({ "pool_advanced": {} }));

    // Default CF 524 timeout protection applied on created provider.
    let created_prov = db.providers.lock().unwrap()[0].clone();
    assert_eq!(created_prov["stream_first_byte_timeout"], json!(30.0));
    assert_eq!(created_prov["request_timeout"], json!(90.0));

    // Redaction: none of the 4 plaintext keys appear in tool output.
    let serialized = serde_json::to_string(&out.data).unwrap();
    for secret in [
        "sk-pool-key-0001-aaaa",
        "sk-pool-key-0002-bbbb",
        "sk-pool-key-0003-cccc",
        "sk-pool-key-0004-dddd",
    ] {
        assert!(!serialized.contains(secret));
    }

    upstream_handle.abort();
    admin_handle.abort();
}

// ============================================================================
// 6. upsert_provider_keys: plaintext dedup, RMW + mismatch filter, accounting, auto-pool
// ============================================================================

#[tokio::test]
async fn upsert_provider_keys_dedups_by_plaintext_filters_mismatch_formats_and_enables_pool() {
    let db = MockAdminDb::default();
    let pid = "prov-upsert".to_string();
    db.providers.lock().unwrap().push(json!({
        "id": pid,
        "name": "upsert-site",
        "provider_type": "custom",
    }));
    db.endpoints.lock().unwrap().insert(
        pid.clone(),
        vec![json!({
            "id": "ep-1",
            "provider_id": pid,
            "api_format": "openai:chat",
            "base_url": "https://example.com/v1",
            "is_active": true,
        })],
    );
    db.keys.lock().unwrap().insert(
        pid.clone(),
        vec![json!({
            "id": "key-existing",
            "name": "old-name",
            "api_formats": ["openai:chat"],
            "allow_auth_channel_mismatch_formats": ["openai:chat", "gemini:generate_content"],
            "rpm_limit": 60,
            "is_active": true,
        })],
    );
    db.revealed_secrets
        .lock()
        .unwrap()
        .insert("key-existing".into(), "sk-existing-secret-1111".into());

    let (admin_url, admin_handle) = spawn_router(build_mock_admin_server(db.clone())).await;
    let (registry, ctx) = build_tool_context(&admin_url);
    let upsert = registry
        .get("upsert_provider_keys")
        .expect("upsert_provider_keys registered");

    // Incoming batch of 5 keys:
    // - existing key with new note (different name, same plaintext -> RMW update!)
    // - exact duplicate of existing key in same batch -> dup_skipped
    // - 3 brand new keys -> created (total active becomes 4 -> auto-pool enabled!)
    let out = upsert
        .call(
            &ctx,
            json!({
                "provider_id": pid,
                "keys": [
                    {
                        "name": "renamed-key",
                        "api_key": "sk-existing-secret-1111",
                        "note": "updated-note"
                    },
                    {
                        "name": "dup-in-batch",
                        "api_key": "sk-existing-secret-1111"
                    },
                    { "name": "new-1", "api_key": "sk-new-secret-2222" },
                    { "name": "new-2", "api_key": "sk-new-secret-3333" },
                    { "name": "new-3", "api_key": "sk-new-secret-4444" }
                ]
            }),
        )
        .await
        .expect("upsert succeeds");

    let created = out.data["created"].as_u64().unwrap();
    let updated = out.data["updated"].as_u64().unwrap();
    let dup_skipped = out.data["dup_skipped"].as_u64().unwrap();
    let total = out.data["total"].as_u64().unwrap();
    assert_eq!(total, 5);
    assert_eq!(created, 3);
    assert_eq!(updated, 1);
    assert_eq!(dup_skipped, 1);
    assert_eq!(created + updated + dup_skipped, total);

    // Verify Read-Modify-Write preserved `rpm_limit=60` and filtered `allow_auth_channel_mismatch_formats`
    // to a subset of `api_formats` (`["openai:chat"]`, dropping `gemini:generate_content`).
    let key_updates = db.key_update_calls.lock().unwrap().clone();
    assert_eq!(key_updates.len(), 1);
    assert_eq!(key_updates[0].1["rpm_limit"], json!(60));
    assert_eq!(
        key_updates[0].1["allow_auth_channel_mismatch_formats"],
        json!(["openai:chat"])
    );

    // Active keys now 4 > 3 -> auto-enabled pool_advanced: {}.
    assert_eq!(out.data["auto_pool_enabled"], json!(true));
    assert_eq!(db.cache_invalidations.load(Ordering::SeqCst), 1);

    admin_handle.abort();
}

// ============================================================================
// 7. Antigravity OAuth: fetchAvailableModels outer keys + thinking retry + dual-model classifier
// ============================================================================

#[tokio::test]
async fn antigravity_fetch_models_reads_outer_keys_and_dual_model_classifier_works() {
    let thinking_retry_counter = Arc::new(AtomicUsize::new(0));
    let retry_ctr_clone = thinking_retry_counter.clone();

    let ag_mock = Router::new()
        .route(
            "/v1internal:fetchAvailableModels",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers
                        .get("x-client-name")
                        .and_then(|v| v.to_str().ok()),
                    Some("antigravity")
                );
                assert_eq!(body["project"], json!("proj-ag-1"));
                Json(json!({
                    "models": {
                        "claude-opus-4-6-thinking": {
                            "model": "MODEL_PLACEHOLDER_M26",
                            "disabled": false,
                            "quotaInfo": {
                                "remainingFraction": 0.75,
                                "resetTime": "2026-12-10T12:00:00Z"
                            }
                        },
                        "gemini-2.5-flash": {
                            "model": "MODEL_PLACEHOLDER_M10"
                        },
                        "legacy-model-disabled": {
                            "model": "MODEL_PLACEHOLDER_M99"
                        },
                        "flag-disabled-model": {
                            "model": "MODEL_PLACEHOLDER_M88",
                            "disabled": true
                        }
                    }
                }))
            }),
        )
        .route(
            "/v1internal:generateContent",
            post(move |Json(body): Json<Value>| {
                let ctr = retry_ctr_clone.clone();
                async move {
                    let model = body["model"].as_str().unwrap_or_default();
                    let gen_cfg = &body["request"]["generationConfig"];
                    // Never inject thinkingBudget: 0!
                    if let Some(budget) = gen_cfg
                        .get("thinkingConfig")
                        .and_then(|tc| tc.get("thinkingBudget"))
                        .and_then(Value::as_u64)
                    {
                        assert_ne!(budget, 0, "must never inject thinkingBudget: 0");
                    }

                    match model {
                        "thinking-empty-first" => {
                            let attempt = ctr.fetch_add(1, Ordering::SeqCst);
                            if attempt == 0 {
                                // First call has no thinkingBudget -> returns thought-only empty text.
                                assert!(gen_cfg.get("thinkingConfig").is_none());
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "response": {
                                            "candidates": [{
                                                "content": { "parts": [{ "thought": true, "text": "..." }] }
                                            }]
                                        }
                                    })),
                                )
                            } else {
                                // Second call retries with thinkingBudget: 128 -> returns text!
                                assert_eq!(
                                    gen_cfg["thinkingConfig"]["thinkingBudget"],
                                    json!(128)
                                );
                                (
                                    StatusCode::OK,
                                    Json(json!({
                                        "response": {
                                            "candidates": [{
                                                "content": { "parts": [{ "text": "hello" }] }
                                            }]
                                        }
                                    })),
                                )
                            }
                        }
                        "gemini-2.5-flash" => (
                            StatusCode::OK,
                            Json(json!({
                                "response": {
                                    "candidates": [{ "content": { "parts": [{ "text": "ok" }] } }]
                                }
                            })),
                        ),
                        "tos-model" => (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": { "message": "Account suspended due to Terms of Service violation" } })),
                        ),
                        "verify-model" => (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": { "message": "Please Verify your account before continuing" } })),
                        ),
                        "not-entitled-model" => (
                            StatusCode::NOT_FOUND,
                            Json(json!({ "error": { "message": "Requested model not found for entitlement" } })),
                        ),
                        _ => (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({ "error": { "message": "Quota exhausted. Resets in 1h 30m." } })),
                        ),
                    }
                }
            }),
        );

    let (ag_url, ag_handle) = spawn_router(ag_mock).await;
    let client = ProbeClient::new_no_proxy(ProbeConfig::default()).expect("probe client");

    // 1. fetchAvailableModels reads outer dict keys, ignores disabled & -disabled.
    let avail = fetch_available_models(&client, "ya29.test-token", "proj-ag-1", Some(&ag_url))
        .await
        .expect("fetchAvailableModels ok");
    assert_eq!(avail.http_status, 200);
    assert_eq!(
        avail.models,
        vec![
            "claude-opus-4-6-thinking".to_string(),
            "gemini-2.5-flash".to_string()
        ]
    );
    assert!(!avail.models.iter().any(|m| m.contains("MODEL_PLACEHOLDER")));
    assert_eq!(avail.ignored_disabled_models.len(), 2);
    assert_eq!(
        avail.quota_by_model["claude-opus-4-6-thinking"].remaining_fraction,
        Some(0.75)
    );

    // 2. Thinking model retry: 1st request omits thinkingBudget; 2nd retries with thinkingBudget: 128.
    let think_probe = probe_generate_content(
        &client,
        "ya29.test-token",
        "proj-ag-1",
        "thinking-empty-first",
        Some(&ag_url),
    )
    .await
    .expect("generate probe ok");
    assert_eq!(think_probe.http_status, 200);
    assert!(think_probe.retried_with_thinking_budget);
    assert_eq!(think_probe.text_preview.as_deref(), Some("hello"));

    // 3. Dual-model classifications: Healthy, ToS 403, Verify 403, Single-model 404.
    let liveness_ok = probe_generate_content(
        &client,
        "ya29.test-token",
        "proj-ag-1",
        "gemini-2.5-flash",
        Some(&ag_url),
    )
    .await
    .unwrap();
    let healthy = classify_antigravity_account(&think_probe, &liveness_ok);
    assert_eq!(healthy.status, AntigravityAccountStatus::Healthy);

    let tos_probe = probe_generate_content(
        &client,
        "ya29.test-token",
        "proj-ag-1",
        "tos-model",
        Some(&ag_url),
    )
    .await
    .unwrap();
    let tos_cls = classify_antigravity_account(&tos_probe, &tos_probe);
    assert_eq!(tos_cls.status, AntigravityAccountStatus::TosBanned);
    assert!(tos_cls.disable_account);

    let verify_probe = probe_generate_content(
        &client,
        "ya29.test-token",
        "proj-ag-1",
        "verify-model",
        Some(&ag_url),
    )
    .await
    .unwrap();
    let verify_cls = classify_antigravity_account(&verify_probe, &verify_probe);
    assert_eq!(verify_cls.status, AntigravityAccountStatus::VerifyRequired);
    assert!(verify_cls.disable_account);

    let not_entitled_probe = probe_generate_content(
        &client,
        "ya29.test-token",
        "proj-ag-1",
        "not-entitled-model",
        Some(&ag_url),
    )
    .await
    .unwrap();
    let not_entitled_cls = classify_antigravity_account(&not_entitled_probe, &liveness_ok);
    assert_eq!(
        not_entitled_cls.status,
        AntigravityAccountStatus::ModelNotEntitled
    );
    assert!(!not_entitled_cls.disable_account);
    assert!(not_entitled_cls.restrict_allowed_models);

    ag_handle.abort();
}

// ============================================================================
// 8. Official vendor free balance / tier queries (DeepSeek / Moonshot / OpenRouter)
// ============================================================================

#[tokio::test]
async fn official_vendor_free_balance_endpoints_and_profiles_work() {
    let vendor_mock = Router::new()
        .route(
            "/user/balance",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth.contains("empty") {
                    Json(json!({
                        "is_available": false,
                        "balance_infos": [{ "currency": "CNY", "total_balance": "0.00" }]
                    }))
                } else {
                    Json(json!({
                        "is_available": true,
                        "balance_infos": [{ "currency": "CNY", "total_balance": "25.50" }]
                    }))
                }
            }),
        )
        .route(
            "/v1/users/me/balance",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth.contains("zero") {
                    Json(json!({ "data": { "available_balance": 0.0 } }))
                } else {
                    Json(json!({ "data": { "available_balance": 18.2 } }))
                }
            }),
        )
        .route(
            "/api/v1/auth/key",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth.contains("free") {
                    Json(json!({ "data": { "is_free_tier": true, "limit_remaining": 0 } }))
                } else {
                    Json(json!({ "data": { "is_free_tier": false, "limit_remaining": 42.0 } }))
                }
            }),
        );

    let (mock_url, handle) = spawn_router(vendor_mock).await;
    let client = ProbeClient::new_no_proxy(ProbeConfig::default()).expect("probe client");

    // DeepSeek: available vs exhausted
    let ds_ok = query_official_vendor_balance(&client, "deepseek", "sk-ds-good", Some(&mock_url))
        .await
        .unwrap();
    assert_eq!(ds_ok.status, VendorBalanceStatus::Available);
    assert_eq!(ds_ok.has_credit, Some(true));
    assert_eq!(ds_ok.available_balance, Some(25.5));

    let ds_empty =
        query_official_vendor_balance(&client, "deepseek", "sk-ds-empty", Some(&mock_url))
            .await
            .unwrap();
    assert_eq!(ds_empty.status, VendorBalanceStatus::Exhausted);
    assert_eq!(ds_empty.has_credit, Some(false));

    // Moonshot: available vs zero
    let ms_ok = query_official_vendor_balance(&client, "moonshot", "sk-ms-good", Some(&mock_url))
        .await
        .unwrap();
    assert_eq!(ms_ok.status, VendorBalanceStatus::Available);
    assert_eq!(ms_ok.available_balance, Some(18.2));

    let ms_zero =
        query_official_vendor_balance(&client, "moonshot_global", "sk-ms-zero", Some(&mock_url))
            .await
            .unwrap();
    assert_eq!(ms_zero.status, VendorBalanceStatus::Exhausted);
    assert_eq!(ms_zero.has_credit, Some(false));

    // OpenRouter: Free vs Paid tier
    let or_free =
        query_official_vendor_balance(&client, "openrouter", "sk-or-free", Some(&mock_url))
            .await
            .unwrap();
    assert_eq!(or_free.status, VendorBalanceStatus::FreeTier);
    assert_eq!(or_free.is_free_tier, Some(true));

    let or_paid =
        query_official_vendor_balance(&client, "openrouter", "sk-or-paid", Some(&mock_url))
            .await
            .unwrap();
    assert_eq!(or_paid.status, VendorBalanceStatus::PaidTier);
    assert_eq!(or_paid.is_free_tier, Some(false));
    assert_eq!(or_paid.has_credit, Some(true));

    // Official vendor profiles separation checks.
    let kimi = detect_official_vendor_profile("https://api.kimi.com/coding/v1", None).unwrap();
    assert_eq!(kimi.vendor_id, "kimi_coding");
    assert!(kimi
        .endpoints
        .iter()
        .all(|e| e.base_url == "https://api.kimi.com/coding/v1"));

    let glm_paas =
        detect_official_vendor_profile("https://open.bigmodel.cn/api/paas/v4", None).unwrap();
    let glm_coding =
        detect_official_vendor_profile("https://open.bigmodel.cn/api/coding/paas/v4", None)
            .unwrap();
    assert_ne!(glm_paas.vendor_id, glm_coding.vendor_id);

    handle.abort();
}

#[tokio::test]
async fn probe_upstream_matrix_by_provider_id_and_preserves_existing_pool_advanced() {
    let upstream = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({ "data": [{ "id": "gpt-4o" }] })) }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{ "message": { "content": "ok" }, "finish_reason": "stop" }]
                }))
            }),
        );
    let (upstream_url, upstream_handle) = spawn_router(upstream).await;

    let db = MockAdminDb::default();
    let pid = "prov-existing".to_string();
    db.providers.lock().unwrap().push(json!({
        "id": pid,
        "name": "existing-pool-provider",
        "provider_type": "custom",
        "pool_advanced": { "strategy": "least_used" }
    }));
    db.endpoints.lock().unwrap().insert(
        pid.clone(),
        vec![json!({
            "id": "ep-chat",
            "provider_id": pid,
            "api_format": "openai:chat",
            "base_url": format!("{upstream_url}/v1"),
            "is_active": true,
        })],
    );
    db.keys.lock().unwrap().insert(
        pid.clone(),
        vec![
            json!({ "id": "k1", "name": "k1", "api_formats": ["openai:chat"], "is_active": true }),
            json!({ "id": "k2", "name": "k2", "api_formats": ["openai:chat"], "is_active": true }),
            json!({ "id": "k3", "name": "k3", "api_formats": ["openai:chat"], "is_active": true }),
        ],
    );
    {
        let mut secrets = db.revealed_secrets.lock().unwrap();
        secrets.insert("k1".into(), "sk-existing-secret-one-1111".into());
        secrets.insert("k2".into(), "sk-existing-secret-two-2222".into());
        secrets.insert("k3".into(), "sk-existing-secret-thr-3333".into());
    }

    let (admin_url, admin_handle) = spawn_router(build_mock_admin_server(db.clone())).await;
    let (registry, ctx) = build_tool_context(&admin_url);

    // 1. probe_upstream_matrix with provider_id reveals keys in memory and never outputs plaintext.
    let probe_tool = registry
        .get("probe_upstream_matrix")
        .expect("probe_upstream_matrix registered");
    let probe_out = probe_tool
        .call(
            &ctx,
            json!({
                "provider_id": pid,
                "probe_formats": ["openai:chat"]
            }),
        )
        .await
        .expect("probe by provider_id succeeds");
    assert_eq!(probe_out.data["keys"].as_array().unwrap().len(), 3);
    let probe_str = serde_json::to_string(&probe_out.data).unwrap();
    assert!(!probe_str.contains("sk-existing-secret-one-1111"));
    assert!(!probe_str.contains("sk-existing-secret-two-2222"));

    // 2. onboard_provider rejects duplicate name by default.
    let onboard = registry
        .get("onboard_provider")
        .expect("onboard_provider registered");
    let dup_err = onboard
        .call(
            &ctx,
            json!({
                "name": "existing-pool-provider",
                "allow_existing": false
            }),
        )
        .await
        .expect_err("duplicate provider name rejected");
    assert!(matches!(dup_err, aether_mcp::McpError::InvalidParams(_)));

    // 3. onboard_provider with allow_existing=true adds a 4th key and preserves existing pool_advanced object.
    let reuse_out = onboard
        .call(
            &ctx,
            json!({
                "name": "existing-pool-provider",
                "allow_existing": true,
                "auto_probe": false,
                "verify": false,
                "keys": [{ "name": "k4", "api_key": "sk-existing-secret-fou-4444" }]
            }),
        )
        .await
        .expect("onboard reuse succeeds");
    assert_eq!(reuse_out.data["auto_pool_enabled"], json!(false));
    assert!(
        db.provider_patch_calls.lock().unwrap().is_empty(),
        "existing pool_advanced object must not be overwritten"
    );

    upstream_handle.abort();
    admin_handle.abort();
}

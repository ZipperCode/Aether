use aether_mcp::admin_client::AdminClient;
use aether_mcp::{
    build_mcp_router, build_mcp_router_with_registry, register_all_tools, McpError,
    McpServerConfig, McpTool, ToolContext, ToolOutput, ToolRegistry,
};
use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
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

#[derive(Clone, Default)]
struct MockAdminState {
    expected_token: String,
    seen_device_ids: Arc<Mutex<Vec<String>>>,
    retry_counter: Arc<AtomicUsize>,
    batch_delete_chunks: Arc<Mutex<Vec<usize>>>,
    delete_poll_count: Arc<AtomicUsize>,
}

fn check_bearer(headers: &HeaderMap, expected: &str) -> Result<(), (StatusCode, Json<Value>)> {
    let Some(raw) = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": "missing authorization" })),
        ));
    };
    if raw == format!("Bearer {expected}") {
        Ok(())
    } else if raw == "Bearer forbidden-token" {
        Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "detail": "insufficient permissions" })),
        ))
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": "invalid token" })),
        ))
    }
}

fn build_mock_admin_router(state: MockAdminState) -> Router {
    Router::new()
        .route(
            "/api/admin/system/version",
            get(
                |State(st): State<MockAdminState>, headers: HeaderMap| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    if let Some(dev) = headers
                        .get("x-client-device-id")
                        .and_then(|v| v.to_str().ok())
                    {
                        st.seen_device_ids
                            .lock()
                            .expect("lock")
                            .push(dev.to_string());
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "version": "1.2.3-test",
                            "git_commit": "abc1234",
                            "runtime": "rust-gateway"
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/admin/providers/summary",
            get(
                |State(st): State<MockAdminState>,
                 headers: HeaderMap,
                 Query(params): Query<HashMap<String, String>>| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    let page = params
                        .get("page")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    match page {
                        1 => (
                            StatusCode::OK,
                            Json(json!({
                                "items": [
                                    { "id": "p1", "name": "Provider 1" },
                                    { "id": "p2", "name": "Provider 2" }
                                ],
                                "total": 3,
                                "page": 1,
                                "page_size": 2,
                                "total_pages": 2
                            })),
                        ),
                        2 => (
                            StatusCode::OK,
                            Json(json!({
                                "items": [
                                    { "id": "p3", "name": "Provider 3" }
                                ],
                                "total": 3,
                                "page": 2,
                                "page_size": 2,
                                "total_pages": 2
                            })),
                        ),
                        _ => (
                            StatusCode::OK,
                            Json(json!({ "items": [], "total": 3, "total_pages": 2 })),
                        ),
                    }
                },
            ),
        )
        .route(
            "/api/admin/endpoints/providers/p1/keys",
            get(
                |State(st): State<MockAdminState>, headers: HeaderMap| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    (
                        StatusCode::OK,
                        Json(json!([
                            { "id": "k1", "name": "Key 1" },
                            { "id": "k2", "name": "Key 2" }
                        ])),
                    )
                },
            ),
        )
        .route(
            "/api/admin/endpoints/keys/batch-delete",
            post(
                |State(st): State<MockAdminState>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    let ids = body
                        .get("ids")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let count = ids.len();
                    if count > 100 {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": "ids 最多 100 个" })),
                        );
                    }
                    st.batch_delete_chunks.lock().expect("lock").push(count);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "success_count": count,
                            "failed_count": 0,
                            "failed": []
                        })),
                    )
                },
            ),
        )
        .route(
            "/api/admin/providers/p-async",
            delete(
                |State(st): State<MockAdminState>, headers: HeaderMap| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({ "task_id": "del-task-1", "status": "running" })),
                    )
                },
            ),
        )
        .route(
            "/api/admin/providers/p-async/delete-task/del-task-1",
            get(
                |State(st): State<MockAdminState>, headers: HeaderMap| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    let seen = st.delete_poll_count.fetch_add(1, Ordering::SeqCst);
                    if seen == 0 {
                        (
                            StatusCode::OK,
                            Json(json!({ "task_id": "del-task-1", "status": "running" })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({ "task_id": "del-task-1", "status": "completed" })),
                        )
                    }
                },
            ),
        )
        .route(
            "/api/admin/flaky",
            get(
                |State(st): State<MockAdminState>, headers: HeaderMap| async move {
                    if let Err(err) = check_bearer(&headers, &st.expected_token) {
                        return err;
                    }
                    let attempt = st.retry_counter.fetch_add(1, Ordering::SeqCst);
                    if attempt < 2 {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            Json(json!({ "detail": "rate limited" })),
                        )
                    } else {
                        (StatusCode::OK, Json(json!({ "ok": true, "attempt": attempt })))
                    }
                },
            ),
        )
        .with_state(state)
}

struct FailingTool;

#[async_trait]
impl McpTool for FailingTool {
    fn name(&self) -> &'static str {
        "failing_tool"
    }

    fn description(&self) -> &'static str {
        "Returns a parameter validation error for testing."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn call(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, McpError> {
        Err(McpError::InvalidParams(
            "missing required field `id`".into(),
        ))
    }
}

#[tokio::test]
async fn mcp_rejects_missing_and_invalid_bearer_before_tool_enumeration() {
    let admin_state = MockAdminState {
        expected_token: "ae-valid-token".to_string(),
        ..Default::default()
    };
    let (admin_url, admin_handle) = spawn_router(build_mock_admin_router(admin_state)).await;
    let mcp_router = build_mcp_router(McpServerConfig::new(&admin_url));
    let (mcp_url, mcp_handle) = spawn_router(mcp_router).await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Missing Bearer -> 401 on POST, GET, DELETE
    let post_no_auth = client
        .post(format!("{mcp_url}/mcp"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_no_auth.status(), StatusCode::UNAUTHORIZED);

    let get_no_auth = client
        .get(format!("{mcp_url}/api/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_no_auth.status(), StatusCode::UNAUTHORIZED);

    let del_no_auth = client
        .delete(format!("{mcp_url}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_no_auth.status(), StatusCode::UNAUTHORIZED);

    // Invalid Bearer -> 401 before tools/list
    let post_bad_auth = client
        .post(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-wrong-token")
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_bad_auth.status(), StatusCode::UNAUTHORIZED);

    // Forbidden Bearer -> 403 before tools/list
    let post_forbidden = client
        .post(format!("{mcp_url}/api/mcp"))
        .bearer_auth("forbidden-token")
        .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_forbidden.status(), StatusCode::FORBIDDEN);

    mcp_handle.abort();
    admin_handle.abort();
}

#[tokio::test]
async fn mcp_protocol_lifecycle_and_server_info_tool_work_on_both_mounts() {
    let admin_state = MockAdminState {
        expected_token: "ae-valid-token".to_string(),
        ..Default::default()
    };
    let seen_device_ids = Arc::clone(&admin_state.seen_device_ids);
    let (admin_url, admin_handle) = spawn_router(build_mock_admin_router(admin_state)).await;

    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    registry.register(FailingTool);
    let mcp_router = build_mcp_router_with_registry(McpServerConfig::new(&admin_url), registry);
    let (mcp_url, mcp_handle) = spawn_router(mcp_router).await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. initialize (2024-11-05 negotiation + Mcp-Session-Id)
    let init_resp = client
        .post(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("Mcp-Session-Id header must be present")
        .to_string();
    let init_body: Value = init_resp.json().await.unwrap();
    assert_eq!(init_body["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init_body["result"]["serverInfo"]["name"], "aether-mcp");

    // 2. notifications/initialized -> 202 Accepted
    let notif_resp = client
        .post(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .header("mcp-session-id", &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

    // 3. ping -> {}
    let ping_resp = client
        .post(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ping_resp.status(), StatusCode::OK);
    let ping_body: Value = ping_resp.json().await.unwrap();
    assert_eq!(ping_body["result"], json!({}));

    // 4. tools/list
    let list_resp = client
        .post(format!("{mcp_url}/api/mcp"))
        .bearer_auth("ae-valid-token")
        .json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_body: Value = list_resp.json().await.unwrap();
    let tools = list_body["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "server_info"));

    // 5. tools/call -> server_info with X-Client-Device-Id forwarding
    let call_resp = client
        .post(format!("{mcp_url}/api/mcp"))
        .bearer_auth("ae-valid-token")
        .header("x-client-device-id", "device-ops-42")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "server_info", "arguments": {} }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(call_resp.status(), StatusCode::OK);
    let call_body: Value = call_resp.json().await.unwrap();
    assert_eq!(call_body["result"]["isError"], false);
    assert_eq!(
        call_body["result"]["structuredContent"]["aether"]["version"],
        "1.2.3-test"
    );
    assert!(seen_device_ids
        .lock()
        .unwrap()
        .iter()
        .any(|d| d == "device-ops-42"));

    // 6. tools/call -> tool error returns HTTP 200 with isError: true
    let err_resp = client
        .post(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "failing_tool", "arguments": {} }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(err_resp.status(), StatusCode::OK);
    let err_body: Value = err_resp.json().await.unwrap();
    assert_eq!(err_body["result"]["isError"], true);
    assert!(err_body["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("missing required field `id`"));

    // 7. GET -> 405 Method Not Allowed, DELETE -> 200 OK
    let get_resp = client
        .get(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::METHOD_NOT_ALLOWED);

    let del_resp = client
        .delete(format!("{mcp_url}/mcp"))
        .bearer_auth("ae-valid-token")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    mcp_handle.abort();
    admin_handle.abort();
}

#[tokio::test]
async fn admin_client_handles_pagination_chunking_429_backoff_and_task_polling() {
    let admin_state = MockAdminState {
        expected_token: "ae-valid-token".to_string(),
        ..Default::default()
    };
    let batch_chunks = Arc::clone(&admin_state.batch_delete_chunks);
    let (admin_url, admin_handle) = spawn_router(build_mock_admin_router(admin_state)).await;

    let client = AdminClient::new(&admin_url, "ae-valid-token", None)
        .with_retry_policy(3, Duration::from_millis(10));

    // Pagination aggregation across 2 pages
    let providers = client.list_providers_summary().await.unwrap();
    assert_eq!(providers.len(), 3);
    assert_eq!(providers[2]["id"], "p3");

    // Bare array response compatibility
    let keys = client.list_provider_keys("p1").await.unwrap();
    assert_eq!(keys.len(), 2);

    // <= 100 chunking on batch_delete_keys (250 -> 100, 100, 50)
    let ids: Vec<String> = (0..250).map(|i| format!("key-{i}")).collect();
    let del_res = client.batch_delete_keys(&ids).await.unwrap();
    assert_eq!(del_res["success_count"], 250);
    assert_eq!(del_res["chunks"], 3);
    assert_eq!(*batch_chunks.lock().unwrap(), vec![100, 100, 50]);

    // 429 retry backoff succeeds on 3rd attempt
    let flaky = client.get_json("/api/admin/flaky").await.unwrap();
    assert_eq!(flaky["ok"], true);
    assert_eq!(flaky["attempt"], 2);

    // delete_provider polls delete-task until completed
    let deleted = client.delete_provider("p-async").await.unwrap();
    assert_eq!(deleted["status"], "completed");

    admin_handle.abort();
}

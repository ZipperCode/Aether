use crate::admin_client::{build_loopback_http_client, AdminClient};
use crate::error::{JsonRpcErrorCode, McpError};
use crate::protocol::{dispatch_jsonrpc, DispatchOutcome, JsonRpcRequest, JsonRpcResponse};
use crate::tools::{register_all_tools, ToolContext, ToolRegistry};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

pub const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";
pub const CLIENT_DEVICE_ID_HEADER: &str = "x-client-device-id";
pub const DEFAULT_BACKUP_DIR: &str = "/tmp/aether-mcp-backups";
pub const DEFAULT_ADMIN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub admin_base_url: String,
    pub backup_dir: Option<PathBuf>,
    pub default_upstream_proxy: Option<String>,
    pub request_timeout: Duration,
}

impl McpServerConfig {
    pub fn new(admin_base_url: impl Into<String>) -> Self {
        Self {
            admin_base_url: admin_base_url
                .into()
                .trim()
                .trim_end_matches('/')
                .to_string(),
            backup_dir: Some(PathBuf::from(DEFAULT_BACKUP_DIR)),
            default_upstream_proxy: None,
            request_timeout: DEFAULT_ADMIN_REQUEST_TIMEOUT,
        }
    }

    pub fn from_env(default_admin_base_url: impl Into<String>) -> Self {
        let admin_base_url = std::env::var("AETHER_MCP_ADMIN_BASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_admin_base_url.into());

        let backup_dir = std::env::var("AETHER_MCP_BACKUP_DIR")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(DEFAULT_BACKUP_DIR)));

        let default_upstream_proxy = std::env::var("AETHER_MCP_UPSTREAM_PROXY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Self {
            admin_base_url: admin_base_url.trim().trim_end_matches('/').to_string(),
            backup_dir,
            default_upstream_proxy,
            request_timeout: DEFAULT_ADMIN_REQUEST_TIMEOUT,
        }
    }
}

#[derive(Clone)]
struct McpRouterState {
    config: Arc<McpServerConfig>,
    registry: Arc<ToolRegistry>,
    http: reqwest::Client,
}

pub fn build_mcp_router(config: McpServerConfig) -> Router {
    let mut registry = ToolRegistry::new();
    register_all_tools(&mut registry);
    build_mcp_router_with_registry(config, registry)
}

pub fn build_mcp_router_with_registry(config: McpServerConfig, registry: ToolRegistry) -> Router {
    let http = build_loopback_http_client(config.request_timeout);
    let state = McpRouterState {
        config: Arc::new(config),
        registry: Arc::new(registry),
        http,
    };
    let handler = post(handle_mcp_post)
        .get(handle_mcp_get)
        .delete(handle_mcp_delete);

    Router::new()
        .route("/mcp", handler.clone())
        .route("/api/mcp", handler)
        .with_state(state)
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(http::header::AUTHORIZATION)?.to_str().ok()?;
    let trimmed = raw.trim();
    let (scheme, token) = trimmed.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn extract_client_device_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get(CLIENT_DEVICE_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn extract_session_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn unauthorized_response(detail: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthorized",
            "detail": detail,
        })),
    )
        .into_response()
}

fn forbidden_response(detail: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "forbidden",
            "detail": detail,
        })),
    )
        .into_response()
}

async fn handle_mcp_post(
    State(state): State<McpRouterState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(token) = extract_bearer_token(&headers) else {
        return unauthorized_response("Missing or invalid Authorization: Bearer <token> header");
    };
    let client_device_id = extract_client_device_id(&headers);
    let incoming_session_id = extract_session_id(&headers);

    let admin = AdminClient::with_shared_client(
        state.config.admin_base_url.clone(),
        token,
        client_device_id,
        state.http.clone(),
    );

    if let Err(err) = admin.verify_admin_access().await {
        return match err {
            McpError::Unauthorized(msg) => unauthorized_response(&msg),
            McpError::Forbidden(msg) => forbidden_response(&msg),
            McpError::UpstreamHttp {
                status: 401, body, ..
            } => unauthorized_response(&body),
            McpError::UpstreamHttp {
                status: 403, body, ..
            } => forbidden_response(&body),
            other => {
                warn!(error = %other, "mcp admin access verification failed");
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({
                        "error": "admin_verification_failed",
                        "detail": other.to_string(),
                    })),
                )
                    .into_response()
            }
        };
    }

    let request: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            let rpc_err = JsonRpcResponse::err(
                serde_json::Value::Null,
                JsonRpcErrorCode::ParseError,
                format!("parse error: {err}"),
            );
            return (StatusCode::BAD_REQUEST, Json(rpc_err)).into_response();
        }
    };

    let ctx = ToolContext {
        admin,
        backup_dir: state.config.backup_dir.clone(),
        default_upstream_proxy: state.config.default_upstream_proxy.clone(),
        registered_tools_count: state.registry.len(),
    };

    match dispatch_jsonrpc(request, &state.registry, &ctx).await {
        DispatchOutcome::Accepted => {
            let mut resp = StatusCode::ACCEPTED.into_response();
            if let Some(session_id) = incoming_session_id {
                if let Ok(header_val) = HeaderValue::from_str(&session_id) {
                    resp.headers_mut().insert(MCP_SESSION_ID_HEADER, header_val);
                }
            }
            resp
        }
        DispatchOutcome::Response {
            response,
            new_session_id,
        } => {
            let mut resp = (StatusCode::OK, Json(response)).into_response();
            if let Some(session_id) = new_session_id.or(incoming_session_id) {
                if let Ok(header_val) = HeaderValue::from_str(&session_id) {
                    resp.headers_mut().insert(MCP_SESSION_ID_HEADER, header_val);
                }
            }
            resp
        }
    }
}

async fn handle_mcp_get(headers: HeaderMap) -> Response {
    if extract_bearer_token(&headers).is_none() {
        return unauthorized_response("Missing or invalid Authorization: Bearer <token> header");
    }
    let mut resp = (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({
            "error": "method_not_allowed",
            "detail": "Streamable HTTP server does not expose an unsolicited GET SSE stream; send JSON-RPC requests via POST.",
        })),
    )
        .into_response();
    resp.headers_mut().insert(
        http::header::ALLOW,
        HeaderValue::from_static("POST, DELETE"),
    );
    resp
}

async fn handle_mcp_delete(headers: HeaderMap) -> Response {
    if extract_bearer_token(&headers).is_none() {
        return unauthorized_response("Missing or invalid Authorization: Bearer <token> header");
    }
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "session_closed": true,
        })),
    )
        .into_response()
}

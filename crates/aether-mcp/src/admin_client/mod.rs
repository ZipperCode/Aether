pub mod models;
pub mod oauth;
pub mod observability;
pub mod pool;
pub mod providers;
pub mod routing;

use crate::error::McpError;
use crate::transport::CLIENT_DEVICE_ID_HEADER;
use http::Method;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use std::time::{Duration, Instant};

pub const DEFAULT_ADMIN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_BASE_BACKOFF: Duration = Duration::from_millis(200);
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(300);
pub const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn build_loopback_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .user_agent(format!("aether-mcp/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("loopback reqwest client should build")
}

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub(crate) fn encode_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string()
}

#[derive(Debug, Clone)]
pub struct AdminClient {
    base_url: String,
    bearer_token: String,
    client_device_id: Option<String>,
    http: reqwest::Client,
    max_retries: usize,
    base_backoff: Duration,
}

impl AdminClient {
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        client_device_id: Option<String>,
    ) -> Self {
        Self::with_shared_client(
            base_url,
            bearer_token,
            client_device_id,
            build_loopback_http_client(DEFAULT_ADMIN_TIMEOUT),
        )
    }

    pub fn with_shared_client(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
        client_device_id: Option<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            base_url: base_url.into().trim().trim_end_matches('/').to_string(),
            bearer_token: bearer_token.into().trim().to_string(),
            client_device_id: client_device_id
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            http,
            max_retries: DEFAULT_MAX_RETRIES,
            base_backoff: DEFAULT_BASE_BACKOFF,
        }
    }

    pub fn with_retry_policy(mut self, max_retries: usize, base_backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.base_backoff = base_backoff;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn verify_admin_access(&self) -> Result<Value, McpError> {
        self.get_json("/api/admin/system/version").await
    }

    pub async fn get_json(&self, path: &str) -> Result<Value, McpError> {
        self.request_json(Method::GET, path, &[], None).await
    }

    pub async fn get_json_query(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, McpError> {
        self.request_json(Method::GET, path, query, None).await
    }

    pub async fn post_json(&self, path: &str, body: Option<Value>) -> Result<Value, McpError> {
        self.request_json(Method::POST, path, &[], body).await
    }

    pub async fn put_json(&self, path: &str, body: Option<Value>) -> Result<Value, McpError> {
        self.request_json(Method::PUT, path, &[], body).await
    }

    pub async fn patch_json(&self, path: &str, body: Option<Value>) -> Result<Value, McpError> {
        self.request_json(Method::PATCH, path, &[], body).await
    }

    pub async fn delete_json(&self, path: &str) -> Result<Value, McpError> {
        self.request_json(Method::DELETE, path, &[], None).await
    }

    pub async fn request_json(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value, McpError> {
        let normalized_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let url = format!("{}{}", self.base_url, normalized_path);

        let mut attempt = 0usize;
        loop {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&self.bearer_token)
                .header(http::header::ACCEPT, "application/json");
            if let Some(device_id) = &self.client_device_id {
                req = req.header(CLIENT_DEVICE_ID_HEADER, device_id);
            }
            if !query.is_empty() {
                req = req.query(query);
            }
            if let Some(json_body) = &body {
                req = req.json(json_body);
            }

            let response = match req.send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt < self.max_retries && (err.is_timeout() || err.is_connect()) {
                        let delay = self.backoff_delay(attempt, None);
                        attempt += 1;
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    if err.is_timeout() {
                        return Err(McpError::Timeout(format!(
                            "{method} {normalized_path}: {err}"
                        )));
                    }
                    return Err(McpError::Transport(format!(
                        "{method} {normalized_path}: {err}"
                    )));
                }
            };

            let status = response.status();
            let retry_after = response
                .headers()
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let raw_body = response.text().await.unwrap_or_default();

            let retryable = matches!(status.as_u16(), 429 | 502 | 503 | 504);
            if retryable && attempt < self.max_retries {
                let delay = self.backoff_delay(attempt, retry_after);
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }

            if status.is_success() {
                let trimmed = raw_body.trim();
                if trimmed.is_empty() {
                    return Ok(Value::Null);
                }
                return serde_json::from_str::<Value>(trimmed).map_err(|err| {
                    McpError::Transport(format!(
                        "invalid JSON from {method} {normalized_path}: {err}"
                    ))
                });
            }

            let detail = extract_error_detail(&raw_body);
            return Err(match status.as_u16() {
                401 => McpError::Unauthorized(detail),
                403 => McpError::Forbidden(detail),
                404 => McpError::NotFound(detail),
                code => McpError::UpstreamHttp {
                    status: code,
                    method: method.to_string(),
                    path: normalized_path,
                    body: detail,
                },
            });
        }
    }

    pub async fn collect_paginated(
        &self,
        path: &str,
        extra_query: &[(&str, String)],
        item_keys: &[&str],
        page_size: usize,
    ) -> Result<Vec<Value>, McpError> {
        let page_size = page_size.max(1);
        let mut page = 1usize;
        let mut all_items = Vec::new();

        loop {
            let mut query = Vec::with_capacity(extra_query.len() + 2);
            query.extend(extra_query.iter().cloned());
            query.push(("page", page.to_string()));
            query.push(("page_size", page_size.to_string()));

            let payload = self.get_json_query(path, &query).await?;
            match payload {
                Value::Array(items) => {
                    let count = items.len();
                    all_items.extend(items);
                    if count < page_size {
                        break;
                    }
                    page += 1;
                }
                Value::Object(mut map) => {
                    let total = map
                        .get("total")
                        .or_else(|| map.get("total_count"))
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let total_pages = map
                        .get("total_pages")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let has_more = map.get("has_more").and_then(Value::as_bool);

                    let mut found_items: Option<Vec<Value>> = None;
                    for key in item_keys {
                        if let Some(Value::Array(items)) = map.remove(*key) {
                            found_items = Some(items);
                            break;
                        }
                    }
                    let items = found_items.unwrap_or_default();
                    let count = items.len();
                    all_items.extend(items);

                    if count == 0 {
                        break;
                    }
                    if let Some(false) = has_more {
                        break;
                    }
                    if let Some(tp) = total_pages {
                        if page >= tp {
                            break;
                        }
                    } else if let Some(t) = total {
                        if all_items.len() >= t {
                            break;
                        }
                    } else if count < page_size {
                        break;
                    }
                    page += 1;
                }
                _ => break,
            }
        }

        Ok(all_items)
    }

    pub async fn poll_async_task(
        &self,
        status_path: &str,
        poll_interval: Duration,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let deadline = Instant::now() + timeout;
        loop {
            let payload = self.get_json(status_path).await?;
            if is_terminal_task_payload(&payload) {
                return Ok(payload);
            }
            if Instant::now() >= deadline {
                return Err(McpError::Timeout(format!(
                    "async task timed out while polling {status_path}"
                )));
            }
            tokio::time::sleep(poll_interval).await;
        }
    }

    fn backoff_delay(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        let shift = attempt.min(6) as u32;
        let exp = self.base_backoff.saturating_mul(1u32 << shift);
        match retry_after {
            Some(ra) => ra.min(Duration::from_secs(10)).max(exp),
            None => exp.min(Duration::from_secs(10)),
        }
    }
}

fn extract_error_detail(raw_body: &str) -> String {
    let trimmed = raw_body.trim();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        for key in ["detail", "message", "error"] {
            if let Some(Value::String(text)) = map.get(key) {
                if !text.trim().is_empty() {
                    return text.trim().to_string();
                }
            }
        }
    }
    if trimmed.chars().count() > 512 {
        let prefix: String = trimmed.chars().take(512).collect();
        format!("{prefix}...")
    } else {
        trimmed.to_string()
    }
}

fn is_terminal_task_payload(payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return true;
    };
    if obj.get("done").and_then(Value::as_bool) == Some(true)
        || obj.get("completed").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(status) = obj.get("status").and_then(Value::as_str) {
        return matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "completed"
                | "succeeded"
                | "success"
                | "done"
                | "failed"
                | "error"
                | "cancelled"
                | "canceled"
        );
    }
    false
}

use crate::error::JsonRpcErrorCode;
use crate::tools::{ToolContext, ToolRegistry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SERVER_NAME: &str = "aether-mcp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: JsonRpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code: code.code(),
                message: message.into(),
                data: None,
            }),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    #[serde(default)]
    protocol_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDescriptor {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCallContent {
    #[serde(rename = "type")]
    pub content_type: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    pub content: Vec<ToolCallContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    pub is_error: bool,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum DispatchOutcome {
    Accepted,
    Response {
        response: JsonRpcResponse,
        new_session_id: Option<String>,
    },
}

pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(version) = requested.map(str::trim) {
        if let Some(matched) = SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .copied()
            .find(|supported| *supported == version)
        {
            return matched;
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

pub async fn dispatch_jsonrpc(
    req: JsonRpcRequest,
    registry: &ToolRegistry,
    ctx: &ToolContext,
) -> DispatchOutcome {
    if req.jsonrpc != "2.0" {
        return DispatchOutcome::Response {
            response: JsonRpcResponse::err(
                req.id.unwrap_or(Value::Null),
                JsonRpcErrorCode::InvalidRequest,
                "jsonrpc field must be \"2.0\"",
            ),
            new_session_id: None,
        };
    }

    if req.method == "notifications/initialized"
        || (req.id.is_none() && req.method.starts_with("notifications/"))
    {
        return DispatchOutcome::Accepted;
    }

    let id = req.id.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => {
            let requested = req
                .params
                .and_then(|p| serde_json::from_value::<InitializeParams>(p).ok())
                .and_then(|p| p.protocol_version);
            let protocol_version = negotiate_protocol_version(requested.as_deref());
            let session_id = Uuid::new_v4().to_string();
            let result = json!({
                "protocolVersion": protocol_version,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            });
            DispatchOutcome::Response {
                response: JsonRpcResponse::ok(id, result),
                new_session_id: Some(session_id),
            }
        }
        "ping" => DispatchOutcome::Response {
            response: JsonRpcResponse::ok(id, json!({})),
            new_session_id: None,
        },
        "tools/list" => {
            let tools: Vec<ToolDescriptor> = registry
                .list()
                .into_iter()
                .map(|tool| ToolDescriptor {
                    name: tool.name(),
                    description: tool.description(),
                    input_schema: tool.input_schema(),
                })
                .collect();
            DispatchOutcome::Response {
                response: JsonRpcResponse::ok(id, json!({ "tools": tools })),
                new_session_id: None,
            }
        }
        "tools/call" => {
            let params_val = req.params.unwrap_or(Value::Null);
            let params: ToolCallParams = match serde_json::from_value(params_val) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let result = ToolCallResult {
                        content: vec![ToolCallContent {
                            content_type: "text",
                            text: format!("invalid tools/call params: {err}"),
                        }],
                        structured_content: None,
                        is_error: true,
                    };
                    return DispatchOutcome::Response {
                        response: JsonRpcResponse::ok(
                            id,
                            serde_json::to_value(result)
                                .unwrap_or_else(|_| json!({"isError": true})),
                        ),
                        new_session_id: None,
                    };
                }
            };

            let Some(tool) = registry.get(&params.name) else {
                let result = ToolCallResult {
                    content: vec![ToolCallContent {
                        content_type: "text",
                        text: format!("unknown tool: {}", params.name),
                    }],
                    structured_content: None,
                    is_error: true,
                };
                return DispatchOutcome::Response {
                    response: JsonRpcResponse::ok(
                        id,
                        serde_json::to_value(result).unwrap_or_else(|_| json!({"isError": true})),
                    ),
                    new_session_id: None,
                };
            };

            let args = match params.arguments {
                Some(Value::Null) | None => json!({}),
                Some(other) => other,
            };

            let call_result = match tool.call(ctx, args).await {
                Ok(output) => {
                    let pretty = serde_json::to_string_pretty(&output.data)
                        .unwrap_or_else(|_| output.data.to_string());
                    let text = match output.summary {
                        Some(summary) if !summary.trim().is_empty() => {
                            format!("{summary}\n\n{pretty}")
                        }
                        _ => pretty,
                    };
                    ToolCallResult {
                        content: vec![ToolCallContent {
                            content_type: "text",
                            text,
                        }],
                        structured_content: Some(output.data),
                        is_error: output.is_error,
                    }
                }
                Err(err) => ToolCallResult {
                    content: vec![ToolCallContent {
                        content_type: "text",
                        text: err.to_string(),
                    }],
                    structured_content: None,
                    is_error: true,
                },
            };

            DispatchOutcome::Response {
                response: JsonRpcResponse::ok(
                    id,
                    serde_json::to_value(call_result).unwrap_or_else(|_| json!({"isError": true})),
                ),
                new_session_id: None,
            }
        }
        other => DispatchOutcome::Response {
            response: JsonRpcResponse::err(
                id,
                JsonRpcErrorCode::MethodNotFound,
                format!("method not found: {other}"),
            ),
            new_session_id: None,
        },
    }
}

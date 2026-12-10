use crate::error::McpError;
use crate::redact::{mask_secret, redact_json_secrets, sha256_prefix12};
use crate::tools::{McpTool, ToolContext, ToolRegistry};
use crate::types::{DryRunPlan, PlannedAction, ToolOutput, VerifyEvidence};
use async_trait::async_trait;
use serde_json::{json, Map, Value};

const ALLOWED_SYSTEM_CONFIG_KEYS: &[&str] = &[
    "model_directives.suffixes",
    "model_directives",
    "request_record_level",
    "enable_usage_tracking",
    "default_provider",
    "default_model",
    "password_policy_level",
    "system_proxy_node_id",
    "external_models_proxy_node_id",
    "log_retention_days",
    "usage_retention_days",
    "usage_http_capture_enabled",
    "usage_http_capture_max_body_bytes",
    "provider_health_check_interval_secs",
];

pub struct ManageProxyNodesTool;

#[async_trait]
impl McpTool for ManageProxyNodesTool {
    fn name(&self) -> &'static str {
        "manage_proxy_nodes"
    }

    fn description(&self) -> &'static str {
        "Manage manual/registered proxy nodes (list, get, create_manual, update, delete, test) and safely bind/unbind them to providers, endpoints, or keys with read-back verification."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "list",
                        "get",
                        "create_manual",
                        "update",
                        "delete",
                        "test",
                        "bind_to_provider",
                        "bind_to_endpoint",
                        "bind_to_key"
                    ],
                    "description": "Operation to perform."
                },
                "node_id": {
                    "type": "string",
                    "description": "Proxy node ID (for get, update, delete, test, or bind_* as alias for proxy_node_id)."
                },
                "proxy_node_id": {
                    "type": "string",
                    "description": "Proxy node ID to bind (for bind_to_provider, bind_to_endpoint, bind_to_key)."
                },
                "clear": {
                    "type": "boolean",
                    "description": "When true on bind_* actions, unbinds proxy (sets proxy=null)."
                },
                "verify_before_bind": {
                    "type": "boolean",
                    "description": "When true on bind_* actions, tests the proxy node before binding and aborts if unreachable."
                },
                "name": { "type": "string" },
                "proxy_url": { "type": "string" },
                "username": { "type": "string" },
                "password": { "type": "string" },
                "region": { "type": "string" },
                "target_url": {
                    "type": "string",
                    "description": "Optional test URL for action=test or verify_before_bind."
                },
                "provider_id": {
                    "type": "string",
                    "description": "Target provider ID (required for bind_to_provider; optional for bind_to_key read-back)."
                },
                "endpoint_id": {
                    "type": "string",
                    "description": "Target endpoint ID (required for bind_to_endpoint)."
                },
                "key_id": {
                    "type": "string",
                    "description": "Target provider key ID (required for bind_to_key)."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Optional preview mode for delete/bind actions."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        match action.as_str() {
            "list" => {
                let nodes = ctx.admin.list_proxy_nodes().await?;
                let redacted: Vec<Value> = nodes.iter().map(redact_json_secrets).collect();
                Ok(ToolOutput::ok_with_summary(
                    format!("Listed {} proxy node(s)", redacted.len()),
                    json!({
                        "action": "list",
                        "count": redacted.len(),
                        "nodes": redacted,
                    }),
                ))
            }
            "get" => {
                let node_id = require_str(&args, "node_id")?;
                let node = ctx.admin.get_proxy_node(&node_id).await?;
                Ok(ToolOutput::ok(json!({
                    "action": "get",
                    "node": redact_json_secrets(&node),
                })))
            }
            "create_manual" => {
                let name = require_str(&args, "name")?;
                let proxy_url = require_str(&args, "proxy_url")?;
                let mut body = Map::new();
                body.insert("name".to_string(), json!(name));
                body.insert("proxy_url".to_string(), json!(proxy_url));
                copy_opt_str(&args, &mut body, "username");
                copy_opt_str(&args, &mut body, "password");
                copy_opt_str(&args, &mut body, "region");
                let created = ctx
                    .admin
                    .create_manual_proxy_node(Value::Object(body))
                    .await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Created manual proxy node `{name}`"),
                    json!({
                        "action": "create_manual",
                        "node": redact_json_secrets(&created),
                    }),
                ))
            }
            "update" => {
                let node_id = require_str(&args, "node_id")?;
                let mut body = Map::new();
                copy_opt_str(&args, &mut body, "name");
                copy_opt_str(&args, &mut body, "proxy_url");
                copy_opt_str(&args, &mut body, "username");
                copy_opt_str(&args, &mut body, "password");
                copy_opt_str(&args, &mut body, "region");
                if body.is_empty() {
                    return Err(McpError::InvalidParams(
                        "update requires at least one of name, proxy_url, username, password, region"
                            .to_string(),
                    ));
                }
                let updated = ctx
                    .admin
                    .update_manual_proxy_node(&node_id, Value::Object(body))
                    .await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Updated proxy node `{node_id}`"),
                    json!({
                        "action": "update",
                        "node": redact_json_secrets(&updated),
                    }),
                ))
            }
            "delete" => {
                let node_id = require_str(&args, "node_id")?;
                if opt_bool(&args, "dry_run").unwrap_or(false) {
                    let plan = DryRunPlan::new(
                        format!("Dry run: delete proxy node `{node_id}`"),
                        vec![PlannedAction {
                            action: "delete_proxy_node".to_string(),
                            target: node_id.clone(),
                            method: Some("DELETE".to_string()),
                            path: Some(format!("/api/admin/proxy-nodes/{node_id}")),
                            details: None,
                            reversible: false,
                        }],
                    );
                    return ToolOutput::from_serializable(&plan);
                }
                let resp = ctx.admin.delete_proxy_node(&node_id).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Deleted proxy node `{node_id}`"),
                    json!({
                        "action": "delete",
                        "node_id": node_id,
                        "result": redact_json_secrets(&resp),
                    }),
                ))
            }
            "test" => {
                let target_url = opt_str(&args, "target_url");
                if let Some(node_id) = opt_str(&args, "node_id") {
                    let test_body = target_url.map(|u| json!({ "target_url": u }));
                    let resp = ctx.admin.test_proxy_node(&node_id, test_body).await?;
                    Ok(ToolOutput::ok(json!({
                        "action": "test",
                        "node_id": node_id,
                        "result": redact_json_secrets(&resp),
                    })))
                } else if let Some(proxy_url) = opt_str(&args, "proxy_url") {
                    let mut body = json!({ "proxy_url": proxy_url });
                    if let Some(u) = target_url {
                        body["target_url"] = json!(u);
                    }
                    let resp = ctx.admin.test_proxy_url(body).await?;
                    Ok(ToolOutput::ok(json!({
                        "action": "test",
                        "result": redact_json_secrets(&resp),
                    })))
                } else {
                    Err(McpError::InvalidParams(
                        "action=test requires `node_id` or `proxy_url`".to_string(),
                    ))
                }
            }
            "bind_to_provider" => bind_proxy_to_provider(ctx, &args).await,
            "bind_to_endpoint" => bind_proxy_to_endpoint(ctx, &args).await,
            "bind_to_key" => bind_proxy_to_key(ctx, &args).await,
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_proxy_nodes action `{other}`"
            ))),
        }
    }
}

async fn validate_proxy_node_for_bind(
    ctx: &ToolContext,
    args: &Value,
) -> Result<(Option<String>, Option<Value>, Option<Value>), McpError> {
    let clear = opt_bool(args, "clear").unwrap_or(false);
    if clear {
        return Ok((None, None, None));
    }

    let proxy_node_id = opt_str(args, "proxy_node_id")
        .or_else(|| opt_str(args, "node_id"))
        .ok_or_else(|| {
            McpError::InvalidParams(
                "bind action requires `proxy_node_id` (or `node_id`), or set `clear: true`"
                    .to_string(),
            )
        })?;

    // Ensure proxy node exists first.
    let node = ctx.admin.get_proxy_node(&proxy_node_id).await?;

    let mut test_result = None;
    if opt_bool(args, "verify_before_bind").unwrap_or(false) {
        let test_body = opt_str(args, "target_url").map(|u| json!({ "target_url": u }));
        let resp = ctx.admin.test_proxy_node(&proxy_node_id, test_body).await?;
        let ok = resp
            .get("success")
            .and_then(Value::as_bool)
            .or_else(|| resp.get("reachable").and_then(Value::as_bool))
            .or_else(|| {
                resp.get("status")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case("ok") || s.eq_ignore_ascii_case("healthy"))
            })
            .unwrap_or(true);
        if !ok {
            return Err(McpError::InvalidParams(format!(
                "proxy node `{proxy_node_id}` failed verify_before_bind check: {}",
                redact_json_secrets(&resp)
            )));
        }
        test_result = Some(redact_json_secrets(&resp));
    }

    Ok((
        Some(proxy_node_id),
        Some(redact_json_secrets(&node)),
        test_result,
    ))
}

fn merge_proxy_value(existing_proxy: Option<&Value>, proxy_node_id: Option<&str>) -> Value {
    match proxy_node_id {
        None => Value::Null,
        Some(nid) => {
            let mut obj = existing_proxy
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            obj.insert("node_id".to_string(), json!(nid));
            obj.insert("enabled".to_string(), json!(true));
            Value::Object(obj)
        }
    }
}

fn proxy_matches_expected(actual: Option<&Value>, expected_node_id: Option<&str>) -> bool {
    match expected_node_id {
        None => actual.is_none() || actual.is_some_and(Value::is_null),
        Some(nid) => actual
            .and_then(Value::as_object)
            .and_then(|o| o.get("node_id"))
            .and_then(Value::as_str)
            .is_some_and(|v| v == nid),
    }
}

async fn bind_proxy_to_provider(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let provider_id = require_str(args, "provider_id")?;
    let (proxy_node_id, node_info, test_result) = validate_proxy_node_for_bind(ctx, args).await?;

    let existing = ctx.admin.get_provider_summary(&provider_id).await?;
    let next_proxy = merge_proxy_value(existing.get("proxy"), proxy_node_id.as_deref());

    if opt_bool(args, "dry_run").unwrap_or(false) {
        let plan = DryRunPlan::new(
            format!("Dry run: bind proxy on provider `{provider_id}`"),
            vec![PlannedAction {
                action: "bind_to_provider".to_string(),
                target: provider_id.clone(),
                method: Some("PATCH".to_string()),
                path: Some(format!("/api/admin/providers/{provider_id}")),
                details: Some(json!({
                    "before_proxy": redact_json_secrets(existing.get("proxy").unwrap_or(&Value::Null)),
                    "after_proxy": next_proxy,
                })),
                reversible: true,
            }],
        );
        return ToolOutput::from_serializable(&plan);
    }

    let _updated = ctx
        .admin
        .update_provider(&provider_id, json!({ "proxy": next_proxy }))
        .await?;
    let readback = ctx.admin.get_provider_summary(&provider_id).await?;
    let verified = proxy_matches_expected(readback.get("proxy"), proxy_node_id.as_deref());

    let evidence = VerifyEvidence {
        verified,
        check: format!("bind_to_provider:{provider_id}"),
        status_code: Some(200),
        latency_ms: None,
        detail: Some(format!("expected_node_id={proxy_node_id:?}")),
        sample: Some(redact_json_secrets(
            readback.get("proxy").unwrap_or(&Value::Null),
        )),
    };

    Ok(ToolOutput::ok_with_summary(
        format!(
            "Bound proxy {:?} to provider `{provider_id}` (verified={verified})",
            proxy_node_id
        ),
        json!({
            "action": "bind_to_provider",
            "provider_id": provider_id,
            "proxy_node_id": proxy_node_id,
            "proxy_node": node_info,
            "pre_bind_test": test_result,
            "verified": verified,
            "evidence": evidence,
            "provider": redact_json_secrets(&readback),
        }),
    ))
}

async fn bind_proxy_to_endpoint(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let endpoint_id = require_str(args, "endpoint_id")?;
    let (proxy_node_id, node_info, test_result) = validate_proxy_node_for_bind(ctx, args).await?;

    let existing = ctx.admin.get_endpoint(&endpoint_id).await?;
    let next_proxy = merge_proxy_value(existing.get("proxy"), proxy_node_id.as_deref());

    if opt_bool(args, "dry_run").unwrap_or(false) {
        let plan = DryRunPlan::new(
            format!("Dry run: bind proxy on endpoint `{endpoint_id}`"),
            vec![PlannedAction {
                action: "bind_to_endpoint".to_string(),
                target: endpoint_id.clone(),
                method: Some("PUT".to_string()),
                path: Some(format!("/api/admin/endpoints/{endpoint_id}")),
                details: Some(json!({
                    "before_proxy": redact_json_secrets(existing.get("proxy").unwrap_or(&Value::Null)),
                    "after_proxy": next_proxy,
                })),
                reversible: true,
            }],
        );
        return ToolOutput::from_serializable(&plan);
    }

    let _updated = ctx
        .admin
        .update_endpoint(&endpoint_id, json!({ "proxy": next_proxy }))
        .await?;
    let readback = ctx.admin.get_endpoint(&endpoint_id).await?;
    let verified = proxy_matches_expected(readback.get("proxy"), proxy_node_id.as_deref());

    let evidence = VerifyEvidence {
        verified,
        check: format!("bind_to_endpoint:{endpoint_id}"),
        status_code: Some(200),
        latency_ms: None,
        detail: Some(format!("expected_node_id={proxy_node_id:?}")),
        sample: Some(redact_json_secrets(
            readback.get("proxy").unwrap_or(&Value::Null),
        )),
    };

    Ok(ToolOutput::ok_with_summary(
        format!(
            "Bound proxy {:?} to endpoint `{endpoint_id}` (verified={verified})",
            proxy_node_id
        ),
        json!({
            "action": "bind_to_endpoint",
            "endpoint_id": endpoint_id,
            "proxy_node_id": proxy_node_id,
            "proxy_node": node_info,
            "pre_bind_test": test_result,
            "verified": verified,
            "evidence": evidence,
            "endpoint": redact_json_secrets(&readback),
        }),
    ))
}

async fn bind_proxy_to_key(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let key_id = require_str(args, "key_id")?;
    let provider_id = opt_str(args, "provider_id");
    let (proxy_node_id, node_info, test_result) = validate_proxy_node_for_bind(ctx, args).await?;

    let existing_key = if let Some(pid) = &provider_id {
        ctx.admin
            .list_provider_keys(pid)
            .await?
            .into_iter()
            .find(|k| k.get("id").and_then(Value::as_str) == Some(key_id.as_str()))
    } else {
        None
    };

    let next_proxy = merge_proxy_value(
        existing_key.as_ref().and_then(|k| k.get("proxy")),
        proxy_node_id.as_deref(),
    );

    if opt_bool(args, "dry_run").unwrap_or(false) {
        let plan = DryRunPlan::new(
            format!("Dry run: bind proxy on key `{key_id}`"),
            vec![PlannedAction {
                action: "bind_to_key".to_string(),
                target: key_id.clone(),
                method: Some("PUT".to_string()),
                path: Some(format!("/api/admin/endpoints/keys/{key_id}")),
                details: Some(json!({
                    "before_proxy": redact_json_secrets(
                        existing_key
                            .as_ref()
                            .and_then(|k| k.get("proxy"))
                            .unwrap_or(&Value::Null)
                    ),
                    "after_proxy": next_proxy,
                })),
                reversible: true,
            }],
        );
        return ToolOutput::from_serializable(&plan);
    }

    let updated = ctx
        .admin
        .update_key(&key_id, json!({ "proxy": next_proxy }))
        .await?;

    let readback_key = if let Some(pid) = &provider_id {
        ctx.admin
            .list_provider_keys(pid)
            .await?
            .into_iter()
            .find(|k| k.get("id").and_then(Value::as_str) == Some(key_id.as_str()))
            .unwrap_or(updated)
    } else {
        updated
    };

    let verified = proxy_matches_expected(readback_key.get("proxy"), proxy_node_id.as_deref());
    let evidence = VerifyEvidence {
        verified,
        check: format!("bind_to_key:{key_id}"),
        status_code: Some(200),
        latency_ms: None,
        detail: Some(format!("expected_node_id={proxy_node_id:?}")),
        sample: Some(redact_json_secrets(
            readback_key.get("proxy").unwrap_or(&Value::Null),
        )),
    };

    Ok(ToolOutput::ok_with_summary(
        format!(
            "Bound proxy {:?} to key `{key_id}` (verified={verified})",
            proxy_node_id
        ),
        json!({
            "action": "bind_to_key",
            "key_id": key_id,
            "provider_id": provider_id,
            "proxy_node_id": proxy_node_id,
            "proxy_node": node_info,
            "pre_bind_test": test_result,
            "verified": verified,
            "evidence": evidence,
            "key": redact_json_secrets(&readback_key),
        }),
    ))
}

pub struct ManageClientKeysAndSystemTool;

#[async_trait]
impl McpTool for ManageClientKeysAndSystemTool {
    fn name(&self) -> &'static str {
        "manage_client_keys_and_system"
    }

    fn description(&self) -> &'static str {
        "Manage standalone client API keys, read/update whitelisted system configuration keys, and invalidate the gateway routing cache (G2)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "list_client_keys",
                        "create_client_key",
                        "update_client_key",
                        "toggle_client_key",
                        "delete_client_key",
                        "get_system_configs",
                        "update_system_config",
                        "invalidate_routing_cache"
                    ],
                    "description": "Operation to perform."
                },
                "key_id": { "type": "string" },
                "name": { "type": "string" },
                "skip": { "type": "integer", "minimum": 0 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "search": { "type": "string" },
                "is_active": { "type": "boolean" },
                "unlimited_balance": { "type": "boolean" },
                "initial_balance_usd": { "type": "number" },
                "rate_limit": { "type": "integer", "minimum": 0 },
                "concurrent_limit": { "type": "integer", "minimum": 0 },
                "allowed_providers": { "type": "array", "items": { "type": "string" } },
                "allowed_api_formats": { "type": "array", "items": { "type": "string" } },
                "allowed_models": { "type": "array", "items": { "type": "string" } },
                "ip_rules": { "type": "object" },
                "expires_at": { "type": "string" },
                "auto_delete_on_expiry": { "type": "boolean" },
                "feature_settings": { "type": "object" },
                "return_secret": {
                    "type": "boolean",
                    "description": "Only for create_client_key: defaults to false (masked); set true to return the plaintext key once."
                },
                "key": {
                    "type": "string",
                    "description": "System config key (for get_system_configs / update_system_config)."
                },
                "value": {
                    "description": "System config JSON value (for update_system_config)."
                },
                "description": {
                    "type": "string",
                    "description": "Optional system config description."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Preview mode for update_system_config or delete_client_key."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, McpError> {
        let action = require_str(&args, "action")?;
        match action.as_str() {
            "list_client_keys" => {
                let mut query = Vec::new();
                if let Some(skip) = args.get("skip").and_then(Value::as_u64) {
                    query.push(("skip", skip.to_string()));
                }
                if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                    query.push(("limit", limit.to_string()));
                }
                if let Some(search) = opt_str(&args, "search") {
                    query.push(("search", search));
                }
                if let Some(is_active) = opt_bool(&args, "is_active") {
                    query.push(("is_active", is_active.to_string()));
                }
                let resp = ctx.admin.list_client_api_keys(&query).await?;
                Ok(ToolOutput::ok(json!({
                    "action": "list_client_keys",
                    "result": redact_json_secrets(&resp),
                })))
            }
            "create_client_key" => create_client_key(ctx, &args).await,
            "update_client_key" => {
                let key_id = require_str(&args, "key_id")?;
                let body = build_client_key_payload(&args);
                if body.is_empty() {
                    return Err(McpError::InvalidParams(
                        "update_client_key requires at least one mutable field".to_string(),
                    ));
                }
                let resp = ctx
                    .admin
                    .update_client_api_key(&key_id, Value::Object(body))
                    .await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Updated client API key `{key_id}`"),
                    json!({
                        "action": "update_client_key",
                        "key_id": key_id,
                        "result": redact_json_secrets(&resp),
                    }),
                ))
            }
            "toggle_client_key" => {
                let key_id = require_str(&args, "key_id")?;
                let is_active = opt_bool(&args, "is_active").ok_or_else(|| {
                    McpError::InvalidParams(
                        "toggle_client_key requires boolean `is_active`".to_string(),
                    )
                })?;
                let resp = ctx
                    .admin
                    .toggle_client_api_key(&key_id, json!({ "is_active": is_active }))
                    .await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Toggled client API key `{key_id}` is_active={is_active}"),
                    json!({
                        "action": "toggle_client_key",
                        "key_id": key_id,
                        "is_active": is_active,
                        "result": redact_json_secrets(&resp),
                    }),
                ))
            }
            "delete_client_key" => {
                let key_id = require_str(&args, "key_id")?;
                if opt_bool(&args, "dry_run").unwrap_or(false) {
                    let plan = DryRunPlan::new(
                        format!("Dry run: delete client API key `{key_id}`"),
                        vec![PlannedAction {
                            action: "delete_client_key".to_string(),
                            target: key_id.clone(),
                            method: Some("DELETE".to_string()),
                            path: Some(format!("/api/admin/api-keys/{key_id}")),
                            details: None,
                            reversible: false,
                        }],
                    );
                    return ToolOutput::from_serializable(&plan);
                }
                let resp = ctx.admin.delete_client_api_key(&key_id).await?;
                Ok(ToolOutput::ok_with_summary(
                    format!("Deleted client API key `{key_id}`"),
                    json!({
                        "action": "delete_client_key",
                        "key_id": key_id,
                        "result": redact_json_secrets(&resp),
                    }),
                ))
            }
            "get_system_configs" => {
                if let Some(key) = opt_str(&args, "key") {
                    let resp = ctx.admin.get_system_config(&key).await?;
                    Ok(ToolOutput::ok(json!({
                        "action": "get_system_configs",
                        "key": key,
                        "config": redact_json_secrets(&resp),
                        "allowed_mutable_keys": ALLOWED_SYSTEM_CONFIG_KEYS,
                    })))
                } else {
                    let resp = ctx.admin.list_system_configs().await?;
                    Ok(ToolOutput::ok(json!({
                        "action": "get_system_configs",
                        "configs": redact_json_secrets(&resp),
                        "allowed_mutable_keys": ALLOWED_SYSTEM_CONFIG_KEYS,
                    })))
                }
            }
            "update_system_config" => update_system_config(ctx, &args).await,
            "invalidate_routing_cache" => {
                let resp = ctx.admin.invalidate_routing_cache().await?;
                Ok(ToolOutput::ok_with_summary(
                    "Invalidated gateway routing cache (G2)",
                    json!({
                        "action": "invalidate_routing_cache",
                        "result": redact_json_secrets(&resp),
                    }),
                ))
            }
            other => Err(McpError::InvalidParams(format!(
                "unsupported manage_client_keys_and_system action `{other}`"
            ))),
        }
    }
}

async fn create_client_key(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let return_secret = opt_bool(args, "return_secret").unwrap_or(false);
    let body = build_client_key_payload(args);
    let created = ctx.admin.create_client_api_key(Value::Object(body)).await?;

    let raw_secret = created
        .get("key")
        .or_else(|| created.get("api_key"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut sanitized = redact_json_secrets(&created);
    if let Some(obj) = sanitized.as_object_mut() {
        if let Some(secret) = &raw_secret {
            obj.insert("key_masked".to_string(), json!(mask_secret(secret)));
            obj.insert(
                "key_sha256_prefix12".to_string(),
                json!(sha256_prefix12(secret)),
            );
            if return_secret {
                obj.insert("key".to_string(), json!(secret));
            } else {
                obj.insert("key".to_string(), json!(mask_secret(secret)));
            }
        }
    }

    let mut payload = json!({
        "action": "create_client_key",
        "secret_returned": return_secret,
        "client_key": sanitized,
    });
    if return_secret {
        payload["one_time_secret_notice"] =
            json!("Plaintext key returned once by explicit request; store securely.");
    }

    Ok(ToolOutput::ok_with_summary(
        format!("Created client API key (secret_returned={return_secret})"),
        payload,
    ))
}

async fn update_system_config(ctx: &ToolContext, args: &Value) -> Result<ToolOutput, McpError> {
    let key = require_str(args, "key")?;
    if !ALLOWED_SYSTEM_CONFIG_KEYS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&key))
    {
        return Err(McpError::Forbidden(format!(
            "system config key `{key}` is not in the controlled whitelist: {:?}",
            ALLOWED_SYSTEM_CONFIG_KEYS
        )));
    }
    let Some(new_value) = args.get("value").cloned() else {
        return Err(McpError::InvalidParams(
            "update_system_config requires `value`".to_string(),
        ));
    };
    let description = opt_str(args, "description");
    let dry_run = opt_bool(args, "dry_run").unwrap_or(false);

    let before = ctx
        .admin
        .get_system_config(&key)
        .await
        .ok()
        .map(|v| redact_json_secrets(&v));

    if dry_run {
        let plan = DryRunPlan::new(
            format!("Dry run: update whitelisted system config `{key}`"),
            vec![PlannedAction {
                action: "update_system_config".to_string(),
                target: key.clone(),
                method: Some("PUT".to_string()),
                path: Some(format!("/api/admin/system/configs/{key}")),
                details: Some(json!({
                    "before": before,
                    "after": redact_json_secrets(&new_value),
                    "description": description,
                })),
                reversible: true,
            }],
        );
        return ToolOutput::from_serializable(&plan);
    }

    let mut body = json!({ "value": new_value });
    if let Some(desc) = &description {
        body["description"] = json!(desc);
    }
    let updated = ctx.admin.set_system_config(&key, body).await?;
    let readback = ctx.admin.get_system_config(&key).await.ok();

    Ok(ToolOutput::ok_with_summary(
        format!("Updated system config `{key}`"),
        json!({
            "action": "update_system_config",
            "key": key,
            "before": before,
            "updated": redact_json_secrets(&updated),
            "readback": readback.as_ref().map(redact_json_secrets),
        }),
    ))
}

fn build_client_key_payload(args: &Value) -> Map<String, Value> {
    let mut body = Map::new();
    for field in [
        "name",
        "is_active",
        "unlimited_balance",
        "initial_balance_usd",
        "rate_limit",
        "concurrent_limit",
        "allowed_providers",
        "allowed_api_formats",
        "allowed_models",
        "ip_rules",
        "expires_at",
        "auto_delete_on_expiry",
        "feature_settings",
    ] {
        if let Some(v) = args.get(field) {
            body.insert(field.to_string(), v.clone());
        }
    }
    body
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn require_str(args: &Value, key: &str) -> Result<String, McpError> {
    opt_str(args, key)
        .ok_or_else(|| McpError::InvalidParams(format!("missing required field `{key}`")))
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn copy_opt_str(args: &Value, target: &mut Map<String, Value>, key: &str) {
    if let Some(v) = opt_str(args, key) {
        target.insert(key.to_string(), json!(v));
    }
}

pub fn register_tools(registry: &mut ToolRegistry) {
    registry.register(ManageProxyNodesTool);
    registry.register(ManageClientKeysAndSystemTool);
}
